//! Process execution behind a trait so every adb / iproxy / bt-kbd call can be
//! faked in tests.

use std::fmt;
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::AsyncWriteExt;

use crate::error::{Result, ToolError, code};

/// A command to run. When `sensitive` is set (e.g. it carries a PIN in its
/// arguments or stdin) its `Debug` output and logs show only the program.
#[derive(Clone, PartialEq, Eq)]
pub struct Cmd {
    pub program: String,
    pub args: Vec<String>,
    pub stdin: Option<String>,
    pub sensitive: bool,
    /// Streaming command (e.g. a syslog tail): read its stdout for at most
    /// this long, then stop it and return what it printed (status 0).
    pub capture: Option<Capture>,
}

/// How long to read a streaming command, and an optional line that ends the
/// capture early.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capture {
    pub window: Duration,
    /// Stop as soon as a line containing this text was read.
    pub until: Option<String>,
}

impl Cmd {
    pub fn new<I, S>(program: impl Into<String>, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
            stdin: None,
            sensitive: false,
            capture: None,
        }
    }

    /// Runs the command as a stream: see [`Capture`].
    pub fn capture(mut self, window: Duration, until: Option<&str>) -> Self {
        self.capture = Some(Capture {
            window,
            until: until.map(str::to_string),
        });
        self
    }

    pub fn stdin(mut self, input: impl Into<String>) -> Self {
        self.stdin = Some(input.into());
        self
    }

    pub fn sensitive(mut self) -> Self {
        self.sensitive = true;
        self
    }

    /// Display form safe for logs and error messages.
    pub fn display(&self) -> String {
        if self.sensitive {
            format!("{} <redacted arguments>", self.program)
        } else {
            let mut s = self.program.clone();
            for a in &self.args {
                s.push(' ');
                s.push_str(a);
            }
            s
        }
    }
}

impl fmt::Debug for Cmd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Output {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    pub fn ok(stdout: impl Into<String>) -> Self {
        Self {
            status: 0,
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    pub fn fail(status: i32, stderr: impl Into<String>) -> Self {
        Self {
            status,
            stdout: String::new(),
            stderr: stderr.into(),
        }
    }

    pub fn success(&self) -> bool {
        self.status == 0
    }
}

/// A long-running child (helper instrumentation, port forwarder, WDA launch).
pub trait Background: Send + Sync {
    fn description(&self) -> String;
    /// Stops the process (best effort).
    fn kill(&mut self);
    /// OS process id, if known (recorded in leases for crash cleanup).
    fn pid(&self) -> Option<u32> {
        None
    }
}

#[async_trait]
pub trait CommandRunner: Send + Sync {
    /// Runs a command to completion. Spawn failures (binary missing) are
    /// transport errors; a non-zero exit is returned as `Output`.
    async fn run(&self, cmd: &Cmd) -> Result<Output>;
    /// Starts a long-running process and returns a handle that kills it.
    async fn spawn(&self, cmd: &Cmd) -> Result<Box<dyn Background>>;
}

/// Runs `cmd` and turns a non-zero exit into a transport error.
pub async fn run_ok(runner: &dyn CommandRunner, cmd: &Cmd) -> Result<Output> {
    let out = runner.run(cmd).await?;
    if out.success() {
        Ok(out)
    } else {
        let stderr = if cmd.sensitive {
            String::from("<output redacted>")
        } else {
            out.stderr.trim().to_string()
        };
        Err(ToolError::transport(
            code::COMMAND_FAILED,
            format!("`{}` exited with {}: {stderr}", cmd.display(), out.status),
        ))
    }
}

/// Real implementation using `tokio::process`.
pub struct SystemRunner {
    pub timeout: Duration,
}

impl Default for SystemRunner {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(120),
        }
    }
}

fn spawn_error(cmd: &Cmd, e: std::io::Error) -> ToolError {
    if e.kind() == std::io::ErrorKind::NotFound {
        ToolError::transport(
            code::COMMAND_NOT_FOUND,
            format!("`{}` not found", cmd.program),
        )
        .with_hint("Install it or set its path in the config file.")
    } else {
        ToolError::transport(
            code::COMMAND_FAILED,
            format!("failed to start `{}`: {e}", cmd.program),
        )
    }
}

#[async_trait]
impl CommandRunner for SystemRunner {
    async fn run(&self, cmd: &Cmd) -> Result<Output> {
        tracing::debug!(command = %cmd.display(), "run");
        if let Some(c) = &cmd.capture {
            return capture(cmd, c).await;
        }
        let mut command = tokio::process::Command::new(&cmd.program);
        command
            .args(&cmd.args)
            .stdin(if cmd.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn().map_err(|e| spawn_error(cmd, e))?;
        if let (Some(input), Some(mut pipe)) = (&cmd.stdin, child.stdin.take()) {
            pipe.write_all(input.as_bytes())
                .await
                .map_err(|e| ToolError::transport(code::COMMAND_FAILED, e.to_string()))?;
            drop(pipe);
        }
        let out = tokio::time::timeout(self.timeout, child.wait_with_output())
            .await
            .map_err(|_| {
                ToolError::transport(
                    code::COMMAND_TIMED_OUT,
                    format!("`{}` timed out after {:?}", cmd.display(), self.timeout),
                )
            })?
            .map_err(|e| ToolError::transport(code::COMMAND_FAILED, e.to_string()))?;
        Ok(Output {
            status: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }

    async fn spawn(&self, cmd: &Cmd) -> Result<Box<dyn Background>> {
        tracing::info!(command = %cmd.display(), "spawn background process");
        let child = tokio::process::Command::new(&cmd.program)
            .args(&cmd.args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| spawn_error(cmd, e))?;
        Ok(Box::new(SystemChild {
            desc: cmd.display(),
            child,
        }))
    }
}

/// Reads a streaming command's stdout for `c.window` (or until a line
/// containing `c.until`), then kills it.
async fn capture(cmd: &Cmd, c: &Capture) -> Result<Output> {
    use tokio::io::AsyncBufReadExt;
    let mut child = tokio::process::Command::new(&cmd.program)
        .args(&cmd.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| spawn_error(cmd, e))?;
    let mut lines = tokio::io::BufReader::new(child.stdout.take().expect("piped stdout")).lines();
    let mut out = String::new();
    let deadline = tokio::time::Instant::now() + c.window;
    while let Ok(Ok(Some(line))) = tokio::time::timeout_at(deadline, lines.next_line()).await {
        out.push_str(&line);
        out.push('\n');
        if c.until.as_deref().is_some_and(|u| line.contains(u)) {
            break;
        }
    }
    let _ = child.start_kill();
    let _ = child.wait().await;
    Ok(Output::ok(out))
}

struct SystemChild {
    desc: String,
    child: tokio::process::Child,
}

impl Background for SystemChild {
    fn description(&self) -> String {
        self.desc.clone()
    }

    fn kill(&mut self) {
        let _ = self.child.start_kill();
    }

    fn pid(&self) -> Option<u32> {
        self.child.id()
    }
}

#[cfg(test)]
pub mod fake {
    //! Scriptable fake runner that records every invocation.

    use super::*;
    use std::sync::{Arc, Mutex};

    type Responder = dyn Fn(&Cmd) -> Result<Output> + Send + Sync;
    type Hold = dyn Fn(&Cmd) -> bool + Send + Sync;

    #[derive(Clone)]
    pub struct FakeRunner {
        pub runs: Arc<Mutex<Vec<Cmd>>>,
        pub spawns: Arc<Mutex<Vec<Cmd>>>,
        pub killed: Arc<Mutex<Vec<String>>>,
        responder: Arc<Responder>,
        hold: Option<Arc<Hold>>,
    }

    impl Default for FakeRunner {
        fn default() -> Self {
            Self::new(|_| Ok(Output::ok("")))
        }
    }

    impl FakeRunner {
        pub fn new(f: impl Fn(&Cmd) -> Result<Output> + Send + Sync + 'static) -> Self {
            Self {
                runs: Default::default(),
                spawns: Default::default(),
                killed: Default::default(),
                responder: Arc::new(f),
                hold: None,
            }
        }

        /// The same fake, but a command for which `hold` returns true does
        /// not answer (it stays pending, like a slow `adb install`) until
        /// `hold` returns false; then the responder answers it.
        pub fn hold_while(mut self, hold: impl Fn(&Cmd) -> bool + Send + Sync + 'static) -> Self {
            self.hold = Some(Arc::new(hold));
            self
        }

        /// The same fake (shared recordings) on a device that has `version`
        /// of the UiA2 helper server and its test package installed: answers
        /// the provisioning queries and passes everything else through.
        pub fn with_uia2_helper(&self, version: &str) -> Self {
            use crate::transport::adb::{UIA2_SERVER_PKG, UIA2_TEST_PKG};
            let inner = self.responder.clone();
            let dumpsys =
                format!("  Package [{UIA2_SERVER_PKG}] (1):\n    versionName={version}\n");
            Self {
                runs: self.runs.clone(),
                spawns: self.spawns.clone(),
                killed: self.killed.clone(),
                hold: self.hold.clone(),
                responder: Arc::new(move |c| {
                    let a = c.args.join(" ");
                    if a.ends_with(&format!("dumpsys package {UIA2_SERVER_PKG}")) {
                        Ok(Output::ok(dumpsys.clone()))
                    } else if a.ends_with(&format!("pm list packages {UIA2_TEST_PKG}")) {
                        Ok(Output::ok(format!("package:{UIA2_TEST_PKG}\n")))
                    } else {
                        inner(c)
                    }
                }),
            }
        }

        /// Each run as "program arg1 arg2 ..." (unredacted, for assertions).
        pub fn lines(&self) -> Vec<String> {
            self.runs
                .lock()
                .unwrap()
                .iter()
                .map(|c| {
                    std::iter::once(c.program.clone())
                        .chain(c.args.iter().cloned())
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .collect()
        }

        pub fn spawn_lines(&self) -> Vec<String> {
            self.spawns
                .lock()
                .unwrap()
                .iter()
                .map(|c| {
                    std::iter::once(c.program.clone())
                        .chain(c.args.iter().cloned())
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .collect()
        }
    }

    struct FakeChild {
        desc: String,
        pid: u32,
        killed: Arc<Mutex<Vec<String>>>,
    }

    static NEXT_PID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(60_000);

    impl Background for FakeChild {
        fn description(&self) -> String {
            self.desc.clone()
        }
        fn kill(&mut self) {
            self.killed.lock().unwrap().push(self.desc.clone());
        }
        fn pid(&self) -> Option<u32> {
            Some(self.pid)
        }
    }

    #[async_trait]
    impl CommandRunner for FakeRunner {
        async fn run(&self, cmd: &Cmd) -> Result<Output> {
            self.runs.lock().unwrap().push(cmd.clone());
            if let Some(hold) = &self.hold {
                while hold(cmd) {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }
            (self.responder)(cmd)
        }

        async fn spawn(&self, cmd: &Cmd) -> Result<Box<dyn Background>> {
            self.spawns.lock().unwrap().push(cmd.clone());
            Ok(Box::new(FakeChild {
                desc: cmd.display(),
                pid: NEXT_PID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                killed: self.killed.clone(),
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_commands_are_redacted_in_debug() {
        let c = Cmd::new("adb", ["shell", "input", "text", "1234"]).sensitive();
        assert!(!format!("{c:?}").contains("1234"));
        let c = Cmd::new("adb", ["devices"]);
        assert_eq!(format!("{c:?}"), "adb devices");
    }

    #[tokio::test]
    async fn run_ok_maps_failures_to_transport_and_redacts() {
        let r = fake::FakeRunner::new(|_| Ok(Output::fail(1, "bad 1234")));
        let e = run_ok(&r, &Cmd::new("adb", ["x"])).await.unwrap_err();
        assert!(e.is_transport());
        assert!(e.message.contains("bad 1234"));
        let e = run_ok(&r, &Cmd::new("adb", ["1234"]).sensitive())
            .await
            .unwrap_err();
        assert!(!e.message.contains("1234"), "{}", e.message);
    }

    #[tokio::test]
    async fn capture_stops_at_the_marker_or_the_window() {
        let r = SystemRunner::default();
        let c = Cmd::new("sh", ["-c", "echo a; echo found it; sleep 5; echo late"])
            .capture(Duration::from_secs(4), Some("found"));
        let t = std::time::Instant::now();
        let out = r.run(&c).await.unwrap();
        assert_eq!(out.stdout, "a\nfound it\n");
        assert!(t.elapsed() < Duration::from_secs(3));
        let c = Cmd::new("sh", ["-c", "echo a; sleep 5"]).capture(Duration::from_millis(300), None);
        assert_eq!(r.run(&c).await.unwrap().stdout, "a\n");
    }

    #[tokio::test]
    async fn system_runner_reports_missing_binary_as_transport() {
        let e = SystemRunner::default()
            .run(&Cmd::new(
                "definitely-not-a-binary-aat",
                Vec::<String>::new(),
            ))
            .await
            .unwrap_err();
        assert_eq!(e.code, code::COMMAND_NOT_FOUND);
        assert!(e.is_transport());
    }
}
