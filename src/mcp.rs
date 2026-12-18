//! MCP wire layer (rmcp, stdio). Thin: argument parsing + result shaping.
//!
//! Every failure comes back as a tool result with `isError: true` and a JSON
//! body `{"error": {"kind": "transport"|"app", "code", "message", "hint"}}`.

use std::sync::Arc;

use rmcp::handler::server::{router::tool::ToolRouter, wrapper::Parameters};
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig};
use rmcp::{
    ErrorData, Peer, RoleServer, ServerHandler, ServiceExt, schemars, tool, tool_handler,
    tool_router,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::driver::{Locator, Platform, Target};
use crate::engine::{Engine, UiSource};
use crate::error::{Result, ToolError};

type ToolResult = std::result::Result<CallToolResult, ErrorData>;

/// Shapes an engine result into a tool result (errors carry their kind).
pub fn to_result(r: Result<Value>) -> CallToolResult {
    match r {
        Ok(Value::String(s)) => CallToolResult::success(vec![ContentBlock::text(s)]),
        Ok(v) => CallToolResult::success(vec![ContentBlock::text(v.to_string())]),
        Err(e) => {
            tracing::info!(kind = ?e.kind, code = e.code, "tool error");
            CallToolResult::error(vec![ContentBlock::text(json!({ "error": e }).to_string())])
        }
    }
}

fn target(element_id: Option<String>, x: Option<f64>, y: Option<f64>) -> Result<Target> {
    match (element_id, x, y) {
        (Some(id), None, None) => Ok(Target::Element(id)),
        (None, Some(x), Some(y)) => Ok(Target::Point(x, y)),
        _ => Err(ToolError::invalid(
            "pass either element_id, or both x and y",
        )),
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DeviceArg {
    /// adb serial or iOS UDID. Optional when exactly one session/device exists.
    pub device: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct StartSessionArgs {
    /// adb serial or iOS UDID. When omitted, the first connected device that
    /// matches platform/model and is not leased by another agent is used.
    pub device: Option<String>,
    /// android or ios. Detected from `adb devices` when omitted.
    pub platform: Option<Platform>,
    /// Device selection filter when `device` is omitted: case-insensitive
    /// substring of the adb model (e.g. "Pixel"). Android only.
    pub model: Option<String>,
    /// App to launch: Android package (or package/activity), iOS bundle id.
    pub app_id: Option<String>,
    /// Host port to forward to the helper (default: allocated per device).
    pub port: Option<u16>,
    /// Install/launch the helper if `/status` does not answer (default true).
    pub launch_helper: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct EndSessionArgs {
    pub device: Option<String>,
    /// Also stop the on-device helper (default false: it is reused by the next session).
    pub stop_helper: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ReleaseDeviceArgs {
    /// adb serial or iOS UDID.
    pub udid: String,
    /// Required to free a device leased by another live server process: that
    /// process is terminated (SIGTERM, then SIGKILL). Default false.
    pub force: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct UiTreeArgs {
    pub device: Option<String>,
    /// Return the raw XML page source instead of the compact outline.
    pub raw: Option<bool>,
    /// Only return nodes matching this locator (id, accessibility_id, text, class).
    pub filter_by: Option<Locator>,
    pub filter_value: Option<String>,
    /// native (default): UiA2 helper / WebDriverAgent tree. flutter: widget tree from the
    /// Flutter VM service (debug builds: types, keys, text, global rects);
    /// falls back to native with a note when unavailable.
    pub source: Option<UiSource>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WaitIdleArgs {
    pub device: Option<String>,
    /// Quiet period that counts as idle (default flutter.idle_quiet_ms, 500).
    pub quiet_ms: Option<u64>,
    /// Give up after this long and report idle=false (default 10000).
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FindArgs {
    pub device: Option<String>,
    /// id (resource-id / accessibility identifier, incl. Flutter Semantics identifier),
    /// accessibility_id (content-desc / label), text, class, xpath,
    /// predicate (iOS), class_chain (iOS), uiselector (Android);
    /// flutter_key (ValueKey('x') -> x), flutter_type (e.g. ElevatedButton),
    /// flutter_text: resolved against the Flutter widget tree (debug builds;
    /// flutter_key / flutter_text fall back to id / text otherwise).
    pub by: Locator,
    pub value: String,
    /// Also fetch text and rect for each match (default true).
    pub describe: Option<bool>,
    /// Max elements to return (default 20).
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ElementArgs {
    pub device: Option<String>,
    /// Element ID from find_elements. IDs are ephemeral.
    pub element_id: String,
    /// Attribute names to read (e.g. content-desc, resource-id, enabled; iOS: label, name, value).
    pub attributes: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct TapArgs {
    pub device: Option<String>,
    /// Element to tap; or give x and y (device pixels on Android, points on iOS).
    pub element_id: Option<String>,
    pub x: Option<f64>,
    pub y: Option<f64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct LongPressArgs {
    pub device: Option<String>,
    pub element_id: Option<String>,
    pub x: Option<f64>,
    pub y: Option<f64>,
    /// Hold duration in ms (default 1000).
    pub duration_ms: Option<u64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct TypeArgs {
    pub device: Option<String>,
    pub text: String,
    /// Element to type into; omitted = the focused element.
    pub element_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ClearArgs {
    pub device: Option<String>,
    pub element_id: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SwipeArgs {
    pub device: Option<String>,
    pub from_x: f64,
    pub from_y: f64,
    pub to_x: f64,
    pub to_y: f64,
    /// Default 500 ms.
    pub duration_ms: Option<u64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct KeyArgs {
    pub device: Option<String>,
    /// back, home, enter, delete, tab, space, volume_up, volume_down, menu, app_switch,
    /// escape, power; Android also accepts a raw keycode (e.g. "keycode:66").
    pub key: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct AppArgs {
    pub device: Option<String>,
    /// Android package (or package/activity) / iOS bundle id.
    pub app_id: String,
}

/// Deliberately not `Debug`: carries a PIN.
#[derive(Deserialize, schemars::JsonSchema)]
pub struct UnlockArgs {
    pub device: Option<String>,
    /// Lock-screen PIN/passcode. Optional if configured for the device. Never logged.
    pub pin: Option<String>,
}

#[derive(Clone)]
pub struct AppTesterServer {
    engine: Arc<Engine>,
    #[allow(dead_code)] // used by the tool_handler macro
    tool_router: ToolRouter<Self>,
}

impl AppTesterServer {
    pub fn new(engine: Arc<Engine>) -> Self {
        Self {
            engine,
            tool_router: Self::tool_router(),
        }
    }
}

#[tool_router]
impl AppTesterServer {
    #[tool(
        description = "List connected Android (adb) and iOS devices with their lease state (available, \
                       leased_by_me, leased_by_other with pid/session/age), plus this server's sessions. \
                       Android devices also report the UiA2 helper: installed vs pinned version and \
                       up_to_date (start_session installs the pinned one when needed). iOS devices \
                       report os_version and xcode_supported (false: the Mac's Xcode is too old for that \
                       iOS and start_session fails with xcode_too_old; null when unknown or when WDA is not \
                       launched by xcodebuild). \
                       Also cleans up leases left by crashed servers."
    )]
    async fn list_devices(&self) -> ToolResult {
        Ok(to_result(self.engine.list_devices().await))
    }

    #[tool(
        description = "Start an automation session on a device: leases the device (fails with device_busy if \
                       another agent's server holds it), allocates a per-device host port, sets up the \
                       port forward, makes sure the on-device helper (the UiA2 helper / WebDriverAgent) answers \
                       /status (launching it if needed), creates a helper session and optionally launches app_id."
    )]
    async fn start_session(
        &self,
        peer: Peer<RoleServer>,
        Parameters(a): Parameters<StartSessionArgs>,
    ) -> ToolResult {
        self.engine.set_client(
            peer.peer_info()
                .map(|i| format!("{} {}", i.client_info.name, i.client_info.version)),
        );
        Ok(to_result(
            self.engine
                .start_session(
                    a.device,
                    a.platform,
                    a.model,
                    a.app_id,
                    a.port,
                    a.launch_helper.unwrap_or(true),
                )
                .await,
        ))
    }

    #[tool(
        description = "End the session: deletes the helper session and removes the port forward. \
                          The helper keeps running unless stop_helper=true."
    )]
    async fn end_session(&self, Parameters(a): Parameters<EndSessionArgs>) -> ToolResult {
        Ok(to_result(
            self.engine
                .end_session(a.device.as_deref(), a.stop_helper.unwrap_or(false))
                .await,
        ))
    }

    #[tool(
        description = "Free a device lease. Your own lease ends your session on it. A lease held by a crashed \
                       server is cleaned up. A lease held by another live (e.g. stuck) server needs force=true, \
                       which terminates that server process."
    )]
    async fn release_device(&self, Parameters(a): Parameters<ReleaseDeviceArgs>) -> ToolResult {
        Ok(to_result(
            self.engine
                .release_device(&a.udid, a.force.unwrap_or(false))
                .await,
        ))
    }

    #[tool(
        description = "Read the current UI as a compact annotated outline: one line per meaningful node with \
                       class, \"text\", label= (content-desc / accessibility label), id= (resource-id / \
                       accessibility identifier), value=, [x,y wxh] and {flags}. Use filter_by/filter_value to \
                       return only matching nodes, raw=true for the XML source. source=\"flutter\" returns the \
                       Flutter widget tree instead (type, key=, \"text\", global [x,y wxh]) when the app is a \
                       debug build with a reachable Dart VM service."
    )]
    async fn get_ui_tree(&self, Parameters(a): Parameters<UiTreeArgs>) -> ToolResult {
        let filter = match (a.filter_by, a.filter_value) {
            (Some(by), Some(v)) => Some((by, v)),
            (None, None) => None,
            _ => {
                return Ok(to_result(Err(ToolError::invalid(
                    "pass both filter_by and filter_value",
                ))));
            }
        };
        Ok(to_result(
            self.engine
                .get_ui_tree(
                    a.device.as_deref(),
                    a.raw.unwrap_or(false),
                    filter,
                    a.source.unwrap_or_default(),
                )
                .await,
        ))
    }

    #[tool(
        description = "Find elements and return their (ephemeral) element IDs, with text and rect. \
                          Re-run after the UI changes; old IDs go stale."
    )]
    async fn find_elements(&self, Parameters(a): Parameters<FindArgs>) -> ToolResult {
        Ok(to_result(
            self.engine
                .find_elements(
                    a.device.as_deref(),
                    a.by,
                    &a.value,
                    a.describe.unwrap_or(true),
                    a.limit.unwrap_or(20),
                )
                .await,
        ))
    }

    #[tool(description = "Get an element's text, rect and the requested attributes.")]
    async fn get_element(&self, Parameters(a): Parameters<ElementArgs>) -> ToolResult {
        Ok(to_result(
            self.engine
                .get_element(
                    a.device.as_deref(),
                    &a.element_id,
                    &a.attributes.unwrap_or_default(),
                )
                .await,
        ))
    }

    #[tool(description = "Tap an element (element_id) or a screen coordinate (x, y).")]
    async fn tap(&self, Parameters(a): Parameters<TapArgs>) -> ToolResult {
        let r = match target(a.element_id, a.x, a.y) {
            Ok(t) => self.engine.tap(a.device.as_deref(), t).await,
            Err(e) => Err(e),
        };
        Ok(to_result(r))
    }

    #[tool(
        description = "Type text into an element, or into the focused element when element_id is omitted."
    )]
    async fn type_text(&self, Parameters(a): Parameters<TypeArgs>) -> ToolResult {
        Ok(to_result(
            self.engine
                .type_text(a.device.as_deref(), a.element_id.as_deref(), &a.text)
                .await,
        ))
    }

    #[tool(description = "Clear a text field.")]
    async fn clear(&self, Parameters(a): Parameters<ClearArgs>) -> ToolResult {
        Ok(to_result(
            self.engine.clear(a.device.as_deref(), &a.element_id).await,
        ))
    }

    #[tool(description = "Swipe/drag from one coordinate to another.")]
    async fn swipe(&self, Parameters(a): Parameters<SwipeArgs>) -> ToolResult {
        Ok(to_result(
            self.engine
                .swipe(
                    a.device.as_deref(),
                    (a.from_x, a.from_y),
                    (a.to_x, a.to_y),
                    a.duration_ms.unwrap_or(500),
                )
                .await,
        ))
    }

    #[tool(description = "Long-press an element or coordinate.")]
    async fn long_press(&self, Parameters(a): Parameters<LongPressArgs>) -> ToolResult {
        let r = match target(a.element_id, a.x, a.y) {
            Ok(t) => {
                self.engine
                    .long_press(a.device.as_deref(), t, a.duration_ms.unwrap_or(1000))
                    .await
            }
            Err(e) => Err(e),
        };
        Ok(to_result(r))
    }

    #[tool(
        description = "Press a device key: back (Android), home, enter, delete, tab, space, volume_up, \
                          volume_down, menu, app_switch; Android also takes keycode:<n>."
    )]
    async fn press_key(&self, Parameters(a): Parameters<KeyArgs>) -> ToolResult {
        Ok(to_result(
            self.engine.press_key(a.device.as_deref(), &a.key).await,
        ))
    }

    #[tool(description = "Launch (or bring to foreground) an app by package / bundle id.")]
    async fn launch_app(&self, Parameters(a): Parameters<AppArgs>) -> ToolResult {
        Ok(to_result(
            self.engine.launch_app(a.device.as_deref(), &a.app_id).await,
        ))
    }

    #[tool(description = "Terminate an app by package / bundle id. The helper keeps running.")]
    async fn terminate_app(&self, Parameters(a): Parameters<AppArgs>) -> ToolResult {
        Ok(to_result(
            self.engine
                .terminate_app(a.device.as_deref(), &a.app_id)
                .await,
        ))
    }

    #[tool(
        description = "Wait until the UI settles. With a Flutter VM service: no Flutter.Frame event for quiet_ms \
                       (plus ext.flutter.driver waitUntilNoTransientCallbacks when Tier 2 is enabled). \
                       Otherwise: two identical native page sources quiet_ms apart. Returns idle=false on timeout."
    )]
    async fn wait_for_idle(&self, Parameters(a): Parameters<WaitIdleArgs>) -> ToolResult {
        Ok(to_result(
            self.engine
                .wait_for_idle(a.device.as_deref(), a.quiet_ms, a.timeout_ms)
                .await,
        ))
    }

    #[tool(
        description = "Report the foreground app (Android package/activity, iOS bundleId/pid) and \
                       flutter: {available, mode, capabilities} (re-detects the Flutter VM service when the \
                       foreground app changed or the connection was lost)."
    )]
    async fn get_active_app(&self, Parameters(a): Parameters<DeviceArg>) -> ToolResult {
        Ok(to_result(
            self.engine.get_active_app(a.device.as_deref()).await,
        ))
    }

    #[tool(description = "Report whether the device's lock screen is showing.")]
    async fn is_locked(&self, Parameters(a): Parameters<DeviceArg>) -> ToolResult {
        Ok(to_result(self.engine.is_locked(a.device.as_deref()).await))
    }

    #[tool(
        description = "Unlock the device's secure lock screen with its PIN/passcode (pass pin, or configure it). \
                       Works the same on Android and iOS; the mechanism is handled internally. The PIN is never logged."
    )]
    async fn unlock_device(&self, Parameters(a): Parameters<UnlockArgs>) -> ToolResult {
        Ok(to_result(
            self.engine.unlock_device(a.device.as_deref(), a.pin).await,
        ))
    }

    #[tool(description = "Lock the device (screen off).")]
    async fn lock_device(&self, Parameters(a): Parameters<DeviceArg>) -> ToolResult {
        Ok(to_result(
            self.engine.lock_device(a.device.as_deref()).await,
        ))
    }

    #[tool(
        description = "Take a PNG screenshot. Fallback only: prefer get_ui_tree / find_elements."
    )]
    async fn screenshot(&self, Parameters(a): Parameters<DeviceArg>) -> ToolResult {
        Ok(match self.engine.screenshot(a.device.as_deref()).await {
            Ok(b64) => CallToolResult::success(vec![ContentBlock::image(b64, "image/png")]),
            Err(e) => to_result(Err(e)),
        })
    }
}

const INSTRUCTIONS: &str = "Drives native mobile apps through on-device UI automation (Android: the UiA2 helper, \
iOS WebDriverAgent). Flow: list_devices -> start_session -> get_ui_tree / find_elements -> tap / type_text / swipe. \
Element IDs are ephemeral: after any UI change, re-query instead of reusing old IDs. Tool errors carry \
error.kind: 'transport' (port forward / helper / adb / keyboard plumbing broke: end_session + start_session) or \
'app' (element missing or stale, app crashed, wrong PIN, bad arguments: re-read the UI). If the device is locked, \
call unlock_device. screenshot is a fallback only. Devices are leased per server process: \
start_session fails with code device_busy while another agent uses the device; pick another one or wait. \
Flutter debug builds: start_session / get_active_app report flutter.available; then get_ui_tree \
source=flutter, find_elements by flutter_key / flutter_type / flutter_text, and wait_for_idle before reading. \
Taps on flutter: element IDs go through the native driver at the widget's rect.";

#[tool_handler]
impl ServerHandler for AppTesterServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                "agentic-app-tester",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(INSTRUCTIONS)
    }
}

/// Serves MCP over stdin/stdout until the client disconnects.
pub async fn serve(engine: Arc<Engine>) -> anyhow::Result<()> {
    let service = AppTesterServer::new(engine)
        .serve(rmcp::transport::stdio())
        .await?;
    service.waiting().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::code;

    fn text(r: &CallToolResult) -> String {
        match &r.content[0] {
            ContentBlock::Text(t) => t.text.clone(),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn errors_are_classified_in_tool_results() {
        let r = to_result(Err(ToolError::transport(code::HELPER_UNREACHABLE, "down")));
        assert_eq!(r.is_error, Some(true));
        let v: Value = serde_json::from_str(&text(&r)).unwrap();
        assert_eq!(v["error"]["kind"], "transport");
        assert_eq!(v["error"]["code"], "helper_unreachable");

        let r = to_result(Err(crate::error::classify_w3c(
            "stale element reference",
            "",
        )));
        let v: Value = serde_json::from_str(&text(&r)).unwrap();
        assert_eq!(v["error"]["kind"], "app");
        assert_eq!(v["error"]["code"], "stale_element");
    }

    #[test]
    fn success_results() {
        let r = to_result(Ok(json!("tree")));
        assert_ne!(r.is_error, Some(true));
        assert_eq!(text(&r), "tree");
        assert_eq!(text(&to_result(Ok(json!({"a": 1})))), r#"{"a":1}"#);
    }

    #[test]
    fn target_validation() {
        assert_eq!(
            target(Some("e".into()), None, None).unwrap(),
            Target::Element("e".into())
        );
        assert_eq!(
            target(None, Some(1.0), Some(2.0)).unwrap(),
            Target::Point(1.0, 2.0)
        );
        assert!(target(Some("e".into()), Some(1.0), None).is_err());
        assert!(target(None, None, None).is_err());
    }

    #[test]
    fn all_tools_are_registered() {
        let names: Vec<String> = AppTesterServer::tool_router()
            .list_all()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        for t in [
            "list_devices",
            "start_session",
            "end_session",
            "release_device",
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
            "unlock_device",
            "lock_device",
            "screenshot",
            "wait_for_idle",
        ] {
            assert!(names.contains(&t.to_string()), "missing {t}");
        }
    }
}
