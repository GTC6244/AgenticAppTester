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
    /// After the PIN and ENTER, how long the lock state is re-read (nothing
    /// more is typed) before the unlock counts as failed: the keyguard keeps
    /// reporting "showing" while its dismiss animation runs.
    pub unlock_verify_timeout_ms: u64,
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
            unlock_verify_timeout_ms: 3000,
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
    /// `wait_for_idle` without a VM service (native page sources): the tree
    /// must be identical in this many consecutive samples (at least 2)...
    pub native_idle_samples: u32,
    /// ...spanning at least this long (or `quiet_ms`, if longer). A (nearly)
    /// empty tree, as on a splash / launch screen, must stay unchanged three
    /// times as long before it counts as idle.
    pub native_idle_min_quiet_ms: u64,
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
            native_idle_samples: 3,
            native_idle_min_quiet_ms: 1000,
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
    /// The ESP32 keyboard: `ios.unlock_wake_key` then `ios.unlock_prompt_key`
    /// (default). The name is kept for existing configs.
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
    /// Pause after typing the passcode, before the lock state is checked.
    pub unlock_step_delay_ms: u64,
    /// Pause after waking the screen and after bringing up the passcode
    /// entry, so the first digit is not lost to the animation.
    pub unlock_settle_ms: u64,
    /// Pause between passcode keystrokes.
    pub unlock_key_delay_ms: u64,
    /// How long to keep checking for the phone to report unlocked.
    pub unlock_verify_timeout_secs: u64,
    /// After a failed passcode entry (automatic or `unlock_device`), how long
    /// no server process types the passcode on that device again (unless the
    /// phone is seen unlocked first). 0 = until then. After
    /// `crate::unlock::guard::MAX_TOTAL_FAILURES` failures without an unlock
    /// the cooldown no longer applies. Kept in `<lease.state_dir>/unlock/`.
    pub unlock_failure_cooldown_mins: u64,
    /// `bt-kbd key` that wakes the screen: "esc" (default) or a lowercase
    /// letter. Space, arrows, Tab, Return and backspace are refused (they can
    /// open lock-screen apps such as Camera), and so are digits (one would
    /// become part of the passcode if the entry were already up).
    pub unlock_wake_key: String,
    /// `bt-kbd key` that brings up the passcode entry after waking (same
    /// rules; default "a", which a numeric passcode field ignores). "" = none.
    pub unlock_prompt_key: String,
    pub wake: IosWake,
    /// Automatic WebDriverAgent build / signing / launch (`[ios.wda]`).
    pub wda: WdaConfig,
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
            unlock_settle_ms: 1500,
            unlock_key_delay_ms: 200,
            unlock_verify_timeout_secs: 5,
            unlock_failure_cooldown_mins: 60,
            unlock_wake_key: crate::unlock::esp32::DEFAULT_WAKE_KEY.into(),
            unlock_prompt_key: crate::unlock::esp32::DEFAULT_PROMPT_KEY.into(),
            wake: IosWake::KeySpace,
            wda: WdaConfig::default(),
        }
    }
}

/// Which backend provisions WebDriverAgent (see `crate::wda`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum WdaBackend {
    /// `xcodebuild` on macOS unless `ios.wda_launch_command` is set; else `none`.
    #[default]
    Auto,
    /// No provisioning: WDA is started by hand or by `ios.wda_launch_command`.
    None,
    /// `xcodebuild build-for-testing` once, then `test-without-building` (macOS).
    Xcodebuild,
    /// go-ios: `ios ui install` (P12 + .mobileprovision), then `ios runwda`.
    GoIos,
}

/// WebDriverAgent version this release is tested with.
pub const WDA_VERSION: &str = "v16.15.3";
/// SHA-256 of GitHub's source tarball for [`WDA_VERSION`].
pub const WDA_SOURCE_SHA256: &str =
    "a232b9faaa47e33d5348dea362910a772ebf6f3b405d2a680ba9d488e30266e5";

/// `[ios.wda]`: WebDriverAgent provisioning. Secrets are never stored here,
/// only the names of the environment variables that hold them.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WdaConfig {
    pub provisioner: WdaBackend,
    /// WebDriverAgent release tag, used to download the source and as part
    /// of the build cache key.
    pub version: String,
    /// SHA-256 of the downloaded source tarball. Default: the pinned hash
    /// when `version` is the pinned one, else unchecked. `""` disables.
    pub source_sha256: Option<String>,
    /// Existing WebDriverAgent checkout (else the source is downloaded).
    pub project_dir: Option<PathBuf>,
    /// Build cache. Default: `$XDG_CACHE_HOME/agentic-app-tester/wda`, else
    /// `~/Library/Caches/agentic-app-tester/wda` (macOS) or
    /// `~/.cache/agentic-app-tester/wda`.
    pub cache_dir: Option<PathBuf>,
    /// Apple team ID, e.g. "A1B2C3D4E5": the `OU` of the Apple Development
    /// certificate (also in Xcode > Settings > Accounts). Not the ID in
    /// parentheses in the certificate's name ("Apple Development: Jane Doe
    /// (YP466PFWAG)"), which is a personal ID.
    pub team_id: Option<String>,
    /// Unique `PRODUCT_BUNDLE_IDENTIFIER`; the runner app is `<id>.xctrunner`.
    pub bundle_id: Option<String>,
    pub code_sign_identity: String,
    /// Pass `-allowProvisioningUpdates -allowProvisioningDeviceRegistration`
    /// so Xcode may create profiles and register the device.
    pub allow_provisioning_updates: bool,
    pub build_timeout_secs: u64,
    /// Rebuild (re-sign) a cached build whose provisioning profile expires
    /// within this many days. Free accounts' profiles last 7 days.
    pub renew_profile_days: u64,
    /// How long to wait for a freshly launched WDA to answer `/status`
    /// (includes installing it on the device).
    pub launch_timeout_secs: u64,
    pub xcodebuild: String,
    /// Keychain to unlock before each build (CI).
    pub keychain_path: Option<PathBuf>,
    /// Env var holding the keychain password.
    pub keychain_password_env: String,
    /// go-ios binary.
    pub go_ios: String,
    pub p12_path: Option<PathBuf>,
    /// Env var holding the P12 password.
    pub p12_password_env: String,
    pub mobileprovision_path: Option<PathBuf>,
    /// go-ios: WDA `.ipa`/`.zip`/`.app` to sign (else go-ios downloads one).
    pub wda_path: Option<PathBuf>,
    /// Simulators: prebuilt `WebDriverAgentRunner-Build-Sim-<arch>.zip`
    /// (else WDA is built with `CODE_SIGNING_ALLOWED=NO`).
    pub sim_prebuilt_zip: Option<PathBuf>,
}

impl Default for WdaConfig {
    fn default() -> Self {
        Self {
            provisioner: WdaBackend::Auto,
            version: WDA_VERSION.into(),
            source_sha256: None,
            project_dir: None,
            cache_dir: None,
            team_id: None,
            bundle_id: None,
            code_sign_identity: "Apple Development".into(),
            allow_provisioning_updates: false,
            build_timeout_secs: 1800,
            renew_profile_days: 2,
            launch_timeout_secs: 180,
            xcodebuild: "xcodebuild".into(),
            keychain_path: None,
            keychain_password_env: "AAT_KEYCHAIN_PASSWORD".into(),
            go_ios: "ios".into(),
            p12_path: None,
            p12_password_env: "AAT_WDA_P12_PASSWORD".into(),
            mobileprovision_path: None,
            wda_path: None,
            sim_prebuilt_zip: None,
        }
    }
}

impl WdaConfig {
    /// The backend in effect: `auto` is `xcodebuild` on macOS (Xcode reaches
    /// iOS 17+ devices through CoreDevice, no tunnel daemon needed), unless a
    /// `wda_launch_command` is configured.
    pub fn backend(&self, wda_launch_command: &[String]) -> WdaBackend {
        match self.provisioner {
            WdaBackend::Auto if cfg!(target_os = "macos") && wda_launch_command.is_empty() => {
                WdaBackend::Xcodebuild
            }
            WdaBackend::Auto => WdaBackend::None,
            b => b,
        }
    }

    pub fn cache(&self) -> PathBuf {
        self.cache_dir.clone().unwrap_or_else(default_cache_dir)
    }

    /// The expected source hash ("" = don't check).
    pub fn source_hash(&self) -> String {
        match &self.source_sha256 {
            Some(h) => h.clone(),
            None if self.version == WDA_VERSION => WDA_SOURCE_SHA256.into(),
            None => String::new(),
        }
    }
}

fn default_cache_dir() -> PathBuf {
    let app = PathBuf::from("agentic-app-tester").join("wda");
    if let Some(x) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(x).join(app);
    }
    match std::env::var_os("HOME") {
        Some(h) if cfg!(target_os = "macos") => {
            PathBuf::from(h).join("Library").join("Caches").join(app)
        }
        Some(h) => PathBuf::from(h).join(".cache").join(app),
        None => std::env::temp_dir().join(app),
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
    /// Opt-in: when `start_session` / `launch_app` find the device locked,
    /// unlock it with `pin` instead of only reporting `locked: true`.
    pub auto_unlock_on_start: bool,
}

impl fmt::Debug for DeviceConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceConfig")
            .field("pin", &self.pin.as_ref().map(|_| "***"))
            .field("alphanumeric", &self.alphanumeric)
            .field("bt_kbd_port", &self.bt_kbd_port)
            .field("host_port", &self.host_port)
            .field("auto_unlock_on_start", &self.auto_unlock_on_start)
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
            native_idle_samples = 4
            native_idle_min_quiet_ms = 1500
            [devices."emulator-5554"]
            pin = "1234"
            auto_unlock_on_start = true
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
        assert_eq!(
            (
                cfg.flutter.native_idle_samples,
                cfg.flutter.native_idle_min_quiet_ms
            ),
            (4, 1500)
        );
        assert!(cfg.device("emulator-5554").auto_unlock_on_start);
        assert!(!cfg.device("0000-ABC").auto_unlock_on_start, "opt-in");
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
        assert!(Config::parse("[ios.wda]\nteam = \"x\"").is_err());
        assert!(Config::parse("[flutter]\ndriver = true").is_err());
        assert!(Config::parse("[devices.\"x\"]\nauto_unlock = true").is_err());
    }

    #[test]
    fn parses_wda_provisioning() {
        let cfg = Config::default();
        assert_eq!(cfg.ios.wda.provisioner, WdaBackend::Auto);
        let want = if cfg!(target_os = "macos") {
            WdaBackend::Xcodebuild
        } else {
            WdaBackend::None
        };
        assert_eq!(cfg.ios.wda.backend(&[]), want);
        assert_eq!(cfg.ios.wda.backend(&["ios".into()]), WdaBackend::None);
        assert_eq!(cfg.ios.wda.source_hash(), WDA_SOURCE_SHA256);
        let cfg = Config::parse(
            r#"
            [ios.wda]
            provisioner = "go_ios"
            version = "v99.0.0"
            team_id = "TEAM123456"
            bundle_id = "com.example.WebDriverAgentRunner"
            allow_provisioning_updates = true
            cache_dir = "/tmp/wda-cache"
            "#,
        )
        .unwrap();
        let w = &cfg.ios.wda;
        assert_eq!(w.provisioner, WdaBackend::GoIos);
        assert!(w.allow_provisioning_updates);
        assert_eq!(w.cache(), PathBuf::from("/tmp/wda-cache"));
        assert_eq!(w.source_hash(), "");
        assert_eq!(w.p12_password_env, "AAT_WDA_P12_PASSWORD");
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
