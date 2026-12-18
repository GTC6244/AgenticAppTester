//! Android E2E: the UiA2 helper on an emulator (CI) or a real device, with
//! the ApiDemos app (`io.appium.android.apis`) as the app under test.
//!
//! Environment:
//! - `AAT_E2E=1` (required), `AAT_E2E_PLATFORM=android` (the default)
//! - `AAT_E2E_ANDROID_SERIAL`: device serial (default: the only `adb` device)
//! - `AAT_E2E_UIA2_SERVER_APK`, `AAT_E2E_UIA2_TEST_APK`: local UiA2 helper
//!   APKs, passed as `android.server_apk`/`test_apk` (offline mode). Unset
//!   (the CI default), `start_session` downloads and installs the pinned
//!   release itself, so a clean emulator exercises auto-install.
//! - `AAT_E2E_AUT_APK`: ApiDemos APK, installed before the run if set
//! - `AAT_E2E_PIN_ROUNDTRIP=1`: set PIN 1234, lock, unlock (wrong PIN, then
//!   right), clear the PIN. Only for a device without a lock-screen PIN
//!   (an emulator): it runs `locksettings set-pin` / `clear`.
//! - `AAT_E2E_DEVICE_PIN`: instead, lock and unlock with this existing PIN
//! - `AAT_ADB`: adb binary (default `adb`)

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::json;

use crate::harness::{self, McpClient, env, step};

const AUT: &str = "io.appium.android.apis";
const AUT_CONTROLS: &str = "io.appium.android.apis/.view.Controls1";
const ROUNDTRIP_PIN: &str = "1234";
const UI_TIMEOUT: Duration = Duration::from_secs(20);

fn adb_bin() -> String {
    env("AAT_ADB").unwrap_or_else(|| "adb".into())
}

fn adb(serial: &str, args: &[&str]) -> String {
    let out = Command::new(adb_bin())
        .arg("-s")
        .arg(serial)
        .args(args)
        .output()
        .expect("run adb");
    assert!(
        out.status.success(),
        "adb {args:?} failed: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn only_serial() -> String {
    let out = Command::new(adb_bin())
        .arg("devices")
        .output()
        .expect("run adb devices");
    let devices: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .skip(1)
        .filter_map(|l| l.strip_suffix("\tdevice").map(String::from))
        .collect();
    assert_eq!(
        devices.len(),
        1,
        "expected exactly one adb device, got {devices:?}; set AAT_E2E_ANDROID_SERIAL"
    );
    devices[0].clone()
}

/// Physical (or overridden) screen size from `wm size`.
fn screen_size(serial: &str) -> (f64, f64) {
    let out = adb(serial, &["shell", "wm", "size"]);
    let line = out
        .lines()
        .find(|l| l.starts_with("Override size:"))
        .or_else(|| out.lines().find(|l| l.starts_with("Physical size:")))
        .unwrap_or_else(|| panic!("unexpected `wm size` output: {out}"));
    let (w, h) = line.rsplit(' ').next().unwrap().split_once('x').unwrap();
    (w.trim().parse().unwrap(), h.trim().parse().unwrap())
}

fn forwards(serial: &str) -> String {
    let out = Command::new(adb_bin())
        .args(["forward", "--list"])
        .output()
        .expect("adb forward --list");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.starts_with(serial))
        .collect::<Vec<_>>()
        .join("\n")
}

/// On failure (panic), saves logcat and a screenshot next to the transcript.
struct FailureArtifacts {
    serial: String,
    dir: PathBuf,
}

impl Drop for FailureArtifacts {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        eprintln!(
            "[e2e] failed; saving logcat and screenshot to {}",
            self.dir.display()
        );
        for (file, args) in [
            ("logcat.txt", &["logcat", "-d", "-v", "threadtime"][..]),
            (
                "failure-screenshot.png",
                &["exec-out", "screencap", "-p"][..],
            ),
            ("dumpsys-window.txt", &["shell", "dumpsys", "window"][..]),
        ] {
            if let Ok(out) = Command::new(adb_bin())
                .arg("-s")
                .arg(&self.serial)
                .args(args)
                .output()
            {
                let _ = std::fs::write(self.dir.join(file), out.stdout);
            }
        }
    }
}

const LOCK_AFTER_TIMEOUT: &str = "lock_screen_lock_after_timeout";

/// Clears the round-trip PIN and restores `lock_screen_lock_after_timeout`,
/// even when the test fails midway.
struct ClearPin<'a> {
    serial: &'a str,
    /// The setting's previous value; `None` when it was unset.
    lock_after: Option<String>,
}

impl Drop for ClearPin<'_> {
    fn drop(&mut self) {
        let _ = Command::new(adb_bin())
            .args(["-s", self.serial, "shell", "locksettings", "clear", "--old"])
            .arg(ROUNDTRIP_PIN)
            .status();
        let mut restore = Command::new(adb_bin());
        restore.args(["-s", self.serial, "shell", "settings"]);
        match &self.lock_after {
            Some(v) => restore.args(["put", "secure", LOCK_AFTER_TIMEOUT, v]),
            None => restore.args(["delete", "secure", LOCK_AFTER_TIMEOUT]),
        };
        let _ = restore.status();
    }
}

fn config(serial: &str) -> String {
    let mut android = String::from("[android]\n");
    android += &format!("adb = {:?}\n", adb_bin());
    android += "startup_timeout_secs = 90\n";
    if let (Some(s), Some(t)) = (env("AAT_E2E_UIA2_SERVER_APK"), env("AAT_E2E_UIA2_TEST_APK")) {
        android += &format!("server_apk = {s:?}\ntest_apk = {t:?}\n");
    }
    // The PIN is passed to unlock_device explicitly, so the config holds none.
    format!("{android}\n[devices.{serial:?}]\n")
}

#[test]
fn android_end_to_end() {
    if !harness::enabled() || !harness::platform_selected("android") {
        eprintln!("skipping Android E2E: set AAT_E2E=1 (and AAT_E2E_PLATFORM=android)");
        return;
    }
    let serial = env("AAT_E2E_ANDROID_SERIAL").unwrap_or_else(only_serial);
    let artifacts = harness::artifacts_dir("android");
    let _failure = FailureArtifacts {
        serial: serial.clone(),
        dir: artifacts.clone(),
    };
    // Best effort: some devices refuse to clear a log buffer.
    let _ = Command::new(adb_bin())
        .args(["-s", &serial, "logcat", "-c"])
        .status();
    if let Some(apk) = env("AAT_E2E_AUT_APK") {
        adb(&serial, &["install", "-r", "-g", &apk]);
    }
    assert!(
        adb(&serial, &["shell", "pm", "path", AUT]).contains("package:"),
        "{AUT} (ApiDemos) is not installed; set AAT_E2E_AUT_APK"
    );
    // Screen on and keyguard (without a PIN) out of the way.
    adb(&serial, &["shell", "input", "keyevent", "KEYCODE_WAKEUP"]);
    adb(&serial, &["shell", "wm", "dismiss-keyguard"]);

    let state = tempfile::tempdir().expect("state dir");
    let mut c = McpClient::start(&config(&serial), state.path(), &artifacts);
    c.guard_system_dialogs();
    run(&mut c, &serial, &artifacts);
}

fn run(c: &mut McpClient, serial: &str, artifacts: &Path) {
    step(c, "tools/list");
    let names = c.tool_names();
    for t in [
        "list_devices",
        "start_session",
        "end_session",
        "get_ui_tree",
        "find_elements",
        "get_element",
        "tap",
        "type_text",
        "clear",
        "swipe",
        "long_press",
        "press_key",
        "launch_app",
        "terminate_app",
        "get_active_app",
        "is_locked",
        "lock_device",
        "unlock_device",
        "screenshot",
        "release_device",
    ] {
        assert!(names.iter().any(|n| n == t), "tool {t} missing: {names:?}");
    }

    step(c, "list_devices");
    let devices = c.ok("list_devices", json!({}));
    let me = devices["android"]
        .as_array()
        .and_then(|a| a.iter().find(|d| d["id"] == serial))
        .unwrap_or_else(|| panic!("{serial} not in list_devices: {devices}"))
        .clone();
    assert_eq!(me["lease"]["state"], "available", "{me}");
    let pinned = me["helper"]["pinned"]
        .as_str()
        .expect("helper.pinned")
        .to_string();

    step(c, "start_session");
    let s = c.ok(
        "start_session",
        json!({"device": serial, "platform": "android", "app_id": AUT}),
    );
    assert_eq!(s["device"], serial, "{s}");
    // The emulator has no lock screen PIN and is awake.
    assert_eq!(s["locked"], false, "{s}");
    assert!(
        s["session_id"].as_str().is_some_and(|v| !v.is_empty()),
        "{s}"
    );
    let port = s["host_port"].as_u64().expect("host_port");
    let fwd = forwards(serial);
    assert!(
        fwd.contains(&format!("tcp:{port} tcp:6790")),
        "forward for {port} missing: {fwd}"
    );
    let devices = c.ok("list_devices", json!({}));
    assert!(
        devices["sessions"].to_string().contains(serial),
        "{devices}"
    );
    // start_session left the pinned UiA2 helper installed.
    let helper = devices["android"]
        .as_array()
        .and_then(|a| a.iter().find(|d| d["id"] == serial))
        .map(|d| d["helper"].clone())
        .unwrap_or_default();
    if env("AAT_E2E_UIA2_SERVER_APK").is_none() {
        assert_eq!(helper["installed"], pinned.as_str(), "{helper}");
        assert_eq!(helper["up_to_date"], true, "{helper}");
    }

    step(c, "get_ui_tree");
    let t = c.wait_tree(
        &["\"Accessibility\"", "\"App\"", "id=android:id/text1"],
        UI_TIMEOUT,
    );
    assert!(t.contains("{clickable"), "no clickable flags in tree:\n{t}");
    let raw = c.ok("get_ui_tree", json!({"raw": true}));
    assert!(raw.to_string().contains("hierarchy"), "raw tree: {raw}");
    let filtered = c.ok(
        "get_ui_tree",
        json!({"filter_by": "text", "filter_value": "App"}),
    );
    assert!(filtered["matches"].as_u64().unwrap_or(0) >= 1, "{filtered}");
    let clickable = c.ok("get_ui_tree", json!({"filter_by": "clickable"}));
    assert!(
        clickable["matches"].as_u64().unwrap_or(0) >= 1,
        "{clickable}"
    );

    step(c, "find_elements / get_element");
    let items = c.ok(
        "find_elements",
        json!({"by": "id", "value": "android:id/text1"}),
    );
    assert!(items["count"].as_u64().unwrap() >= 5, "{items}");
    let app = c.find_one("text", "App", UI_TIMEOUT);
    let el = c.ok(
        "get_element",
        json!({"element_id": app["id"], "attributes": ["resource-id", "clickable"]}),
    );
    assert_eq!(el["text"], "App", "{el}");
    assert_eq!(el["attributes"]["resource-id"], "android:id/text1", "{el}");
    assert_eq!(el["identifier"], "android:id/text1", "{el}");
    assert!(
        el["class"].as_str().is_some_and(|c| c.contains("TextView")),
        "{el}"
    );
    // Match modes: an exact search for a partial label finds nothing but
    // says which mode would; prefix finds it, with its details.
    let none = c.ok(
        "find_elements",
        json!({"by": "text", "value": "Accessibilit"}),
    );
    assert_eq!(none["count"], 0, "{none}");
    assert_eq!(none["suggestion"]["match"], "prefix", "{none}");
    let pre = c.ok(
        "find_elements",
        json!({"by": "text", "value": "accessibilit", "match": "prefix", "ignore_case": true}),
    );
    assert!(pre["count"].as_u64().unwrap_or(0) >= 1, "{pre}");
    assert!(pre["elements"][0]["class"].is_string(), "{pre}");
    let none = c.ok(
        "find_elements",
        json!({"by": "id", "value": "no_such_view_e2e"}),
    );
    assert_eq!(none["count"], 0, "{none}");

    step(c, "tap element -> App submenu");
    c.ok("tap", json!({"element_id": app["id"]}));
    c.wait_tree(&["\"Activity\"", "\"Alarm\""], UI_TIMEOUT);
    step(c, "stale element id is an app error");
    let e = c.err("tap", json!({"element_id": app["id"]}));
    assert_eq!(e["kind"], "app", "{e}");

    step(c, "press_key back");
    c.ok("press_key", json!({"key": "back"}));
    c.wait_tree(&["\"Accessibility\"", "\"Animation\""], UI_TIMEOUT);

    step(c, "swipe");
    let (w, h) = screen_size(serial);
    c.ok(
        "swipe",
        json!({"from_x": w / 2.0, "from_y": h * 0.8, "to_x": w / 2.0, "to_y": h * 0.25, "duration_ms": 300}),
    );
    c.wait_tree(&["\"Views\""], UI_TIMEOUT);
    c.ok(
        "swipe",
        json!({"from_x": w / 2.0, "from_y": h * 0.3, "to_x": w / 2.0, "to_y": h * 0.85}),
    );
    c.wait_tree(&["\"Accessibility\"", "\"Animation\""], UI_TIMEOUT);

    step(c, "long_press");
    // On the action-bar title: a long press on a list item opens it.
    let title = c.find_one("text", "API Demos", UI_TIMEOUT);
    c.ok(
        "long_press",
        json!({"element_id": title["id"], "duration_ms": 600}),
    );
    c.wait_tree(&["\"Accessibility\"", "\"Animation\""], UI_TIMEOUT);

    step(c, "tap by coordinates");
    let content = c.find_one("text", "Content", UI_TIMEOUT);
    let r = &content["rect"];
    let (x, y) = (
        r["x"].as_f64().unwrap() + r["width"].as_f64().unwrap() / 2.0,
        r["y"].as_f64().unwrap() + r["height"].as_f64().unwrap() / 2.0,
    );
    c.ok("tap", json!({"x": x, "y": y}));
    c.wait_tree(&["\"Assets\"", "\"Provider\""], UI_TIMEOUT);
    c.ok("press_key", json!({"key": "back"}));
    c.wait_tree(&["\"Accessibility\""], UI_TIMEOUT);

    step(c, "launch_app activity, type_text / clear");
    let l = c.ok("launch_app", json!({"app_id": AUT_CONTROLS}));
    assert_eq!(l["locked"], false, "{l}");
    let edit = c.find_one("id", "edit", UI_TIMEOUT);
    c.ok(
        "type_text",
        json!({"element_id": edit["id"], "text": "hello e2e"}),
    );
    let el = c.ok("get_element", json!({"element_id": edit["id"]}));
    assert_eq!(el["text"], "hello e2e", "{el}");
    c.ok("clear", json!({"element_id": edit["id"]}));
    let el = c.ok("get_element", json!({"element_id": edit["id"]}));
    assert_ne!(el["text"], "hello e2e", "{el}");
    step(c, "type_text into the focused element");
    c.ok("tap", json!({"element_id": edit["id"]}));
    c.ok("type_text", json!({"text": "focused"}));
    let edit = c.find_one("id", "edit", UI_TIMEOUT);
    let el = c.ok("get_element", json!({"element_id": edit["id"]}));
    assert!(
        el["text"].as_str().unwrap_or_default().contains("focused"),
        "{el}"
    );

    step(c, "get_active_app / terminate_app / launch_app");
    let a = c.ok("get_active_app", json!({}));
    assert_eq!(a["package"], AUT, "{a}");
    c.ok("terminate_app", json!({"app_id": AUT}));
    c.poll(
        "AUT to leave the foreground",
        UI_TIMEOUT,
        "get_active_app",
        json!({}),
        |a| (a["package"] != AUT).then_some(()),
    );
    c.ok("launch_app", json!({"app_id": AUT}));
    c.poll(
        "AUT in the foreground",
        UI_TIMEOUT,
        "get_active_app",
        json!({}),
        |a| (a["package"] == AUT).then_some(()),
    );
    c.wait_tree(&["\"Accessibility\""], UI_TIMEOUT);

    if env("AAT_E2E_PIN_ROUNDTRIP").as_deref() == Some("1") {
        pin_roundtrip(c, serial);
    } else if let Some(pin) = env("AAT_E2E_DEVICE_PIN") {
        step(c, "lock / unlock with the device's existing PIN");
        lock_unlock(c, serial, &pin);
    } else {
        eprintln!("[e2e] lock/unlock skipped (set AAT_E2E_PIN_ROUNDTRIP=1 or AAT_E2E_DEVICE_PIN)");
    }

    step(c, "screenshot");
    let shot = c.call("screenshot", json!({}));
    assert!(!shot.is_error, "screenshot: {}", shot.text);
    use base64::Engine as _;
    let png = base64::engine::general_purpose::STANDARD
        .decode(shot.image.expect("image content"))
        .expect("base64 screenshot");
    assert!(png.starts_with(b"\x89PNG"), "screenshot is not a PNG");
    std::fs::write(artifacts.join("final-screenshot.png"), png).unwrap();

    step(c, "end_session");
    let end = c.ok("end_session", json!({}));
    assert_eq!(end["session_delete"], "ok", "{end}");
    let fwd = forwards(serial);
    assert!(
        !fwd.contains(&format!("tcp:{port} ")),
        "forward for {port} still present: {fwd}"
    );
    let e = c.err("get_ui_tree", json!({}));
    assert_eq!(e["code"], "no_session", "{e}");
    let devices = c.ok("list_devices", json!({}));
    let me = devices["android"]
        .as_array()
        .and_then(|a| a.iter().find(|d| d["id"] == serial))
        .cloned()
        .unwrap_or_default();
    assert_eq!(me["lease"]["state"], "available", "{devices}");
}

fn wait_locked(c: &mut McpClient, serial: &str, locked: bool) {
    c.poll(
        &format!("is_locked == {locked}"),
        Duration::from_secs(20),
        "is_locked",
        json!({"device": serial}),
        |r| (r["locked"] == locked).then_some(()),
    );
}

fn lock_unlock(c: &mut McpClient, serial: &str, pin: &str) {
    c.ok("lock_device", json!({}));
    wait_locked(c, serial, true);
    let r = c.ok("unlock_device", json!({"pin": pin}));
    assert_eq!(r["outcome"]["was_locked"], true, "{r}");
    assert_eq!(r["outcome"]["locked_after"], false, "{r}");
    wait_locked(c, serial, false);
}

/// Sets a PIN, locks, checks a wrong PIN is reported as `unlock_failed`,
/// unlocks with the right one and clears the PIN again.
fn pin_roundtrip(c: &mut McpClient, serial: &str) {
    step(c, "PIN round-trip: set PIN");
    let lock_after = adb(
        serial,
        &["shell", "settings", "get", "secure", LOCK_AFTER_TIMEOUT],
    )
    .trim()
    .to_string();
    adb(serial, &["shell", "locksettings", "set-pin", ROUNDTRIP_PIN]);
    let _clear = ClearPin {
        serial,
        lock_after: (lock_after != "null" && !lock_after.is_empty()).then_some(lock_after),
    };
    // Lock as soon as the screen goes off.
    adb(
        serial,
        &[
            "shell",
            "settings",
            "put",
            "secure",
            LOCK_AFTER_TIMEOUT,
            "0",
        ],
    );
    wait_locked(c, serial, false);

    step(c, "PIN round-trip: lock, wrong PIN");
    c.ok("lock_device", json!({}));
    wait_locked(c, serial, true);
    let e = c.err("unlock_device", json!({"pin": "0000"}));
    assert_eq!(e["code"], "unlock_failed", "{e}");
    assert!(
        !e.to_string().contains(ROUNDTRIP_PIN),
        "error leaks the PIN: {e}"
    );
    let l = c.ok("is_locked", json!({"device": serial}));
    assert_eq!(l["locked"], true, "unlocked by a wrong PIN: {l}");

    step(c, "PIN round-trip: lock, right PIN");
    lock_unlock(c, serial, ROUNDTRIP_PIN);

    step(c, "PIN round-trip: clear PIN");
    adb(
        serial,
        &["shell", "locksettings", "clear", "--old", ROUNDTRIP_PIN],
    );
}
