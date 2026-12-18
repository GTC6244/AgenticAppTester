//! Session manager and tool logic, independent of the MCP wire layer.
//!
//! One session per device (adb serial / iOS UDID). Each session owns its host
//! port, helper client, driver and unlocker, so devices never share state.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use crate::config::Config;
use crate::driver::android::AndroidUiA2Driver;
use crate::driver::ios::IosWdaDriver;
use crate::driver::{DeviceDriver, Locator, Platform, Target};
use crate::error::{Result, ToolError, code};
use crate::runner::{Cmd, CommandRunner};
use crate::transport::adb::Adb;
use crate::transport::ports::{PortAllocator, PortProbe, os_probe};
use crate::transport::{AndroidTransport, HelperProcesses, IosTransport};
use crate::uitree;
use crate::unlock::adb::AdbPinUnlocker;
use crate::unlock::esp32::Esp32PinUnlocker;
use crate::unlock::{Pin, PinUnlocker};

pub struct Session {
    pub device: String,
    pub platform: Platform,
    pub host_port: u16,
    pub driver: Arc<dyn DeviceDriver>,
    pub unlocker: Arc<dyn PinUnlocker>,
}

pub struct Engine {
    cfg: Config,
    runner: Arc<dyn CommandRunner>,
    adb: Adb,
    android_ports: PortAllocator,
    ios_ports: PortAllocator,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    /// Helper processes per device; outlive sessions (helper lifecycle is
    /// separate from the AUT/session lifecycle).
    helpers: Mutex<HashMap<String, HelperProcesses>>,
    pub poll: Duration,
    pub forward_grace: Duration,
    /// Delay before re-fetching a near-empty UI tree (semantics bridge warm-up).
    pub tree_retry_delay: Duration,
    /// Overrides the unlock step delays (tests).
    pub unlock_delay_override: Option<Duration>,
}

impl Engine {
    pub fn new(cfg: Config, runner: Arc<dyn CommandRunner>) -> Self {
        Self::with_probe(cfg, runner, os_probe())
    }

    pub fn with_probe(cfg: Config, runner: Arc<dyn CommandRunner>, probe: PortProbe) -> Self {
        Self {
            adb: Adb::new(runner.clone(), cfg.android.adb.clone()),
            android_ports: PortAllocator::new(cfg.android.port_range, probe.clone()),
            ios_ports: PortAllocator::new(cfg.ios.port_range, probe),
            cfg,
            runner,
            sessions: Mutex::new(HashMap::new()),
            helpers: Mutex::new(HashMap::new()),
            poll: Duration::from_millis(500),
            forward_grace: Duration::from_secs(3),
            tree_retry_delay: Duration::from_millis(1500),
            unlock_delay_override: None,
        }
    }

    fn sessions(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<Session>>> {
        self.sessions.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn take_procs(&self, device: &str) -> HelperProcesses {
        self.helpers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(device)
            .unwrap_or_default()
    }

    fn put_procs(&self, device: &str, procs: HelperProcesses) {
        self.helpers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(device.to_string(), procs);
    }

    async fn ios_udids(&self) -> Result<Vec<String>> {
        let Some((program, args)) = self.cfg.ios.list_command.split_first() else {
            return Ok(Vec::new());
        };
        let out = crate::runner::run_ok(
            self.runner.as_ref(),
            &Cmd::new(program.clone(), args.to_vec()),
        )
        .await?;
        Ok(parse_udids(&out.stdout))
    }

    pub async fn list_devices(&self) -> Result<Value> {
        let android = match self.adb.devices().await {
            Ok(d) => json!(
                d.iter()
                    .map(|d| json!({"id": d.serial, "state": d.state, "model": d.model}))
                    .collect::<Vec<_>>()
            ),
            Err(e) => json!({"error": e}),
        };
        let ios = match self.ios_udids().await {
            Ok(u) => json!(u.iter().map(|id| json!({"id": id})).collect::<Vec<_>>()),
            Err(e) => json!({"error": e}),
        };
        let sessions: Vec<Value> = self
            .sessions()
            .values()
            .map(|s| json!({"device": s.device, "platform": s.platform, "host_port": s.host_port}))
            .collect();
        Ok(json!({"android": android, "ios": ios, "sessions": sessions}))
    }

    async fn android_serials(&self) -> Vec<String> {
        self.adb
            .devices()
            .await
            .map(|d| {
                d.into_iter()
                    .filter(|d| d.state == "device")
                    .map(|d| d.serial)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Resolves the target device and platform for a new session.
    async fn resolve_new(
        &self,
        device: Option<String>,
        platform: Option<Platform>,
    ) -> Result<(String, Platform)> {
        let android = self.android_serials().await;
        match (device, platform) {
            (Some(d), Some(p)) => Ok((d, p)),
            (Some(d), None) => {
                let p = if android.contains(&d) {
                    Platform::Android
                } else {
                    Platform::Ios
                };
                Ok((d, p))
            }
            (None, p) => {
                let ios = if p == Some(Platform::Android) {
                    Vec::new()
                } else {
                    self.ios_udids().await.unwrap_or_default()
                };
                let android = if p == Some(Platform::Ios) {
                    Vec::new()
                } else {
                    android
                };
                let mut all: Vec<(String, Platform)> = android
                    .into_iter()
                    .map(|d| (d, Platform::Android))
                    .chain(ios.into_iter().map(|d| (d, Platform::Ios)))
                    .collect();
                match all.len() {
                    1 => Ok(all.remove(0)),
                    0 => Err(ToolError::transport(
                        code::COMMAND_FAILED,
                        "no connected device found",
                    )
                    .with_hint(
                        "Check `adb devices` / `idevice_id -l`, or pass device explicitly.",
                    )),
                    _ => Err(ToolError::invalid(format!(
                        "several devices connected ({}); pass `device`",
                        all.iter()
                            .map(|(d, _)| d.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ))),
                }
            }
        }
    }

    /// The session for `device`, or the only session when `device` is None.
    pub fn session(&self, device: Option<&str>) -> Result<Arc<Session>> {
        let sessions = self.sessions();
        match device {
            Some(d) => sessions.get(d).cloned().ok_or_else(|| {
                ToolError::app(code::NO_SESSION, format!("no session for device {d}"))
                    .with_hint("Call start_session for this device first.")
            }),
            None => match sessions.len() {
                1 => Ok(sessions.values().next().cloned().expect("one session")),
                0 => Err(ToolError::app(code::NO_SESSION, "no active session")
                    .with_hint("Call start_session first.")),
                _ => Err(ToolError::invalid(
                    "several sessions are active; pass `device`",
                )),
            },
        }
    }

    fn unlock_delay(&self, ms: u64) -> Duration {
        self.unlock_delay_override
            .unwrap_or(Duration::from_millis(ms))
    }

    fn android_unlocker(&self, serial: &str) -> AdbPinUnlocker {
        AdbPinUnlocker {
            adb: self.adb.clone(),
            serial: serial.to_string(),
            step_delay: self.unlock_delay(self.cfg.android.unlock_step_delay_ms),
        }
    }

    fn ios_unlocker(
        &self,
        udid: &str,
        wda: Option<crate::helper::HelperClient>,
    ) -> Esp32PinUnlocker {
        let dev = self.cfg.device(udid);
        Esp32PinUnlocker {
            runner: self.runner.clone(),
            bt_kbd: self.cfg.ios.bt_kbd.clone(),
            serial_port: dev.bt_kbd_port.or_else(|| self.cfg.ios.bt_kbd_port.clone()),
            type_timeout_secs: self.cfg.ios.bt_kbd_timeout_secs,
            alphanumeric: dev.alphanumeric,
            step_delay: self.unlock_delay(self.cfg.ios.unlock_step_delay_ms),
            wake: self.cfg.ios.wake,
            wda,
        }
    }

    pub async fn start_session(
        &self,
        device: Option<String>,
        platform: Option<Platform>,
        app_id: Option<String>,
        port: Option<u16>,
        launch_helper: bool,
    ) -> Result<Value> {
        let (device, platform) = self.resolve_new(device, platform).await?;
        // Replace any existing session for this device: its helper session,
        // forward and port go (the helper process is kept).
        let old = self.sessions().remove(&device);
        if let Some(old) = old {
            let _ = self.close(&old, false).await;
        }
        let preferred = port.or(self.cfg.device(&device).host_port);
        let mut procs = self.take_procs(&device);
        let (host_port, driver, unlocker): (u16, Arc<dyn DeviceDriver>, Arc<dyn PinUnlocker>) =
            match platform {
                Platform::Android => {
                    let host_port = self.android_ports.allocate(&device, preferred)?;
                    let t = self.android_transport();
                    let client = match t.setup(&device, host_port, launch_helper, &mut procs).await
                    {
                        Ok(c) => c,
                        Err(e) => {
                            t.teardown(&device, host_port, false, &mut procs).await;
                            self.put_procs(&device, procs);
                            self.android_ports.release(&device);
                            return Err(e);
                        }
                    };
                    let driver = Arc::new(AndroidUiA2Driver::new(
                        client,
                        self.adb.clone(),
                        device.clone(),
                    ));
                    (host_port, driver, Arc::new(self.android_unlocker(&device)))
                }
                Platform::Ios => {
                    // No forwarder (simulator / WDA already on the host): WDA
                    // can only be reached on its own port, which is busy by
                    // definition, so don't let the allocator probe past it.
                    let preferred = preferred.or_else(|| {
                        self.cfg
                            .ios
                            .forward_command
                            .is_empty()
                            .then_some(self.cfg.ios.wda_device_port)
                    });
                    let host_port = self.ios_ports.allocate(&device, preferred)?;
                    let t = self.ios_transport();
                    let client = match t.setup(&device, host_port, launch_helper, &mut procs).await
                    {
                        Ok(c) => c,
                        Err(e) => {
                            self.put_procs(&device, procs);
                            self.ios_ports.release(&device);
                            return Err(e);
                        }
                    };
                    let unlocker = Arc::new(self.ios_unlocker(&device, Some(client.clone())));
                    (host_port, Arc::new(IosWdaDriver::new(client)), unlocker)
                }
            };
        self.put_procs(&device, procs);
        let session = Arc::new(Session {
            device: device.clone(),
            platform,
            host_port,
            driver,
            unlocker,
        });
        let session_id = match session.driver.start_session(app_id.as_deref()).await {
            Ok(id) => id,
            Err(e) => {
                // Undo the forward / port (and any helper session that was
                // created before e.g. the app launch failed).
                let _ = self.close(&session, false).await;
                return Err(e);
            }
        };
        self.sessions().insert(device.clone(), session);
        Ok(json!({
            "device": device,
            "platform": platform,
            "host_port": host_port,
            "session_id": session_id,
            "app_id": app_id,
        }))
    }

    fn android_transport(&self) -> AndroidTransport {
        AndroidTransport {
            adb: self.adb.clone(),
            cfg: self.cfg.android.clone(),
            poll: self.poll,
        }
    }

    fn ios_transport(&self) -> IosTransport {
        IosTransport {
            runner: self.runner.clone(),
            cfg: self.cfg.ios.clone(),
            poll: self.poll,
            forward_grace: self.forward_grace,
        }
    }

    pub async fn end_session(&self, device: Option<&str>, stop_helper: bool) -> Result<Value> {
        let s = self.session(device)?;
        self.sessions().remove(&s.device);
        let ended = self.close(&s, stop_helper).await;
        Ok(json!({
            "device": s.device,
            "helper_stopped": stop_helper,
            "session_delete": match ended { Ok(()) => json!("ok"), Err(e) => json!(e) },
        }))
    }

    /// Deletes the helper session, tears down the forward and releases the
    /// host port. Returns the result of the helper session delete.
    async fn close(&self, s: &Session, stop_helper: bool) -> Result<()> {
        let ended = s.driver.end_session().await;
        let mut procs = self.take_procs(&s.device);
        match s.platform {
            Platform::Android => {
                self.android_transport()
                    .teardown(&s.device, s.host_port, stop_helper, &mut procs)
                    .await;
                self.android_ports.release(&s.device);
            }
            Platform::Ios => {
                self.ios_transport().teardown(stop_helper, &mut procs);
                self.ios_ports.release(&s.device);
            }
        }
        if !stop_helper {
            self.put_procs(&s.device, procs);
        }
        ended
    }

    pub async fn get_ui_tree(
        &self,
        device: Option<&str>,
        raw: bool,
        filter: Option<(Locator, String)>,
    ) -> Result<Value> {
        let s = self.session(device)?;
        let mut xml = s.driver.source().await?;
        if raw {
            return Ok(Value::String(xml));
        }
        let mut nodes = uitree::parse(&xml)?;
        let mut retried = false;
        if uitree::looks_empty(&nodes) {
            // Flutter only builds its semantics tree once accessibility is on;
            // give the bridge a moment and try once more.
            tokio::time::sleep(self.tree_retry_delay).await;
            xml = s.driver.source().await?;
            nodes = uitree::parse(&xml)?;
            retried = true;
        }
        if let Some((by, value)) = filter {
            let hits = uitree::find(&nodes, by, &value);
            return Ok(json!({"matches": hits.len(), "nodes": hits}));
        }
        let mut out = uitree::render(&nodes);
        if uitree::looks_empty(&nodes) {
            out.push_str(
                "\n(note: the tree is (nearly) empty even after a retry. The screen may be blank/loading, or the app \
                 exposes no accessibility semantics (e.g. Flutter custom-painted widgets). Use screenshot as a fallback.)",
            );
        } else if retried {
            out.push_str("\n(note: the first read was empty; this is a re-fetch after the semantics bridge warmed up)");
        }
        Ok(Value::String(out))
    }

    pub async fn find_elements(
        &self,
        device: Option<&str>,
        by: Locator,
        value: &str,
        describe: bool,
        limit: usize,
    ) -> Result<Value> {
        let s = self.session(device)?;
        let ids = s.driver.find_elements(by, value).await?;
        let mut elements = Vec::new();
        for id in ids.iter().take(limit) {
            if describe {
                let text = s.driver.element_text(id).await.ok();
                let rect = s.driver.element_rect(id).await.ok();
                elements.push(json!({"id": id, "text": text, "rect": rect}));
            } else {
                elements.push(json!({"id": id}));
            }
        }
        Ok(json!({"count": ids.len(), "elements": elements}))
    }

    pub async fn get_element(
        &self,
        device: Option<&str>,
        id: &str,
        attributes: &[String],
    ) -> Result<Value> {
        let s = self.session(device)?;
        let text = s.driver.element_text(id).await?;
        let rect = s.driver.element_rect(id).await?;
        let mut attrs = serde_json::Map::new();
        for a in attributes {
            attrs.insert(a.clone(), s.driver.element_attribute(id, a).await?);
        }
        Ok(json!({"id": id, "text": text, "rect": rect, "attributes": attrs}))
    }

    pub async fn tap(&self, device: Option<&str>, target: Target) -> Result<Value> {
        let s = self.session(device)?;
        match target {
            Target::Element(id) => s.driver.click(&id).await?,
            Target::Point(x, y) => s.driver.tap(x, y).await?,
        }
        Ok(json!("ok"))
    }

    pub async fn type_text(
        &self,
        device: Option<&str>,
        id: Option<&str>,
        text: &str,
    ) -> Result<Value> {
        self.session(device)?.driver.type_text(id, text).await?;
        Ok(json!("ok"))
    }

    pub async fn clear(&self, device: Option<&str>, id: &str) -> Result<Value> {
        self.session(device)?.driver.clear(id).await?;
        Ok(json!("ok"))
    }

    pub async fn swipe(
        &self,
        device: Option<&str>,
        from: (f64, f64),
        to: (f64, f64),
        ms: u64,
    ) -> Result<Value> {
        self.session(device)?.driver.swipe(from, to, ms).await?;
        Ok(json!("ok"))
    }

    pub async fn long_press(&self, device: Option<&str>, target: Target, ms: u64) -> Result<Value> {
        self.session(device)?.driver.long_press(target, ms).await?;
        Ok(json!("ok"))
    }

    pub async fn press_key(&self, device: Option<&str>, key: &str) -> Result<Value> {
        self.session(device)?.driver.press_key(key).await?;
        Ok(json!("ok"))
    }

    pub async fn launch_app(&self, device: Option<&str>, app: &str) -> Result<Value> {
        self.session(device)?.driver.launch_app(app).await?;
        Ok(json!("ok"))
    }

    pub async fn terminate_app(&self, device: Option<&str>, app: &str) -> Result<Value> {
        self.session(device)?.driver.terminate_app(app).await?;
        Ok(json!("ok"))
    }

    pub async fn get_active_app(&self, device: Option<&str>) -> Result<Value> {
        self.session(device)?.driver.active_app().await
    }

    pub async fn screenshot(&self, device: Option<&str>) -> Result<String> {
        self.session(device)?.driver.screenshot().await
    }

    /// The unlocker for a device: its session's, or an ad-hoc one (Android via
    /// adb; iOS refuses to unlock without a WDA session, since it cannot check
    /// the lock state).
    async fn unlocker(&self, device: Option<&str>) -> Result<(String, Arc<dyn PinUnlocker>)> {
        if let Ok(s) = self.session(device) {
            return Ok((s.device.clone(), s.unlocker.clone()));
        }
        let (device, platform) = self.resolve_new(device.map(str::to_string), None).await?;
        let u: Arc<dyn PinUnlocker> = match platform {
            Platform::Android => Arc::new(self.android_unlocker(&device)),
            Platform::Ios => Arc::new(self.ios_unlocker(&device, None)),
        };
        Ok((device, u))
    }

    pub async fn is_locked(&self, device: Option<&str>) -> Result<Value> {
        let (device, u) = self.unlocker(device).await?;
        Ok(json!({"device": device, "locked": u.is_locked().await?}))
    }

    pub async fn lock_device(&self, device: Option<&str>) -> Result<Value> {
        let (device, u) = self.unlocker(device).await?;
        u.lock().await?;
        Ok(json!({"device": device, "locked": true}))
    }

    pub async fn unlock_device(&self, device: Option<&str>, pin: Option<String>) -> Result<Value> {
        let (device, u) = self.unlocker(device).await?;
        let pin = match pin.or_else(|| self.cfg.device(&device).pin) {
            Some(p) => Pin::new(p)?,
            None => {
                return Err(ToolError::invalid(format!(
                    "no PIN given and none configured for device {device}"
                ))
                .with_hint("Pass `pin`, or set [devices.\"<id>\"] pin in the config file."));
            }
        };
        let outcome = u.unlock(&pin).await?;
        Ok(json!({"device": device, "outcome": outcome}))
    }
}

/// Parses UDIDs from `idevice_id -l` (one per line) or go-ios `ios list` JSON.
pub fn parse_udids(out: &str) -> Vec<String> {
    if let Ok(v) = serde_json::from_str::<Value>(out.trim())
        && let Some(list) = v.get("deviceList").and_then(Value::as_array)
    {
        return list
            .iter()
            .filter_map(|d| d.as_str().map(str::to_string))
            .collect();
    }
    out.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::test_support::expect;
    use crate::runner::Output;
    use crate::runner::fake::FakeRunner;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn engine(runner: FakeRunner) -> Engine {
        let mut e = Engine::with_probe(Config::default(), Arc::new(runner), Arc::new(|_| true));
        e.poll = Duration::from_millis(5);
        e.forward_grace = Duration::from_millis(5);
        e.tree_retry_delay = Duration::ZERO;
        e.unlock_delay_override = Some(Duration::ZERO);
        e
    }

    fn android_runner() -> FakeRunner {
        FakeRunner::new(|c| {
            Ok(if c.args.first().map(String::as_str) == Some("devices") {
                Output::ok("List of devices attached\nemu-1\tdevice model:Pixel\n")
            } else if c.args.iter().any(|a| a == "dumpsys") {
                Output::ok("isKeyguardShowing=false")
            } else {
                Output::ok("")
            })
        })
    }

    async fn helper() -> MockServer {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/status"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"value": {"ready": true}})),
            )
            .mount(&s)
            .await;
        expect(&s, "POST", "/session", None, json!({"sessionId": "S"})).await;
        s
    }

    #[test]
    fn udid_parsing() {
        assert_eq!(
            parse_udids("00008030-001A\nabc123\n\n"),
            ["00008030-001A", "abc123"]
        );
        assert_eq!(parse_udids(r#"{"deviceList":["U1","U2"]}"#), ["U1", "U2"]);
        assert!(parse_udids("ERROR: no device\n").is_empty());
    }

    #[tokio::test]
    async fn android_session_lifecycle_and_flutter_tree_retry() {
        let server = helper().await;
        let port = server.address().port();
        let runner = android_runner();
        let e = engine(runner.clone());

        let v = e
            .start_session(None, None, None, Some(port), true)
            .await
            .unwrap();
        assert_eq!(v["device"], "emu-1");
        assert_eq!(v["platform"], "android");
        assert_eq!(v["host_port"], port);
        assert!(
            runner
                .lines()
                .contains(&format!("adb -s emu-1 forward tcp:{port} tcp:6790"))
        );

        // First source is empty (semantics not on yet), second has nodes.
        Mock::given(method("GET"))
            .and(path("/session/S/source"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"value": "<hierarchy/>"})),
            )
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/session/S/source"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"value":
                r#"<hierarchy><android.view.View class="android.view.View" resource-id="title" content-desc="Hello" text="" bounds="[0,0][10,10]"/><android.view.View class="android.view.View" resource-id="" content-desc="World" text="" bounds="[0,10][10,20]"/></hierarchy>"#})))
            .with_priority(2)
            .mount(&server)
            .await;
        let tree = e.get_ui_tree(None, false, None).await.unwrap();
        let tree = tree.as_str().unwrap();
        assert!(tree.contains("View label=\"Hello\" id=title"), "{tree}");
        assert!(tree.contains("re-fetch"), "{tree}");

        let filtered = e
            .get_ui_tree(Some("emu-1"), false, Some((Locator::Id, "title".into())))
            .await
            .unwrap();
        assert_eq!(filtered["matches"], 1);

        expect(&server, "DELETE", "/session/S", None, json!(null)).await;
        e.end_session(None, false).await.unwrap();
        assert!(
            runner
                .lines()
                .contains(&format!("adb -s emu-1 forward --remove tcp:{port}"))
        );
        let err = e.get_ui_tree(None, false, None).await.unwrap_err();
        assert_eq!(err.code, code::NO_SESSION);
    }

    #[tokio::test]
    async fn unlock_without_session_uses_adb_and_config_pin() {
        let runner = android_runner();
        let mut cfg = Config::default();
        cfg.devices.insert(
            "emu-1".into(),
            crate::config::DeviceConfig {
                pin: Some("2580".into()),
                ..Default::default()
            },
        );
        let mut e = Engine::with_probe(cfg, Arc::new(runner.clone()), Arc::new(|_| true));
        e.unlock_delay_override = Some(Duration::ZERO);
        let v = e.unlock_device(Some("emu-1"), None).await.unwrap();
        assert_eq!(v["outcome"]["mechanism"], "adb");
        assert_eq!(v["outcome"]["was_locked"], false);
        assert_eq!(e.is_locked(Some("emu-1")).await.unwrap()["locked"], false);
    }

    #[tokio::test]
    async fn unlock_without_pin_is_invalid_argument() {
        let e = engine(android_runner());
        let err = e.unlock_device(Some("emu-1"), None).await.unwrap_err();
        assert_eq!(err.code, code::INVALID_ARGUMENT);
    }

    #[tokio::test]
    async fn failed_session_create_tears_down_forward_and_port() {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/status"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"value": {}})))
            .mount(&s)
            .await;
        Mock::given(method("POST"))
            .and(path("/session"))
            .respond_with(ResponseTemplate::new(500).set_body_json(
                json!({"value": {"error": "session not created", "message": "nope"}}),
            ))
            .mount(&s)
            .await;
        let port = s.address().port();
        let runner = android_runner();
        let e = engine(runner.clone());
        let err = e
            .start_session(Some("emu-1".into()), None, None, Some(port), true)
            .await
            .unwrap_err();
        assert_eq!(err.code, code::SESSION_NOT_CREATED);
        assert!(
            runner
                .lines()
                .contains(&format!("adb -s emu-1 forward --remove tcp:{port}"))
        );
        assert_eq!(e.android_ports.get("emu-1"), None);
        assert!(e.session(Some("emu-1")).is_err());
    }

    #[tokio::test]
    async fn failed_app_launch_deletes_the_helper_session() {
        let server = helper().await;
        expect(&server, "DELETE", "/session/S", None, json!(null)).await;
        let port = server.address().port();
        let runner = FakeRunner::new(|c| {
            Ok(if c.args.first().map(String::as_str) == Some("devices") {
                Output::ok("List of devices attached\nemu-1\tdevice\n")
            } else if c.args.iter().any(|a| a == "monkey") {
                Output::ok("** No activities found to run, monkey aborted.")
            } else {
                Output::ok("")
            })
        });
        let e = engine(runner.clone());
        let err = e
            .start_session(None, None, Some("com.missing".into()), Some(port), true)
            .await
            .unwrap_err();
        assert_eq!(err.code, code::APP_ERROR);
        assert_eq!(e.android_ports.get("emu-1"), None);
        assert!(
            runner
                .lines()
                .contains(&format!("adb -s emu-1 forward --remove tcp:{port}"))
        );
    }

    #[tokio::test]
    async fn replacing_a_session_removes_the_old_forward() {
        let a = helper().await;
        expect(&a, "DELETE", "/session/S", None, json!(null)).await;
        let b = helper().await;
        let (pa, pb) = (a.address().port(), b.address().port());
        let runner = android_runner();
        let e = engine(runner.clone());
        e.start_session(None, None, None, Some(pa), true)
            .await
            .unwrap();
        e.start_session(None, None, None, Some(pb), true)
            .await
            .unwrap();
        assert!(
            runner
                .lines()
                .contains(&format!("adb -s emu-1 forward --remove tcp:{pa}"))
        );
        assert_eq!(e.android_ports.get("emu-1"), Some(pb));
        assert_eq!(e.session(None).unwrap().host_port, pb);
    }

    #[tokio::test]
    async fn ios_simulator_without_forwarder_uses_the_wda_port() {
        let server = helper().await;
        expect(&server, "DELETE", "/session/S", None, json!(null)).await;
        let mut cfg = Config::default();
        cfg.ios.forward_command = Vec::new();
        cfg.ios.wda_device_port = server.address().port();
        let runner = FakeRunner::default();
        // The probe reports every port busy, as WDA's own port is.
        let mut e = Engine::with_probe(cfg, Arc::new(runner.clone()), Arc::new(|_| false));
        e.poll = Duration::from_millis(5);
        e.forward_grace = Duration::from_millis(50);
        let v = e
            .start_session(Some("SIM-1".into()), Some(Platform::Ios), None, None, true)
            .await
            .unwrap();
        assert_eq!(v["host_port"], server.address().port());
        assert!(runner.spawn_lines().is_empty(), "no forwarder");
        e.end_session(None, false).await.unwrap();
    }

    #[tokio::test]
    async fn ios_session_lifecycle_forwarder_and_unlock() {
        let server = helper().await;
        expect(&server, "DELETE", "/session/S", None, json!(null)).await;
        Mock::given(method("GET"))
            .and(path("/wda/locked"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"value": false})))
            .mount(&server)
            .await;
        let port = server.address().port();
        let runner = FakeRunner::default();
        let mut e = engine(runner.clone());
        e.forward_grace = Duration::from_millis(50);
        let v = e
            .start_session(Some("UDID-1".into()), None, None, Some(port), true)
            .await
            .unwrap();
        assert_eq!(v["platform"], "ios");
        assert_eq!(
            runner.spawn_lines(),
            [format!("iproxy {port}:8100 -u UDID-1")]
        );

        // The session's unlocker checks the lock state through WDA and,
        // since the phone is unlocked, never touches the keyboard.
        let u = e.unlock_device(None, Some("1234".into())).await.unwrap();
        assert_eq!(u["outcome"]["mechanism"], "esp32-bt-keyboard");
        assert_eq!(u["outcome"]["was_locked"], false);
        assert_eq!(e.is_locked(None).await.unwrap()["locked"], false);
        assert!(runner.lines().iter().all(|l| !l.contains("bt-kbd")));

        e.end_session(None, false).await.unwrap();
        assert_eq!(runner.killed.lock().unwrap().len(), 1, "forwarder killed");
        assert_eq!(e.ios_ports.get("UDID-1"), None);

        // Without a session, iOS unlock refuses rather than typing blind.
        let err = e
            .unlock_device(Some("UDID-1"), Some("1234".into()))
            .await
            .unwrap_err();
        assert_eq!(err.code, code::NO_SESSION);
        assert!(runner.lines().iter().all(|l| !l.contains("bt-kbd")));
    }

    #[tokio::test]
    async fn helper_down_is_transport_error_and_releases_port() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let e = engine(android_runner());
        let err = e
            .start_session(Some("emu-1".into()), None, None, Some(port), false)
            .await
            .unwrap_err();
        assert!(err.is_transport());
        assert_eq!(e.android_ports.get("emu-1"), None);
    }
}
