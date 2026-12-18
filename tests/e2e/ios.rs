//! iOS E2E: prebuilt (unsigned) WebDriverAgent on a booted simulator, with
//! the built-in Settings app as the app under test. Lock/unlock is not covered:
//! simulators have no passcode screen, and the ESP32 path needs hardware.
//!
//! Environment:
//! - `AAT_E2E=1`, `AAT_E2E_PLATFORM=ios` (both required)
//! - `AAT_E2E_IOS_UDID`: booted simulator UDID, with
//!   `com.facebook.WebDriverAgentRunner.xctrunner` installed (see
//!   `ci/ios-sim-setup.sh`). WDA listens on the host's port 8100 directly.

use std::time::Duration;

use serde_json::json;

use crate::harness::{self, McpClient, env, step};

const AUT: &str = "com.apple.Preferences";
const SPRINGBOARD: &str = "com.apple.springboard";
const WDA_BUNDLE: &str = "com.facebook.WebDriverAgentRunner.xctrunner";
const UI_TIMEOUT: Duration = Duration::from_secs(30);

fn config(udid: &str) -> String {
    format!(
        r#"[ios]
forward_command = []
wda_launch_command = ["xcrun", "simctl", "launch", "{{udid}}", "{WDA_BUNDLE}"]
list_command = ["echo", "{udid}"]
startup_timeout_secs = 180
"#
    )
}

/// On failure, saves the simulator screenshot and recent logs.
struct FailureArtifacts {
    udid: String,
    dir: std::path::PathBuf,
}

impl Drop for FailureArtifacts {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        let shot = self.dir.join("failure-screenshot.png");
        let _ = std::process::Command::new("xcrun")
            .args(["simctl", "io", &self.udid, "screenshot"])
            .arg(&shot)
            .status();
        if let Ok(out) = std::process::Command::new("xcrun")
            .args([
                "simctl", "spawn", &self.udid, "log", "show", "--last", "10m", "--style", "compact",
            ])
            .output()
        {
            let _ = std::fs::write(self.dir.join("simulator.log"), out.stdout);
        }
    }
}

#[test]
fn ios_simulator_end_to_end() {
    if !harness::enabled() || !harness::platform_selected("ios") {
        eprintln!("skipping iOS E2E: set AAT_E2E=1 and AAT_E2E_PLATFORM=ios");
        return;
    }
    let udid = env("AAT_E2E_IOS_UDID").expect("set AAT_E2E_IOS_UDID to a booted simulator");
    let artifacts = harness::artifacts_dir("ios");
    let _failure = FailureArtifacts {
        udid: udid.clone(),
        dir: artifacts.clone(),
    };
    let state = tempfile::tempdir().expect("state dir");
    let mut c = McpClient::start(&config(&udid), state.path(), &artifacts);
    let c = &mut c;

    step(c, "list_devices");
    let devices = c.ok("list_devices", json!({}));
    assert!(devices["ios"].to_string().contains(&udid), "{devices}");

    step(c, "start_session (launches WDA)");
    let s = c.ok(
        "start_session",
        json!({"device": udid, "platform": "ios", "app_id": AUT}),
    );
    assert!(
        s["session_id"].as_str().is_some_and(|v| !v.is_empty()),
        "{s}"
    );

    step(c, "terminate_app / launch_app / get_active_app");
    c.ok("terminate_app", json!({"app_id": AUT}));
    c.poll(
        "Settings to leave the foreground",
        UI_TIMEOUT,
        "get_active_app",
        json!({}),
        |a| (a["bundleId"] != AUT).then_some(()),
    );
    let l = c.ok("launch_app", json!({"app_id": AUT}));
    assert_eq!(l["locked"], false, "simulators are never locked: {l}");
    c.poll(
        "Settings in the foreground",
        UI_TIMEOUT,
        "get_active_app",
        json!({}),
        |a| (a["bundleId"] == AUT).then_some(()),
    );

    step(c, "get_ui_tree");
    let t = c.wait_tree(&["label=\"General\""], UI_TIMEOUT);
    assert!(t.contains("Button") || t.contains("Cell"), "{t}");
    let filtered = c.ok(
        "get_ui_tree",
        json!({"filter_by": "accessibility_id", "filter_value": "General"}),
    );
    assert!(filtered["matches"].as_u64().unwrap_or(0) >= 1, "{filtered}");
    let raw = c.ok("get_ui_tree", json!({"raw": true}));
    assert!(
        raw.to_string().contains("XCUIElementTypeApplication"),
        "raw tree: {raw}"
    );

    step(c, "type_text / clear in the search field");
    let field = c.ok(
        "find_elements",
        json!({"by": "class", "value": "XCUIElementTypeSearchField"}),
    );
    if field["count"].as_u64().unwrap_or(0) == 0 {
        // The search field is revealed by pulling the list down.
        c.ok(
            "swipe",
            json!({"from_x": 200, "from_y": 250, "to_x": 200, "to_y": 600}),
        );
    }
    let field = c.find_one("class", "XCUIElementTypeSearchField", UI_TIMEOUT);
    c.ok("tap", json!({"element_id": field["id"]}));
    c.ok(
        "type_text",
        json!({"element_id": field["id"], "text": "Wallpaper"}),
    );
    let el = c.ok(
        "get_element",
        json!({"element_id": field["id"], "attributes": ["value"]}),
    );
    assert!(el.to_string().contains("Wallpaper"), "{el}");
    c.ok("clear", json!({"element_id": field["id"]}));
    // Leave search mode: relaunching restores the root list.
    c.ok("terminate_app", json!({"app_id": AUT}));
    c.ok("launch_app", json!({"app_id": AUT}));

    step(c, "find_elements / tap -> General");
    let general = c.find_one("accessibility_id", "General", UI_TIMEOUT);
    assert!(
        general["label"] == "General" || general["identifier"] == "General",
        "{general}"
    );
    assert!(general["class"].is_string(), "{general}");
    let pre = c.ok(
        "find_elements",
        json!({"by": "accessibility_id", "value": "genera", "match": "prefix", "ignore_case": true}),
    );
    assert!(pre["count"].as_u64().unwrap_or(0) >= 1, "{pre}");
    let general = c.find_one("accessibility_id", "General", UI_TIMEOUT);
    c.ok("tap", json!({"element_id": general["id"]}));
    c.wait_tree(&["label=\"About\""], UI_TIMEOUT);

    step(c, "stale element id is an app error");
    let e = c.err("tap", json!({"element_id": general["id"]}));
    assert_eq!(e["kind"], "app", "{e}");

    step(c, "long_press");
    // On the About cell's label: a long press does not navigate.
    let about = c.find_one("accessibility_id", "About", UI_TIMEOUT);
    c.ok(
        "long_press",
        json!({"element_id": about["id"], "duration_ms": 600}),
    );
    c.wait_tree(&["label=\"About\""], UI_TIMEOUT);

    step(c, "tap by coordinates -> About");
    let about = c.find_one("accessibility_id", "About", UI_TIMEOUT);
    let r = &about["rect"];
    let (x, y) = (
        r["x"].as_f64().unwrap() + r["width"].as_f64().unwrap() / 2.0,
        r["y"].as_f64().unwrap() + r["height"].as_f64().unwrap() / 2.0,
    );
    c.ok("tap", json!({"x": x, "y": y}));
    c.wait_tree(&["label=\"iOS Version\""], UI_TIMEOUT);
    // Back to General: relaunch at the root list and tap it again.
    c.ok("terminate_app", json!({"app_id": AUT}));
    c.ok("launch_app", json!({"app_id": AUT}));
    let general = c.find_one("accessibility_id", "General", UI_TIMEOUT);
    c.ok("tap", json!({"element_id": general["id"]}));
    c.wait_tree(&["label=\"About\""], UI_TIMEOUT);

    step(c, "swipe");
    c.ok(
        "swipe",
        json!({"from_x": 200, "from_y": 650, "to_x": 200, "to_y": 250, "duration_ms": 300}),
    );
    c.ok(
        "swipe",
        json!({"from_x": 200, "from_y": 250, "to_x": 200, "to_y": 650, "duration_ms": 300}),
    );
    c.wait_tree(&["label=\"About\""], UI_TIMEOUT);

    step(c, "press_key home");
    c.ok("press_key", json!({"key": "home"}));
    c.poll(
        "SpringBoard in the foreground",
        UI_TIMEOUT,
        "get_active_app",
        json!({}),
        |a| (a["bundleId"] == SPRINGBOARD).then_some(()),
    );

    step(c, "is_locked (simulator: never locked)");
    let l = c.ok("is_locked", json!({}));
    assert_eq!(l["locked"], false, "{l}");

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
    let end = c.ok("end_session", json!({"stop_helper": true}));
    assert_eq!(end["session_delete"], "ok", "{end}");
    let e = c.err("get_ui_tree", json!({}));
    assert_eq!(e["code"], "no_session", "{e}");
    let devices = c.ok("list_devices", json!({}));
    let me = devices["ios"]
        .as_array()
        .and_then(|a| a.iter().find(|d| d["id"] == udid))
        .cloned()
        .unwrap_or_default();
    assert_eq!(me["lease"]["state"], "available", "{devices}");
}
