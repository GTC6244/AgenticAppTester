//! Configuration: a TOML file plus environment overrides.
//!
//! Lookup order for the file: `--config <path>`, `$AAT_CONFIG`, then
//! `$XDG_CONFIG_HOME/agentic-app-tester/config.toml` (or
//! `~/.config/agentic-app-tester/config.toml`). A missing default file is fine;
//! everything has defaults.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::Deserialize;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub android: AndroidConfig,
    pub ios: IosConfig,
    pub lease: LeaseConfig,
    pub flutter: FlutterConfig,
    /// Per-device settings keyed by adb serial or iOS UDID.
    pub devices: HashMap<String, DeviceConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AndroidConfig {
    pub adb: String,
    /// Port the UiA2 helper listens on, on the device.
    pub helper_device_port: u16,
    /// Inclusive host port range for forwards.
    pub port_range: [u16; 2],
    /// Offline mode: local UiA2 helper APKs (server and test). When both are
    /// set they are installed instead of downloading the pinned release.
    pub server_apk: Option<PathBuf>,
    pub test_apk: Option<PathBuf>,
    /// Install (and download) the UiA2 helper when it is missing or not the
    /// pinned version. `false`: never install; a missing helper is an error.
    pub helper_auto_install: bool,
    /// Overrides the pinned UiA2 helper version (e.g. `"10.6.6"`). Needs
    /// `helper_server_sha256` and `helper_test_sha256` for that release.
    pub helper_version: Option<String>,
    pub helper_server_sha256: Option<String>,
    pub helper_test_sha256: Option<String>,
    /// Download cache; files go to `<dir>/<version>/`. Default:
    /// `$XDG_CACHE_HOME/agentic-app-tester/uia2`, else
    /// `~/.cache/agentic-app-tester/uia2`.
    pub helper_cache_dir: Option<PathBuf>,
    /// Base URL of the UiA2 helper releases; assets are fetched from
    /// `<url>/v<version>/<asset>`. Point it at a mirror if GitHub is blocked.
    pub helper_release_url: String,
    pub startup_timeout_secs: u64,
    pub unlock_step_delay_ms: u64,
    /// While the UiA2 helper is being installed, tap the positive button of
    /// the OEM install confirmation dialog (MIUI/HyperOS, ColorOS, vivo,
    /// package installer), but only when the dialog names the helper package
    /// being installed. `false`: never touch the screen during installs.
    pub auto_accept_install_prompts: bool,
    /// Positive button texts to tap (case-insensitive; a countdown like
    /// `(5)` is ignored). Default: `install_prompt::DEFAULT_BUTTONS`.
    pub install_prompt_buttons: Option<Vec<String>>,
}

impl AndroidConfig {
    pub fn install_prompt_buttons(&self) -> Vec<String> {
        match &self.install_prompt_buttons {
            Some(b) => b.clone(),
            None => crate::transport::install_prompt::DEFAULT_BUTTONS
                .iter()
                .map(|s| s.to_string())
                .collect(),
        }
    }
}

impl Default for AndroidConfig {
    fn default() -> Self {
        Self {
            adb: "adb".into(),
            helper_device_port: 6790,
            port_range: [8200, 8299],
            server_apk: None,
            test_apk: None,
            helper_auto_install: true,
            helper_version: None,
            helper_server_sha256: None,
            helper_test_sha256: None,
            helper_cache_dir: None,
            helper_release_url: crate::transport::provision::DEFAULT_RELEASE_URL.into(),
            startup_timeout_secs: 30,
            unlock_step_delay_ms: 300,
            auto_accept_install_prompts: true,
            install_prompt_buttons: None,
        }
    }
}

/// Optional Flutter-aware backend over the Dart VM service (debug builds).
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FlutterConfig {
    /// Look for a Flutter VM service when a session starts / an app launches.
    pub enabled: bool,
    /// Inclusive host port range for VM service forwards (real devices).
    pub port_range: [u16; 2],
    /// How long to look for the VM service URI in the log after a launch.
    pub discovery_timeout_ms: u64,
    /// Timeout of a single VM service request (and of the connect).
    pub rpc_timeout_ms: u64,
    /// Run `wait_for_idle` before get_ui_tree / find_elements / get_element /
    /// screenshot when the VM service is connected.
    pub auto_wait_for_idle: bool,
    /// `wait_for_idle`: no `Flutter.Frame` event for this long means idle.
    pub idle_quiet_ms: u64,
    /// `wait_for_idle`: give up (idle=false) after this long.
    pub idle_timeout_ms: u64,
    /// Tier 2: use `ext.flutter.driver` when the app registers it (needs
    /// `enableFlutterDriverExtension()` in a test entry point). Off by default.
    pub driver_extension: bool,
    /// Widgets whose global rect is resolved per tree read (rects cost a few
    /// VM service calls each).
    pub max_rect_nodes: usize,
    /// iOS device syslog stream, read while the app launches. Placeholders:
    /// `{udid}`. Used when `ios.forward_command` is non-empty (a real device).
    pub ios_device_log_command: Vec<String>,
    /// iOS simulator log snapshot. Placeholders: `{udid}`. Used when
    /// `ios.forward_command` is empty (simulator: the VM service is already
    /// on the host's loopback).
    pub ios_simulator_log_command: Vec<String>,
}

impl Default for FlutterConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            port_range: [8300, 8399],
            discovery_timeout_ms: 4000,
            rpc_timeout_ms: 10_000,
            auto_wait_for_idle: false,
            idle_quiet_ms: 500,
            idle_timeout_ms: 10_000,
            driver_extension: false,
            max_rect_nodes: 300,
            ios_device_log_command: [
                "idevicesyslog",
                "-u",
                "{udid}",
                "-m",
                "Dart VM service is listening on",
            ]
            .map(String::from)
            .to_vec(),
            ios_simulator_log_command: [
                "xcrun",
                "simctl",
                "spawn",
                "{udid}",
                "log",
                "show",
                "--last",
                "15m",
                "--style",
                "compact",
                "--predicate",
                "eventMessage CONTAINS \"Dart VM service is listening on\"",
            ]
            .map(String::from)
            .to_vec(),
        }
    }
}

/// Cross-process device / port leases (see `crate::lease`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LeaseConfig {
    /// Directory holding the lease lock files. Every server process that
    /// should coordinate must use the same one. Default:
    /// `$XDG_STATE_HOME/agentic-app-tester`, else
    /// `~/Library/Application Support/agentic-app-tester` (macOS) or
    /// `~/.local/state/agentic-app-tester`. Env: `AAT_STATE_DIR`.
    pub state_dir: Option<PathBuf>,
    /// How long `start_session` waits for a device leased by another process
    /// before failing with `device_busy` (0 = fail fast).
    pub timeout_secs: u64,
}

impl LeaseConfig {
    pub fn dir(&self) -> PathBuf {
        self.state_dir
            .clone()
            .unwrap_or_else(crate::lease::default_state_dir)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum IosWake {
    /// `bt-kbd key space` (default).
    #[default]
    KeySpace,
    /// WebDriverAgent `POST /wda/unlock` (falls back to key space on error).
    WdaUnlock,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IosConfig {
    /// Port WebDriverAgent listens on, on the device.
    pub wda_device_port: u16,
    pub port_range: [u16; 2],
    /// Port-forward command template. Placeholders: `{udid}`, `{host_port}`,
    /// `{device_port}`. Empty = no forwarding (simulator / WDA already on host).
    pub forward_command: Vec<String>,
    /// Optional command that launches WDA when `/status` does not answer.
    /// Placeholders: `{udid}`, `{device_port}`.
    pub wda_launch_command: Vec<String>,
    /// Command listing connected UDIDs (one per line, or go-ios JSON).
    pub list_command: Vec<String>,
    pub startup_timeout_secs: u64,
    /// Path of the `bt-kbd` ESP32 keyboard driver.
    pub bt_kbd: String,
    /// Default serial port of the ESP32 (else bt-kbd uses $BT_KBD_PORT / autodetect).
    pub bt_kbd_port: Option<String>,
    /// `--timeout` passed to `bt-kbd type`.
    pub bt_kbd_timeout_secs: u64,
    pub unlock_step_delay_ms: u64,
    pub wake: IosWake,
}

impl Default for IosConfig {
    fn default() -> Self {
        Self {
            wda_device_port: 8100,
            port_range: [8100, 8199],
            forward_command: ["iproxy", "{host_port}:{device_port}", "-u", "{udid}"]
                .map(String::from)
                .to_vec(),
            wda_launch_command: Vec::new(),
            list_command: ["idevice_id", "-l"].map(String::from).to_vec(),
            startup_timeout_secs: 60,
            bt_kbd: "bt-kbd".into(),
            bt_kbd_port: None,
            bt_kbd_timeout_secs: 10,
            unlock_step_delay_ms: 500,
            wake: IosWake::KeySpace,
        }
    }
}

#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DeviceConfig {
    /// Lock-screen PIN/passcode. Never logged.
    pub pin: Option<String>,
    /// iOS: passcode is alphanumeric, so Enter is pressed after typing.
    pub alphanumeric: bool,
    /// iOS: serial port of the ESP32 paired with this phone.
    pub bt_kbd_port: Option<String>,
    /// Preferred host port for this device's forward.
    pub host_port: Option<u16>,
}

impl fmt::Debug for DeviceConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceConfig")
            .field("pin", &self.pin.as_ref().map(|_| "***"))
            .field("alphanumeric", &self.alphanumeric)
            .field("bt_kbd_port", &self.bt_kbd_port)
            .field("host_port", &self.host_port)
            .finish()
    }
}

impl Config {
    pub fn parse(text: &str) -> anyhow::Result<Self> {
        Ok(toml::from_str(text)?)
    }

    /// Loads the config file (if any) and applies environment overrides.
    pub fn load(explicit: Option<&Path>) -> anyhow::Result<Self> {
        let env_path = std::env::var_os("AAT_CONFIG").map(PathBuf::from);
        let mut cfg = match explicit.map(Path::to_path_buf).or(env_path) {
            Some(path) => {
                let text = std::fs::read_to_string(&path)
                    .map_err(|e| anyhow::anyhow!("reading {}: {e}", path.display()))?;
                Self::parse(&text)?
            }
            None => match default_path() {
                Some(p) if p.exists() => Self::parse(&std::fs::read_to_string(&p)?)?,
                _ => Self::default(),
            },
        };
        cfg.apply_env(|k| std::env::var(k).ok());
        Ok(cfg)
    }

    pub fn apply_env(&mut self, get: impl Fn(&str) -> Option<String>) {
        if let Some(v) = get("AAT_ADB") {
            self.android.adb = v;
        }
        if let Some(v) = get("AAT_BT_KBD") {
            self.ios.bt_kbd = v;
        }
        if let Some(v) = get("AAT_BT_KBD_PORT") {
            self.ios.bt_kbd_port = Some(v);
        }
        if let Some(v) = get("AAT_STATE_DIR").filter(|v| !v.is_empty()) {
            self.lease.state_dir = Some(v.into());
        }
    }

    pub fn device(&self, id: &str) -> DeviceConfig {
        self.devices.get(id).cloned().unwrap_or_default()
    }
}

fn default_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("agentic-app-tester").join("config.toml"))
}

/// Expands `{key}` placeholders in a command template.
pub fn expand(template: &[String], vars: &[(&str, &str)]) -> Vec<String> {
    template
        .iter()
        .map(|part| {
            vars.iter().fold(part.clone(), |acc, (k, v)| {
                acc.replace(&format!("{{{k}}}"), v)
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_full_config_and_hides_pin() {
        let cfg = Config::parse(
            r#"
            [android]
            adb = "/opt/adb"
            port_range = [9000, 9001]
            auto_accept_install_prompts = false
            install_prompt_buttons = ["Installer"]
            [ios]
            bt_kbd = "/usr/local/bin/bt-kbd"
            forward_command = []
            wake = "wda_unlock"
            [lease]
            state_dir = "/tmp/aat-state"
            timeout_secs = 5
            [flutter]
            auto_wait_for_idle = true
            driver_extension = true
            port_range = [9300, 9310]
            [devices."emulator-5554"]
            pin = "1234"
            [devices."0000-ABC"]
            pin = "abcd"
            alphanumeric = true
            bt_kbd_port = "/dev/cu.usbserial-1"
            "#,
        )
        .unwrap();
        assert_eq!(cfg.android.adb, "/opt/adb");
        assert_eq!(cfg.android.helper_device_port, 6790);
        assert_eq!(cfg.android.port_range, [9000, 9001]);
        assert!(!cfg.android.auto_accept_install_prompts);
        assert_eq!(cfg.android.install_prompt_buttons(), ["Installer"]);
        assert!(Config::default().android.auto_accept_install_prompts);
        assert!(
            Config::default()
                .android
                .install_prompt_buttons()
                .contains(&"Install".to_string())
        );
        assert!(cfg.ios.forward_command.is_empty());
        assert_eq!(cfg.ios.wake, IosWake::WdaUnlock);
        assert_eq!(cfg.lease.dir(), PathBuf::from("/tmp/aat-state"));
        assert_eq!(cfg.lease.timeout_secs, 5);
        assert!(
            cfg.flutter.enabled && cfg.flutter.auto_wait_for_idle && cfg.flutter.driver_extension
        );
        assert_eq!(cfg.flutter.port_range, [9300, 9310]);
        assert!(
            !Config::default().flutter.driver_extension,
            "Tier 2 is opt-in"
        );
        let d = cfg.device("0000-ABC");
        assert!(d.alphanumeric);
        assert!(!format!("{cfg:?}").contains("1234"));
        assert!(!format!("{cfg:?}").contains("abcd"));
        assert!(cfg.device("unknown").pin.is_none());
    }

    #[test]
    fn rejects_unknown_keys() {
        assert!(Config::parse("[android]\nadbb = \"x\"").is_err());
        assert!(Config::parse("[flutter]\ndriver = true").is_err());
    }

    #[test]
    fn env_overrides() {
        let mut cfg = Config::default();
        cfg.apply_env(|k| match k {
            "AAT_BT_KBD_PORT" => Some("/dev/x".into()),
            "AAT_ADB" => Some("/a/adb".into()),
            "AAT_STATE_DIR" => Some("/s".into()),
            _ => None,
        });
        assert_eq!(cfg.lease.dir(), PathBuf::from("/s"));
        assert_eq!(cfg.ios.bt_kbd_port.as_deref(), Some("/dev/x"));
        assert_eq!(cfg.android.adb, "/a/adb");
    }

    #[test]
    fn expands_templates() {
        let t = IosConfig::default().forward_command;
        assert_eq!(
            expand(
                &t,
                &[
                    ("udid", "U1"),
                    ("host_port", "8101"),
                    ("device_port", "8100")
                ]
            ),
            ["iproxy", "8101:8100", "-u", "U1"]
        );
    }
}
