//! Minimal MCP client for the E2E suite: spawns the real `agentic-app-tester`
//! binary and speaks newline-delimited JSON-RPC over its stdio, the way an
//! agent's MCP client does. Every message is appended to a JSONL transcript,
//! and the server's stderr goes to a log file, both in the artifacts dir.

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// `AAT_E2E=1` is required for any E2E test to run.
pub fn enabled() -> bool {
    std::env::var("AAT_E2E").is_ok_and(|v| v == "1")
}

/// Which suite to run: `AAT_E2E_PLATFORM` (`android` by default, or `ios`).
pub fn platform_selected(p: &str) -> bool {
    std::env::var("AAT_E2E_PLATFORM").unwrap_or_else(|_| "android".into()) == p
}

pub fn env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

/// Artifacts directory: `$AAT_E2E_ARTIFACTS/<suite>`, default
/// `target/e2e-artifacts/<suite>`. Recreated empty for each run.
pub fn artifacts_dir(suite: &str) -> PathBuf {
    let base = env("AAT_E2E_ARTIFACTS")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("target")
                .join("e2e-artifacts")
        });
    let dir = base.join(suite);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create artifacts dir");
    dir
}

/// Logs a test step to stderr and to the transcript.
pub fn step(client: &mut McpClient, name: &str) {
    eprintln!("[e2e] {name}");
    client.record(&json!({"step": name}));
    client.dismiss_system_dialogs(None);
}

/// Title text of Android's "app isn't responding" / crash dialogs.
const SYSTEM_DIALOG_MARKERS: &[&str] = &["isn't responding", "keeps stopping", "has stopped"];

/// A tool call's result.
#[derive(Debug, Clone)]
pub struct ToolOutput {
    pub is_error: bool,
    /// Concatenated text content.
    pub text: String,
    /// Base64 data of the first image content, if any.
    pub image: Option<String>,
}

impl ToolOutput {
    /// The text content parsed as JSON (`Value::String` when it is not JSON).
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or_else(|_| Value::String(self.text.clone()))
    }
}

/// A copy of `msg` with any tool-call `pin` argument and the base64 data of
/// image content replaced by placeholders, for the transcript.
pub fn redact(msg: &Value) -> Value {
    let mut m = msg.clone();
    if let Some(pin) = m.pointer_mut("/params/arguments/pin") {
        *pin = json!("***");
    }
    if let Some(content) = m
        .pointer_mut("/result/content")
        .and_then(Value::as_array_mut)
    {
        for c in content {
            if c["type"] == "image"
                && let Some(d) = c.get_mut("data")
            {
                let len = d.as_str().map_or(0, str::len);
                *d = json!(format!("<{len} bytes of base64>"));
            }
        }
    }
    m
}

pub struct McpClient {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<String>,
    next_id: u64,
    transcript: File,
    timeout: Duration,
    /// Dismiss Android ANR / crash dialogs (see `dismiss_system_dialogs`).
    dialog_guard: bool,
}

impl McpClient {
    /// Writes `config_toml` into `artifacts`, spawns the server with it and a
    /// private lease state dir, and performs the MCP handshake.
    pub fn start(config_toml: &str, state_dir: &Path, artifacts: &Path) -> Self {
        let config = artifacts.join("config.toml");
        fs::write(&config, config_toml).expect("write config");
        let log = File::create(artifacts.join("server.log")).expect("server log");
        let mut child = Command::new(env!("CARGO_BIN_EXE_agentic-app-tester"))
            .arg("--config")
            .arg(&config)
            .env("AAT_STATE_DIR", state_dir)
            .env(
                "AAT_LOG",
                env("AAT_LOG").unwrap_or_else(|| "agentic_app_tester=debug".into()),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(log))
            .spawn()
            .expect("spawn agentic-app-tester");
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let transcript = OpenOptions::new()
            .create(true)
            .append(true)
            .open(artifacts.join("mcp-transcript.jsonl"))
            .expect("transcript");
        let timeout = Duration::from_secs(
            env("AAT_E2E_TIMEOUT_SECS")
                .and_then(|v| v.parse().ok())
                .unwrap_or(180),
        );
        let mut c = Self {
            stdin: child.stdin.take(),
            child,
            rx,
            next_id: 1,
            transcript,
            timeout,
            dialog_guard: false,
        };
        let init = c.request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "aat-e2e", "version": env!("CARGO_PKG_VERSION")},
            }),
        );
        assert_eq!(
            init["serverInfo"]["name"], "agentic-app-tester",
            "initialize: {init}"
        );
        c.notify("notifications/initialized", json!({}));
        c
    }

    /// Makes `step` and every unmatched `poll` round dismiss an Android
    /// system dialog ("<app> isn't responding", "<app> keeps stopping") that
    /// covers the screen. Slow CI emulators show one for the launcher or a
    /// system app now and then; it is not what the test is about.
    pub fn guard_system_dialogs(&mut self) {
        self.dialog_guard = true;
    }

    /// If guarded and a system dialog is showing, taps "Wait" (or "Close
    /// app" / "OK"). `tree` is a UI tree just fetched, if any. Best effort.
    pub fn dismiss_system_dialogs(&mut self, tree: Option<&str>) {
        if !self.dialog_guard {
            return;
        }
        let fetched;
        let tree = match tree {
            Some(t) => t,
            None => {
                let out = self.call("get_ui_tree", json!({}));
                if out.is_error {
                    return;
                }
                fetched = out.text;
                &fetched
            }
        };
        let Some(marker) = SYSTEM_DIALOG_MARKERS.iter().find(|m| tree.contains(*m)) else {
            return;
        };
        for label in ["Wait", "Close app", "OK"] {
            let out = self.call("find_elements", json!({"by": "text", "value": label}));
            if out.is_error {
                continue;
            }
            let v = out.json();
            if v["count"].as_u64().unwrap_or(0) == 0 {
                continue;
            }
            eprintln!("[e2e] system dialog ({marker}) on screen; tapping {label:?}");
            self.record(&json!({"dismiss_system_dialog": marker, "button": label}));
            let _ = self.call("tap", json!({"element_id": v["elements"][0]["id"]}));
            std::thread::sleep(Duration::from_millis(500));
            return;
        }
    }

    /// Appends a message to the transcript, with PINs and image data elided.
    pub fn record(&mut self, msg: &Value) {
        let _ = writeln!(self.transcript, "{}", redact(msg));
    }

    fn send(&mut self, msg: Value) {
        self.record(&msg);
        let stdin = self.stdin.as_mut().expect("server stdin open");
        writeln!(stdin, "{msg}").expect("write to server");
        stdin.flush().expect("flush server stdin");
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    /// Sends a request and returns its `result` (panics on a JSON-RPC error).
    pub fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let deadline = Instant::now() + self.timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = match self.rx.recv_timeout(left) {
                Ok(l) => l,
                Err(RecvTimeoutError::Timeout) => {
                    panic!("no response to {method} within {:?}", self.timeout)
                }
                Err(RecvTimeoutError::Disconnected) => {
                    let status = self.child.try_wait().ok().flatten();
                    panic!(
                        "server closed stdout during {method} (exit: {status:?}); see server.log"
                    )
                }
            };
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                panic!("server wrote non-JSON to stdout: {line}");
            };
            self.record(&msg);
            if msg.get("id") != Some(&json!(id)) {
                continue; // notification or server->client request
            }
            if let Some(err) = msg.get("error") {
                panic!("{method} failed: {err}");
            }
            return msg["result"].clone();
        }
    }

    pub fn tool_names(&mut self) -> Vec<String> {
        let r = self.request("tools/list", json!({}));
        r["tools"]
            .as_array()
            .expect("tools array")
            .iter()
            .filter_map(|t| t["name"].as_str().map(String::from))
            .collect()
    }

    /// Calls a tool; returns its result whether or not it is an error.
    pub fn call(&mut self, tool: &str, args: Value) -> ToolOutput {
        let r = self.request("tools/call", json!({"name": tool, "arguments": args}));
        let mut text = String::new();
        let mut image = None;
        for c in r["content"].as_array().into_iter().flatten() {
            match c["type"].as_str() {
                Some("text") => text.push_str(c["text"].as_str().unwrap_or_default()),
                Some("image") if image.is_none() => image = c["data"].as_str().map(String::from),
                _ => {}
            }
        }
        ToolOutput {
            is_error: r["isError"] == json!(true),
            text,
            image,
        }
    }

    /// Calls `tool` until `accept` returns `Some` for its result, or panics
    /// after `timeout`. Tool errors count as "not yet" while the UI settles
    /// (the UiA2 helper can time out waiting for an idle window, for example);
    /// the last result is in the panic message.
    pub fn poll<T>(
        &mut self,
        what: &str,
        timeout: Duration,
        tool: &str,
        args: Value,
        mut accept: impl FnMut(&Value) -> Option<T>,
    ) -> T {
        let start = Instant::now();
        loop {
            let out = self.call(tool, args.clone());
            if !out.is_error
                && let Some(v) = accept(&out.json())
            {
                return v;
            }
            if self.dialog_guard {
                let tree = (tool == "get_ui_tree" && !out.is_error).then(|| out.text.clone());
                self.dismiss_system_dialogs(tree.as_deref());
            }
            if start.elapsed() > timeout {
                panic!(
                    "timed out after {timeout:?} waiting for {what}; last {tool} result: {}",
                    out.text
                );
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    /// Waits until the compact UI tree contains every needle; returns it.
    pub fn wait_tree(&mut self, needles: &[&str], timeout: Duration) -> String {
        self.poll(
            &format!("UI tree containing {needles:?}"),
            timeout,
            "get_ui_tree",
            json!({}),
            |t| {
                let t = t.as_str().map_or_else(|| t.to_string(), String::from);
                needles.iter().all(|n| t.contains(n)).then_some(t)
            },
        )
    }

    /// Waits for an element matching `by`/`value`; returns the first match
    /// (`{id, text, rect}`).
    pub fn find_one(&mut self, by: &str, value: &str, timeout: Duration) -> Value {
        self.poll(
            &format!("element {by}={value}"),
            timeout,
            "find_elements",
            json!({"by": by, "value": value}),
            |r| (r["count"].as_u64().unwrap_or(0) > 0).then(|| r["elements"][0].clone()),
        )
    }

    /// Calls a tool that must succeed; returns its JSON (or string) result.
    pub fn ok(&mut self, tool: &str, args: Value) -> Value {
        let out = self.call(tool, args);
        assert!(!out.is_error, "{tool} failed: {}", out.text);
        out.json()
    }

    /// Calls a tool that must fail; returns the `error` object.
    pub fn err(&mut self, tool: &str, args: Value) -> Value {
        let out = self.call(tool, args);
        assert!(out.is_error, "{tool} unexpectedly succeeded: {}", out.text);
        let v = out.json();
        assert!(
            v["error"].is_object(),
            "{tool}: malformed error {}",
            out.text
        );
        v["error"].clone()
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        // Closing stdin ends the MCP session; the server exits on EOF.
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// These run without a device (no `AAT_E2E` needed), in the CI `check` job.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_elides_pin_argument() {
        let msg = json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"name": "unlock_device", "arguments": {"pin": "4711", "device": "x"}}});
        let r = redact(&msg);
        assert_eq!(r["params"]["arguments"]["pin"], "***");
        assert_eq!(r["params"]["arguments"]["device"], "x");
        assert!(!r.to_string().contains("4711"));
        // The original is untouched.
        assert_eq!(msg["params"]["arguments"]["pin"], "4711");
    }

    #[test]
    fn redact_elides_image_data_only() {
        let msg = json!({"jsonrpc": "2.0", "id": 4, "result": {"content": [
            {"type": "text", "text": "ok"},
            {"type": "image", "data": "aGVsbG8=", "mimeType": "image/png"},
        ]}});
        let r = redact(&msg);
        assert_eq!(r["result"]["content"][0]["text"], "ok");
        assert_eq!(r["result"]["content"][1]["data"], "<8 bytes of base64>");
        assert_eq!(r["result"]["content"][1]["mimeType"], "image/png");
    }

    #[test]
    fn redact_leaves_other_messages_alone() {
        let msg = json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}});
        assert_eq!(redact(&msg), msg);
    }

    #[test]
    fn tool_output_json_falls_back_to_string() {
        let o = ToolOutput {
            is_error: false,
            text: "{\"a\":1}".into(),
            image: None,
        };
        assert_eq!(o.json(), json!({"a": 1}));
        let o = ToolOutput {
            is_error: false,
            text: "plain".into(),
            image: None,
        };
        assert_eq!(o.json(), json!("plain"));
    }
}
