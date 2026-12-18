//! Error model shared by every layer.
//!
//! Every failure is classified as either a **transport** failure (the plumbing
//! between this server and the app is broken: port forward dropped, helper
//! crashed or not installed, WDA unsigned/unreachable, adb/bt-kbd missing) or an
//! **app** failure (the request reached the device but the app-under-test said
//! no: element missing or stale, AUT crashed, wrong PIN, bad arguments).
//!
//! The agent uses the kind to decide what to do next: transport errors call for
//! restarting the session/helper, app errors for re-reading the UI tree.

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// Port forward, helper process, adb/iproxy/bt-kbd or WDA plumbing failed.
    Transport,
    /// The device answered, but the app/element/request was not valid.
    App,
}

/// Stable machine-readable error codes (the `code` field in tool results).
pub mod code {
    pub const HELPER_UNREACHABLE: &str = "helper_unreachable";
    pub const HELPER_START_FAILED: &str = "helper_start_failed";
    pub const HELPER_PROTOCOL: &str = "helper_protocol_error";
    /// Installing the UiA2 helper APKs failed (`INSTALL_FAILED_*`, OEM block).
    pub const HELPER_INSTALL_FAILED: &str = "helper_install_failed";
    /// Downloading the pinned UiA2 helper release failed.
    pub const HELPER_DOWNLOAD_FAILED: &str = "helper_download_failed";
    /// A downloaded UiA2 helper APK did not match its pinned SHA-256.
    pub const HELPER_CHECKSUM_MISMATCH: &str = "helper_checksum_mismatch";
    /// The UiA2 helper settings in the config are invalid (version without
    /// hashes, malformed hash, only one local APK, unreadable local APK).
    pub const HELPER_CONFIG_INVALID: &str = "helper_config_invalid";
    /// An external command (adb, iproxy, …) did not finish in time.
    pub const COMMAND_TIMED_OUT: &str = "command_timed_out";
    pub const SESSION_LOST: &str = "session_lost";
    pub const UNSUPPORTED_ROUTE: &str = "unsupported_route";
    pub const COMMAND_FAILED: &str = "command_failed";
    pub const COMMAND_NOT_FOUND: &str = "command_not_found";
    pub const PORT_UNAVAILABLE: &str = "port_unavailable";
    pub const KEYBOARD_NOT_CONNECTED: &str = "keyboard_not_connected";
    pub const NO_SUCH_ELEMENT: &str = "no_such_element";
    pub const STALE_ELEMENT: &str = "stale_element";
    pub const APP_CRASHED: &str = "app_crashed";
    pub const SESSION_NOT_CREATED: &str = "session_not_created";
    pub const INVALID_ARGUMENT: &str = "invalid_argument";
    pub const NO_SESSION: &str = "no_session";
    pub const UNSUPPORTED: &str = "unsupported";
    pub const UNLOCK_FAILED: &str = "unlock_failed";
    pub const APP_ERROR: &str = "app_error";
    /// Another server process holds the device lease.
    pub const DEVICE_BUSY: &str = "device_busy";
    /// The lease state directory could not be used.
    pub const LEASE_ERROR: &str = "lease_error";
    /// The Dart VM service could not be reached (forward / WebSocket).
    pub const VM_SERVICE_UNREACHABLE: &str = "vm_service_unreachable";
    /// The VM service connection dropped (hot restart, app killed) or a
    /// request to it timed out.
    pub const VM_SERVICE_LOST: &str = "vm_service_lost";
    /// The Flutter app answered a VM service request with an error.
    pub const FLUTTER_ERROR: &str = "flutter_error";

    // WebDriverAgent provisioning (`[ios.wda]`, see `crate::wda`). All transport.
    /// Provisioning is enabled but a required setting / env var is missing.
    pub const WDA_NOT_CONFIGURED: &str = "wda_not_configured";
    /// `xcodebuild build-for-testing` failed for an unrecognised reason.
    pub const WDA_BUILD_FAILED: &str = "wda_build_failed";
    /// Installing / signing WDA on the device failed for an unrecognised reason.
    pub const WDA_INSTALL_FAILED: &str = "wda_install_failed";
    /// No usable code signing certificate / account for the team.
    pub const SIGNING_IDENTITY_MISSING: &str = "signing_identity_missing";
    /// codesign could not use the key: the keychain is locked.
    pub const KEYCHAIN_LOCKED: &str = "keychain_locked";
    pub const PROFILE_EXPIRED: &str = "profile_expired";
    /// No provisioning profile matches the bundle id / device.
    pub const PROFILE_MISSING: &str = "profile_missing";
    /// The device does not trust the developer certificate yet.
    pub const DEVELOPER_CERT_NOT_TRUSTED: &str = "developer_cert_not_trusted";
    /// iOS 17+ needs a RemoteXPC tunnel (go-ios agent) that is not running.
    pub const TUNNEL_MISSING: &str = "tunnel_missing";
    /// The device was locked while XCTest tried to launch WDA (confirmed
    /// with `devicectl` where available).
    pub const DEVICE_LOCKED: &str = "device_locked";
    /// iOS 17+ has not been allowed to run UI automation: "Enable UI
    /// Automation" (Settings, Developer) is off, or its Touch ID / passcode
    /// confirmation is waiting on the phone. Never treated as locked.
    pub const UI_AUTOMATION_DISABLED: &str = "ui_automation_disabled";
    /// The selected Xcode's iOS SDK is older than the device's iOS (major
    /// version), so XCTest cannot run WebDriverAgent there. Install a newer
    /// Xcode; no device setting fixes it.
    pub const XCODE_TOO_OLD: &str = "xcode_too_old";
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, thiserror::Error)]
#[error("{kind:?} error [{code}]: {message}")]
pub struct ToolError {
    pub kind: ErrorKind,
    pub code: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl ToolError {
    pub fn transport(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Transport,
            code,
            message: message.into(),
            hint: None,
        }
    }

    pub fn app(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::App,
            code,
            message: message.into(),
            hint: None,
        }
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::app(code::INVALID_ARGUMENT, message)
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub fn is_transport(&self) -> bool {
        self.kind == ErrorKind::Transport
    }
}

pub type Result<T, E = ToolError> = std::result::Result<T, E>;

/// Default hint attached to element errors: IDs are ephemeral.
pub const STALE_HINT: &str =
    "Element IDs are ephemeral. Call get_ui_tree or find_elements again and use the fresh ID.";

/// Classifies a W3C WebDriver error (`value.error`) returned by the UiA2
/// helper or WebDriverAgent.
pub fn classify_w3c(error: &str, message: &str) -> ToolError {
    let msg = if message.is_empty() {
        error.to_string()
    } else {
        format!("{error}: {message}")
    };
    let lower = message.to_ascii_lowercase();
    match error {
        "stale element reference" => ToolError::app(code::STALE_ELEMENT, msg).with_hint(STALE_HINT),
        "no such element" => ToolError::app(code::NO_SUCH_ELEMENT, msg).with_hint(
            "The element is not on screen. Re-read the UI tree; it may need scrolling or a different locator.",
        ),
        "invalid session id" => ToolError::transport(code::SESSION_LOST, msg).with_hint(
            "The helper no longer knows this session (it restarted or crashed). Call end_session then start_session.",
        ),
        "unknown command" | "unknown method" => ToolError::transport(code::UNSUPPORTED_ROUTE, msg)
            .with_hint("The helper does not support this route; check the helper version."),
        "session not created" => ToolError::app(code::SESSION_NOT_CREATED, msg)
            .with_hint("Check the app id / bundle id is installed and the device is unlocked."),
        "invalid argument" | "invalid selector" | "invalid element state"
        | "element not interactable" => ToolError::app(code::INVALID_ARGUMENT, msg),
        _ if lower.contains("crash") || lower.contains("is not running") || lower.contains("not running anymore") => {
            ToolError::app(code::APP_CRASHED, msg).with_hint(
                "The app under test appears to have crashed or exited. Relaunch it with launch_app; the helper is still up.",
            )
        }
        _ => ToolError::app(code::APP_ERROR, msg),
    }
}

/// Classifies a legacy JSONWP numeric status code.
pub fn classify_jsonwp(status: i64, message: &str) -> ToolError {
    let name = match status {
        6 => "invalid session id",
        7 => "no such element",
        9 => "unknown command",
        10 => "stale element reference",
        12 => "invalid element state",
        32 => "invalid selector",
        33 => "session not created",
        _ => "unknown error",
    };
    classify_w3c(name, message)
}

/// Removes every occurrence of `secret` from `text` (used on subprocess
/// stderr so PINs never leak into tool results or logs).
pub fn redact(text: &str, secret: &str) -> String {
    if secret.is_empty() {
        text.to_string()
    } else {
        text.replace(secret, "***")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn w3c_errors_are_classified() {
        let cases = [
            (
                "stale element reference",
                "",
                ErrorKind::App,
                code::STALE_ELEMENT,
            ),
            (
                "no such element",
                "x",
                ErrorKind::App,
                code::NO_SUCH_ELEMENT,
            ),
            (
                "invalid session id",
                "",
                ErrorKind::Transport,
                code::SESSION_LOST,
            ),
            (
                "unknown command",
                "",
                ErrorKind::Transport,
                code::UNSUPPORTED_ROUTE,
            ),
            (
                "unknown method",
                "",
                ErrorKind::Transport,
                code::UNSUPPORTED_ROUTE,
            ),
            (
                "session not created",
                "",
                ErrorKind::App,
                code::SESSION_NOT_CREATED,
            ),
            (
                "invalid selector",
                "",
                ErrorKind::App,
                code::INVALID_ARGUMENT,
            ),
            (
                "unknown error",
                "Application com.x is not running",
                ErrorKind::App,
                code::APP_CRASHED,
            ),
            (
                "unknown error",
                "The app crashed",
                ErrorKind::App,
                code::APP_CRASHED,
            ),
            ("unknown error", "whatever", ErrorKind::App, code::APP_ERROR),
        ];
        for (err, msg, kind, c) in cases {
            let e = classify_w3c(err, msg);
            assert_eq!((e.kind, e.code), (kind, c), "{err}/{msg}");
        }
        assert!(classify_w3c("stale element reference", "").hint.is_some());
    }

    #[test]
    fn jsonwp_status_codes_are_classified() {
        assert_eq!(classify_jsonwp(7, "").code, code::NO_SUCH_ELEMENT);
        assert_eq!(classify_jsonwp(10, "").code, code::STALE_ELEMENT);
        assert!(classify_jsonwp(6, "").is_transport());
        assert_eq!(classify_jsonwp(13, "boom").kind, ErrorKind::App);
    }

    #[test]
    fn errors_serialize_with_kind_and_code() {
        let e = ToolError::transport(code::HELPER_UNREACHABLE, "down").with_hint("restart");
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v["kind"], "transport");
        assert_eq!(v["code"], "helper_unreachable");
        assert_eq!(v["hint"], "restart");
        let v = serde_json::to_value(ToolError::invalid("bad")).unwrap();
        assert_eq!(v["kind"], "app");
        assert!(v.get("hint").is_none());
    }

    #[test]
    fn redact_hides_secret() {
        assert_eq!(redact("typed 1234 ok", "1234"), "typed *** ok");
        assert_eq!(redact("abc", ""), "abc");
    }
}
