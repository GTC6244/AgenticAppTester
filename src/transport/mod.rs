//! Transport layer: port forwards and on-device helper lifecycle.
//!
//! ```text
//! host MCP server ──HTTP──▶ 127.0.0.1:<host_port> ──forward──▶ device:<helper_port>
//!                                                          (UiA2 6790 / WDA 8100)
//! ```

pub mod adb;
pub mod install_prompt;
pub mod ports;
pub mod provision;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::config::{AndroidConfig, IosConfig, expand};
use crate::error::{Result, ToolError, code};
use crate::helper::HelperClient;
use crate::runner::{Background, Cmd, CommandRunner};
use crate::unlock::Pin;
use crate::unlock::esp32::Esp32PinUnlocker;
use crate::wda::{Target, WdaProvisioner};

use adb::{Adb, UIA2_SERVER_PKG};

/// Background processes owned on behalf of one device's helper.
#[derive(Default)]
pub struct HelperProcesses {
    /// Port forwarder (iOS); killed when the session ends.
    pub forwarder: Option<Box<dyn Background>>,
    /// Helper launcher (UiA2 instrumentation / WDA xcodebuild). Survives
    /// `end_session` unless `stop_helper` is requested.
    pub helper: Option<Box<dyn Background>>,
    /// Host port a provisioned simulator WDA listens on (reused by the next
    /// session, since that WDA keeps running).
    pub wda_port: Option<u16>,
    /// Stops a provisioned WDA that outlives its launcher (simulators).
    pub helper_stop: Option<Cmd>,
}

impl HelperProcesses {
    pub fn kill_forwarder(&mut self) {
        if let Some(mut p) = self.forwarder.take() {
            p.kill();
        }
    }
    pub fn kill_helper(&mut self) {
        if let Some(mut p) = self.helper.take() {
            p.kill();
        }
        self.wda_port = None;
        self.helper_stop = None;
    }
    pub fn forwarder_pid(&self) -> Option<u32> {
        self.forwarder.as_ref().and_then(|p| p.pid())
    }
    pub fn helper_pid(&self) -> Option<u32> {
        self.helper.as_ref().and_then(|p| p.pid())
    }
}

/// Polls `GET /status` until it answers or `timeout` passes.
pub async fn wait_ready(client: &HelperClient, timeout: Duration, poll: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if client.is_ready().await {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(poll).await;
    }
}

pub struct AndroidTransport {
    pub adb: Adb,
    pub cfg: AndroidConfig,
    pub poll: Duration,
    /// Lock-screen PINs by serial (`[devices.<serial>] pin`), used to unlock
    /// a device before installing the UiA2 helper.
    pub pins: HashMap<String, String>,
    pub unlock_step_delay: Duration,
}

impl AndroidTransport {
    /// Forwards `host_port` to the UiA2 helper port and makes sure the helper
    /// answers `/status`, installing (the pinned version) and launching it if
    /// needed.
    pub async fn setup(
        &self,
        serial: &str,
        host_port: u16,
        launch_helper: bool,
        procs: &mut HelperProcesses,
    ) -> Result<HelperClient> {
        self.adb
            .forward(serial, host_port, self.cfg.helper_device_port)
            .await?;
        let client = HelperClient::for_port(host_port);
        // Provision first: a helper of another version that is already
        // running (an earlier session, another tool) would otherwise answer
        // /status and bypass the pin. Reinstalling stops it.
        if launch_helper {
            self.ensure_installed(serial).await?;
        }
        if client.is_ready().await {
            return Ok(client);
        }
        if !launch_helper {
            return Err(ToolError::transport(
                code::HELPER_UNREACHABLE,
                format!("UiA2 helper not answering on host port {host_port}"),
            )
            .with_hint("Start it, or call start_session with launch_helper=true."));
        }
        procs.kill_helper();
        procs.helper = Some(self.adb.start_uia2_instrumentation(serial).await?);
        let timeout = Duration::from_secs(self.cfg.startup_timeout_secs);
        if wait_ready(&client, timeout, self.poll).await {
            Ok(client)
        } else {
            procs.kill_helper();
            Err(ToolError::transport(
                code::HELPER_START_FAILED,
                format!("UiA2 helper did not answer /status within {timeout:?}"),
            )
            .with_hint(
                "Check `adb logcat | grep -i uiautomator`; another UiAutomation client (e.g. another test framework's server) can block it.",
            ))
        }
    }

    async fn ensure_installed(&self, serial: &str) -> Result<()> {
        // An unusable PIN must not fail sessions that need no install: it is
        // then treated as absent (and never logged).
        let pin = self
            .pins
            .get(serial)
            .and_then(|p| match Pin::new(p.clone()) {
                Ok(p) => Some(p),
                Err(e) => {
                    tracing::warn!(serial, error = %e.message, "ignoring the configured PIN for helper installs");
                    None
                }
            });
        let o = provision::Provisioner {
            pin,
            unlock_step_delay: self.unlock_step_delay,
            ..provision::Provisioner::new(&self.adb, &self.cfg)
        }
        .ensure(serial)
        .await?;
        if o.installed {
            tracing::info!(serial, version = ?o.version, "installed the UiA2 helper");
        }
        Ok(())
    }

    pub async fn teardown(
        &self,
        serial: &str,
        host_port: u16,
        stop_helper: bool,
        procs: &mut HelperProcesses,
    ) {
        if let Err(e) = self.adb.remove_forward(serial, host_port).await {
            tracing::warn!(error = %e, "removing forward failed");
        }
        if stop_helper {
            procs.kill_helper();
            let _ = self
                .adb
                .shell(serial, ["am", "force-stop", UIA2_SERVER_PKG])
                .await;
        }
    }
}

pub struct IosTransport {
    pub runner: Arc<dyn CommandRunner>,
    pub cfg: IosConfig,
    pub poll: Duration,
    /// How long to wait for an already-running WDA after starting the forwarder.
    pub forward_grace: Duration,
    /// Builds / installs / launches WDA when `/status` fails (`[ios.wda]`).
    /// `None` keeps the `wda_launch_command` behaviour.
    pub provisioner: Option<Arc<dyn WdaProvisioner>>,
    /// Unlocks the phone when XCTest reports it locked (configured PIN).
    pub locked_unlock: Option<LaunchUnlock>,
}

/// Automatic unlock while launching WDA: the ESP32 keyboard (with the
/// device's persisted failed-attempt guard, `crate::unlock::guard`; iOS
/// disables the phone after a handful of wrong passcodes) and the configured
/// PIN. A successful launch, or a check that finds the phone unlocked,
/// resets the guard.
pub struct LaunchUnlock {
    pub unlocker: Arc<Esp32PinUnlocker>,
    pub pin: Pin,
}

impl IosTransport {
    fn template(&self, template: &[String], udid: &str, host_port: u16) -> Option<Cmd> {
        let expanded = expand(
            template,
            &[
                ("udid", udid),
                ("host_port", &host_port.to_string()),
                ("device_port", &self.cfg.wda_device_port.to_string()),
            ],
        );
        let (program, args) = expanded.split_first()?;
        Some(Cmd::new(program.clone(), args.to_vec()))
    }

    pub async fn setup(
        &self,
        udid: &str,
        host_port: u16,
        launch_helper: bool,
        procs: &mut HelperProcesses,
    ) -> Result<HelperClient> {
        let client = HelperClient::for_port(host_port);
        let simulator = match &self.provisioner {
            Some(_) => crate::wda::is_simulator(self.runner.as_ref(), udid).await,
            None => false,
        };
        // A provisioned simulator's WDA listens on the host port itself.
        if !simulator && let Some(cmd) = self.template(&self.cfg.forward_command, udid, host_port) {
            procs.kill_forwarder();
            procs.forwarder = Some(self.runner.spawn(&cmd).await?);
        }
        if wait_ready(&client, self.forward_grace, self.poll).await {
            return Ok(client);
        }
        if let Some(p) = self.provisioner.as_ref().filter(|_| launch_helper) {
            procs.kill_helper();
            let target = Target {
                udid: udid.to_string(),
                simulator,
                port: if simulator {
                    host_port
                } else {
                    self.cfg.wda_device_port
                },
            };
            let timeout = Duration::from_secs(self.cfg.wda.launch_timeout_secs);
            let mut launched = p.ensure_running(&target, &client, timeout, self.poll).await;
            if let (Err(e), Some(u)) = (&launched, &self.locked_unlock)
                && e.code == code::DEVICE_LOCKED
            {
                launched = match self.unlock_for_launch(p.as_ref(), &target, u).await {
                    Ok(()) => p.ensure_running(&target, &client, timeout, self.poll).await,
                    Err(why) => {
                        let mut e = e.clone();
                        e.message = format!("{}\n(not unlocked automatically: {why})", e.message);
                        Err(e)
                    }
                };
            }
            return match launched {
                Ok(child) => {
                    // WDA runs, so the phone is unlocked now.
                    if let Some(u) = &self.locked_unlock {
                        u.unlocker.guard.reset();
                    }
                    procs.helper = Some(child);
                    procs.wda_port = simulator.then_some(host_port);
                    procs.helper_stop = p.stop_command(&target);
                    Ok(client)
                }
                Err(e) => {
                    procs.kill_forwarder();
                    Err(e)
                }
            };
        }
        let launch = self.template(&self.cfg.wda_launch_command, udid, host_port);
        match launch {
            Some(cmd) if launch_helper => {
                procs.kill_helper();
                procs.helper = Some(self.runner.spawn(&cmd).await?);
                let timeout = Duration::from_secs(self.cfg.startup_timeout_secs);
                if wait_ready(&client, timeout, self.poll).await {
                    Ok(client)
                } else {
                    procs.kill_helper();
                    procs.kill_forwarder();
                    Err(ToolError::transport(
                        code::HELPER_START_FAILED,
                        format!("WebDriverAgent did not answer /status within {timeout:?}"),
                    )
                    .with_hint(
                        "Check that WDA is built and signed for this device, the device trusts the developer certificate, and the forwarder works.",
                    ))
                }
            }
            _ => {
                procs.kill_forwarder();
                Err(ToolError::transport(
                    code::HELPER_UNREACHABLE,
                    format!("WebDriverAgent not reachable on host port {host_port}"),
                )
                .with_hint(
                    "Launch a signed WebDriverAgentRunner on the device (xcodebuild test-without-building, `ios runwda` or pymobiledevice3), or set ios.wda_launch_command.",
                ))
            }
        }
    }

    /// Types the configured passcode for a WDA launch that XCTest reported
    /// as blocked by the lock screen. Only when devicectl positively reports
    /// the phone locked (else the digits would land in the foreground app),
    /// and only while the device is under the failed-attempt cap. Checks the
    /// lock state again afterwards. Returns why it did not unlock.
    async fn unlock_for_launch(
        &self,
        p: &dyn WdaProvisioner,
        target: &Target,
        u: &LaunchUnlock,
    ) -> std::result::Result<(), String> {
        let udid = &target.udid;
        match p.lock_state(target).await {
            Some(true) => {}
            Some(false) => {
                u.unlocker.guard.reset();
                return Err(
                    "devicectl reports the phone unlocked, so no passcode was typed".into(),
                );
            }
            None => {
                return Err(
                    "the lock state could not be confirmed with devicectl, so no passcode was typed".into(),
                );
            }
        }
        tracing::info!(
            udid,
            "devicectl confirms the phone is locked; unlocking with the ESP32 keyboard"
        );
        // Checks the board and the guard (refused after a recent failure, or
        // while another unlock of this device runs), then types. A typing
        // error is already recorded.
        let attempt = match u.unlocker.unlock_reported_locked(&u.pin).await {
            Ok(a) => a,
            Err(e) => {
                tracing::warn!(udid, reason = %e.message, "automatic unlock not done");
                return Err(format!("automatic unlock failed: {}", e.message));
            }
        };
        // iOS takes a moment to dismiss the lock screen.
        let deadline = tokio::time::Instant::now() + u.unlocker.verify_timeout;
        let mut state = p.lock_state(target).await;
        while state != Some(false) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(crate::unlock::esp32::VERIFY_POLL).await;
            state = p.lock_state(target).await;
        }
        if state == Some(false) {
            tracing::info!(udid, "unlocked with the ESP32 keyboard");
            attempt.succeeded();
            return Ok(());
        }
        let note = u.unlocker.back_to_lock_screen().await;
        let why = format!(
            "the phone is {} {:?} after typing the passcode (wrong PIN, a lost keystroke, or a \
             lock-screen app such as Camera took the keys); {note}; no further automatic attempts",
            if state == Some(true) {
                "still locked"
            } else {
                "in an unknown lock state"
            },
            u.unlocker.verify_timeout
        );
        attempt.failed(&why);
        Err(why)
    }

    pub async fn teardown(&self, stop_helper: bool, procs: &mut HelperProcesses) {
        procs.kill_forwarder();
        if stop_helper {
            // Killing `simctl launch` leaves the simulator app running.
            let stop = procs.helper_stop.take();
            procs.kill_helper();
            if let Some(cmd) = stop
                && let Err(e) = self.runner.run(&cmd).await
            {
                tracing::warn!(error = %e, "stopping WebDriverAgent failed");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::Output;
    use crate::runner::fake::FakeRunner;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn ready_server() -> MockServer {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/status"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"value": {"ready": true}})),
            )
            .mount(&s)
            .await;
        s
    }

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    fn android(runner: FakeRunner, cfg: AndroidConfig) -> AndroidTransport {
        AndroidTransport {
            adb: Adb::new(Arc::new(runner), "adb"),
            cfg,
            poll: Duration::from_millis(10),
            pins: HashMap::new(),
            unlock_step_delay: Duration::ZERO,
        }
    }

    /// A device with `version` of the UiA2 helper server (and the test
    /// package) installed.
    fn device_with(version: String) -> FakeRunner {
        FakeRunner::new(move |c| {
            Ok(if c.args.contains(&"pm".to_string()) {
                let pkg = c.args.last().unwrap();
                Output::ok(format!("package:{pkg}\n"))
            } else if c.args.contains(&"dumpsys".to_string()) {
                Output::ok(format!(
                    "  Package [{UIA2_SERVER_PKG}] (1):\n    versionName={version}\n"
                ))
            } else {
                Output::ok("")
            })
        })
    }

    fn pinned_device() -> FakeRunner {
        device_with(provision::HelperPin::builtin().version)
    }

    #[tokio::test]
    async fn android_forward_when_helper_already_running() {
        let server = ready_server().await;
        let port = server.address().port();
        let runner = pinned_device();
        let t = android(runner.clone(), AndroidConfig::default());
        let mut procs = HelperProcesses::default();
        t.setup("emu-1", port, true, &mut procs).await.unwrap();
        assert_eq!(
            runner.lines(),
            [
                format!("adb -s emu-1 forward tcp:{port} tcp:6790"),
                format!("adb -s emu-1 shell dumpsys package {UIA2_SERVER_PKG}"),
                "adb -s emu-1 shell pm list packages io.appium.uiautomator2.server.test".into(),
            ]
        );
        assert!(runner.spawn_lines().is_empty());

        t.teardown("emu-1", port, false, &mut procs).await;
        assert_eq!(
            runner.lines().last().unwrap(),
            &format!("adb -s emu-1 forward --remove tcp:{port}")
        );
    }

    #[tokio::test]
    async fn invalid_configured_pin_does_not_break_an_up_to_date_device() {
        let server = ready_server().await;
        let port = server.address().port();
        let runner = pinned_device();
        let mut t = android(runner.clone(), AndroidConfig::default());
        t.pins.insert("emu-1".into(), "12 34".into());
        let mut procs = HelperProcesses::default();
        t.setup("emu-1", port, true, &mut procs).await.unwrap();
        assert!(!runner.lines().iter().any(|l| l.contains(" install ")));
    }

    #[tokio::test]
    async fn android_running_outdated_helper_is_replaced_not_reused() {
        // An old helper answers /status, but the pin still applies: both
        // packages are reinstalled before the readiness check.
        let server = ready_server().await;
        let port = server.address().port();
        let runner = device_with("1.0.0".into());
        let dir = tempfile::tempdir().unwrap();
        let (sp, tp) = (dir.path().join("server.apk"), dir.path().join("test.apk"));
        std::fs::write(&sp, "s").unwrap();
        std::fs::write(&tp, "t").unwrap();
        let cfg = AndroidConfig {
            server_apk: Some(sp.clone()),
            test_apk: Some(tp.clone()),
            helper_version: Some("9.9.9".into()),
            helper_server_sha256: Some(provision::sha256_hex(b"s")),
            helper_test_sha256: Some(provision::sha256_hex(b"t")),
            ..Default::default()
        };
        let t = android(runner.clone(), cfg);
        // The fake device keeps reporting 1.0.0 after the install, so the
        // post-install check fails; what matters is that it was attempted.
        let e = t
            .setup("emu-1", port, true, &mut HelperProcesses::default())
            .await
            .unwrap_err();
        assert_eq!(e.code, code::HELPER_INSTALL_FAILED);
        let lines = runner.lines();
        assert!(lines.contains(&format!("adb -s emu-1 uninstall {UIA2_SERVER_PKG}")));
        assert!(lines.contains(&format!("adb -s emu-1 install -r -t {}", sp.display())));

        // Without launch_helper the user manages the helper: no provisioning.
        let runner = device_with("1.0.0".into());
        let t = android(runner.clone(), AndroidConfig::default());
        t.setup("emu-1", port, false, &mut HelperProcesses::default())
            .await
            .unwrap();
        assert_eq!(
            runner.lines(),
            [format!("adb -s emu-1 forward tcp:{port} tcp:6790")]
        );
    }

    #[tokio::test]
    async fn android_launches_instrumentation_when_status_fails() {
        let port = free_port();
        // The pinned helper is installed: nothing to install.
        let runner = pinned_device();
        let cfg = AndroidConfig {
            startup_timeout_secs: 0,
            ..Default::default()
        };
        let t = android(runner.clone(), cfg);
        let mut procs = HelperProcesses::default();
        let e = t.setup("emu-1", port, true, &mut procs).await.unwrap_err();
        assert_eq!(e.code, code::HELPER_START_FAILED);
        assert!(e.is_transport());
        assert_eq!(
            runner.spawn_lines(),
            [
                "adb -s emu-1 shell am instrument -w -e disableAnalytics true \
              io.appium.uiautomator2.server.test/androidx.test.runner.AndroidJUnitRunner"
            ]
        );
        // The failed helper launch is cleaned up.
        assert_eq!(runner.killed.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn android_missing_apks_is_transport_error_with_hint() {
        let port = free_port();
        let runner = FakeRunner::default(); // nothing installed
        let cfg = AndroidConfig {
            helper_auto_install: false,
            ..Default::default()
        };
        let t = android(runner.clone(), cfg);
        let e = t
            .setup("emu-1", port, true, &mut HelperProcesses::default())
            .await
            .unwrap_err();
        assert!(e.is_transport());
        assert!(e.hint.unwrap().contains("helper_auto_install"));
        assert!(runner.spawn_lines().is_empty());
    }

    #[tokio::test]
    async fn android_installs_configured_apks() {
        let port = free_port();
        let runner = FakeRunner::default();
        let dir = tempfile::tempdir().unwrap();
        let (sp, tp) = (dir.path().join("server.apk"), dir.path().join("test.apk"));
        std::fs::write(&sp, "s").unwrap();
        std::fs::write(&tp, "t").unwrap();
        let cfg = AndroidConfig {
            server_apk: Some(sp.clone()),
            test_apk: Some(tp.clone()),
            startup_timeout_secs: 0,
            ..Default::default()
        };
        let t = android(runner.clone(), cfg);
        let _ = t
            .setup("emu-1", port, true, &mut HelperProcesses::default())
            .await;
        let lines = runner.lines();
        assert!(lines.contains(&format!("adb -s emu-1 install -r -t {}", sp.display())));
        assert!(lines.contains(&format!("adb -s emu-1 install -r -t {}", tp.display())));
    }

    #[tokio::test]
    async fn ios_spawns_forwarder_and_uses_running_wda() {
        let server = ready_server().await;
        let port = server.address().port();
        let runner = FakeRunner::default();
        let t = IosTransport {
            runner: Arc::new(runner.clone()),
            cfg: IosConfig::default(),
            poll: Duration::from_millis(10),
            forward_grace: Duration::from_millis(50),
            provisioner: None,
            locked_unlock: None,
        };
        let mut procs = HelperProcesses::default();
        let c = t.setup("UDID-1", port, true, &mut procs).await.unwrap();
        assert_eq!(c.base(), format!("http://127.0.0.1:{port}"));
        assert_eq!(
            runner.spawn_lines(),
            [format!("iproxy {port}:8100 -u UDID-1")]
        );
        t.teardown(false, &mut procs).await;
        assert_eq!(runner.killed.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn ios_launches_wda_or_reports_transport_error() {
        let port = free_port();
        let runner = FakeRunner::default();
        let mut cfg = IosConfig {
            startup_timeout_secs: 0,
            ..Default::default()
        };
        let t = IosTransport {
            runner: Arc::new(runner.clone()),
            cfg: cfg.clone(),
            poll: Duration::from_millis(5),
            forward_grace: Duration::from_millis(5),
            provisioner: None,
            locked_unlock: None,
        };
        let e = t
            .setup("U", port, true, &mut HelperProcesses::default())
            .await
            .unwrap_err();
        assert_eq!((e.is_transport(), e.code), (true, code::HELPER_UNREACHABLE));

        cfg.wda_launch_command = ["ios", "runwda", "--udid={udid}"]
            .map(String::from)
            .to_vec();
        let t = IosTransport { cfg, ..t };
        let e = t
            .setup("U", port, true, &mut HelperProcesses::default())
            .await
            .unwrap_err();
        assert_eq!(e.code, code::HELPER_START_FAILED);
        assert!(
            runner
                .spawn_lines()
                .contains(&"ios runwda --udid=U".to_string())
        );
    }

    #[tokio::test]
    async fn ios_provisioner_builds_once_and_relaunches_without_rebuilding() {
        use crate::config::{WdaBackend, WdaConfig};
        use crate::wda::xcode::tests::{wda_checkout, xcode_response};
        use std::sync::atomic::{AtomicBool, Ordering};

        let up = Arc::new(AtomicBool::new(false));
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/status"))
            .respond_with(crate::wda::tests::Gate(up.clone()))
            .mount(&server)
            .await;
        let port = server.address().port();
        let up2 = up.clone();
        let runner = FakeRunner::new(|c| xcode_response(c, None)).with_spawn(move |c| {
            if c.args.first().map(String::as_str) == Some("test-without-building") {
                up2.store(true, Ordering::SeqCst);
            }
            (String::new(), None)
        });
        let wda = WdaConfig {
            provisioner: WdaBackend::Xcodebuild,
            project_dir: Some(wda_checkout()),
            cache_dir: Some(crate::lease::tests::temp_dir()),
            team_id: Some("TEAM123456".into()),
            bundle_id: Some("com.example.WebDriverAgentRunner".into()),
            ..Default::default()
        };
        let runner_arc: Arc<dyn CommandRunner> = Arc::new(runner.clone());
        let cfg = IosConfig {
            wda,
            ..Default::default()
        };
        let t = IosTransport {
            runner: runner_arc.clone(),
            provisioner: crate::wda::from_config(&cfg, runner_arc.clone()),
            locked_unlock: None,
            cfg,
            poll: Duration::from_millis(5),
            forward_grace: Duration::from_millis(20),
        };
        let builds = || {
            runner
                .lines()
                .iter()
                .filter(|l| l.contains("build-for-testing"))
                .count()
        };

        // Without launch_helper nothing is built.
        let e = t
            .setup(
                "00008030-0001",
                port,
                false,
                &mut HelperProcesses::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(e.code, code::HELPER_UNREACHABLE);
        assert_eq!(builds(), 0);

        let mut procs = HelperProcesses::default();
        t.setup("00008030-0001", port, true, &mut procs)
            .await
            .unwrap();
        assert_eq!(builds(), 1);
        assert!(procs.helper.is_some() && procs.forwarder.is_some());
        assert_eq!(procs.wda_port, None);
        let spawns = runner.spawn_lines();
        assert_eq!(spawns[0], format!("iproxy {port}:8100 -u 00008030-0001"));
        assert!(
            spawns
                .last()
                .unwrap()
                .starts_with("xcodebuild test-without-building -xctestrun ")
        );

        // WDA stops; the next session relaunches it from the cached build.
        t.teardown(true, &mut procs).await;
        up.store(false, Ordering::SeqCst);
        t.setup("00008030-0001", port, true, &mut procs)
            .await
            .unwrap();
        assert_eq!(builds(), 1);
        assert_eq!(
            runner
                .spawn_lines()
                .iter()
                .filter(|l| l.contains("test-without-building"))
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn stop_helper_terminates_a_provisioned_simulator_wda() {
        let runner = FakeRunner::default();
        let t = IosTransport {
            runner: Arc::new(runner.clone()),
            cfg: IosConfig::default(),
            poll: Duration::from_millis(5),
            forward_grace: Duration::from_millis(5),
            provisioner: None,
            locked_unlock: None,
        };
        let target = Target {
            udid: "SIM-1".into(),
            simulator: true,
            port: 8130,
        };
        let mut procs = HelperProcesses {
            helper_stop: Some(crate::wda::sim::stop_command(&target)),
            wda_port: Some(8130),
            ..Default::default()
        };
        t.teardown(false, &mut procs).await;
        assert!(runner.lines().is_empty() && procs.wda_port.is_some());
        t.teardown(true, &mut procs).await;
        assert_eq!(
            runner.lines(),
            ["xcrun simctl terminate SIM-1 com.facebook.WebDriverAgentRunner.xctrunner"]
        );
        assert!(procs.wda_port.is_none() && procs.helper_stop.is_none());
    }

    #[tokio::test]
    async fn the_pin_is_typed_only_on_a_phone_devicectl_reports_locked() {
        use crate::config::{WdaBackend, WdaConfig};
        use crate::unlock::guard::UnlockGuard;
        use crate::wda::xcode::tests::{wda_checkout, xcode_response};
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

        // The fake phone: devicectl reports `locked`; typing the PIN unlocks
        // it when `pin_ok` (after `lag` more devicectl checks); XCTest prints "Unlock ... to Continue" while it
        // is locked or while `ui_prompt` (the Enable UI Automation sheet) is up.
        let up = Arc::new(AtomicBool::new(false));
        let locked = Arc::new(AtomicBool::new(true));
        let pin_ok = Arc::new(AtomicBool::new(true));
        let ui_prompt = Arc::new(AtomicBool::new(false));
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/status"))
            .respond_with(crate::wda::tests::Gate(up.clone()))
            .mount(&server)
            .await;
        let lag = Arc::new(AtomicU32::new(0));
        let countdown = Arc::new(AtomicU32::new(0));
        let (l1, p1) = (locked.clone(), pin_ok.clone());
        let (lag1, cd1) = (lag.clone(), countdown.clone());
        // The passcode field: digits typed so far (6-digit code, submits
        // itself on the sixth).
        let field = Arc::new(std::sync::Mutex::new(String::new()));
        let runner = FakeRunner::new(move |c| {
            if c.program == "bt-kbd" {
                let mut f = field.lock().unwrap();
                if c.args.iter().any(|a| a == "type") {
                    let ch = c.stdin.clone().unwrap();
                    assert_eq!(ch.len(), 1, "one character per keystroke");
                    f.push_str(&ch);
                    if f.len() == 6 {
                        if p1.load(Ordering::SeqCst) && *f == "123456" {
                            match lag1.load(Ordering::SeqCst) {
                                0 => l1.store(false, Ordering::SeqCst),
                                n => cd1.store(n, Ordering::SeqCst),
                            }
                        }
                        f.clear();
                    }
                } else if c.args.last().map(String::as_str) == Some("backspace") {
                    f.pop();
                } else if c.args.last().map(String::as_str) == Some("a") {
                    // Ignored by a numeric passcode field.
                }
                return Ok(Output::ok("connected\n"));
            }
            if c.args.first().map(String::as_str) == Some("devicectl") {
                // iOS takes a moment to dismiss the lock screen.
                if cd1.load(Ordering::SeqCst) > 0 && cd1.fetch_sub(1, Ordering::SeqCst) == 1 {
                    l1.store(false, Ordering::SeqCst);
                }
                let json = format!(
                    r#"{{"result":{{"passcodeRequired":{}}}}}"#,
                    l1.load(Ordering::SeqCst)
                );
                std::fs::write(c.args.last().unwrap(), json).unwrap();
                return Ok(Output::ok(""));
            }
            xcode_response(c, None)
        })
        .with_spawn({
            let (up, locked, ui_prompt) = (up.clone(), locked.clone(), ui_prompt.clone());
            move |c| {
                if c.program != "xcodebuild" {
                    return (String::new(), None);
                }
                if locked.load(Ordering::SeqCst) || ui_prompt.load(Ordering::SeqCst) {
                    (
                        include_str!("../wda/fixtures/xcodebuild_unlock_to_continue.txt").into(),
                        None,
                    )
                } else {
                    up.store(true, Ordering::SeqCst);
                    (String::new(), None)
                }
            }
        });
        let cfg = IosConfig {
            wda: WdaConfig {
                provisioner: WdaBackend::Xcodebuild,
                project_dir: Some(wda_checkout()),
                cache_dir: Some(crate::lease::tests::temp_dir()),
                team_id: Some("TEAM123456".into()),
                bundle_id: Some("com.example.WebDriverAgentRunner".into()),
                launch_timeout_secs: 1,
                ..Default::default()
            },
            ..Default::default()
        };
        let runner_arc: Arc<dyn CommandRunner> = Arc::new(runner.clone());
        let state_dir = crate::lease::tests::temp_dir();
        // A fresh guard each time, as a new session (or server process) builds.
        let guard = || UnlockGuard::new(&state_dir, "00008030-0001", Duration::ZERO);
        let unlocker = |verify_timeout| {
            Arc::new(Esp32PinUnlocker {
                runner: runner_arc.clone(),
                bt_kbd: "bt-kbd".into(),
                serial_port: None,
                type_timeout_secs: 10,
                alphanumeric: false,
                step_delay: Duration::ZERO,
                settle_delay: Duration::ZERO,
                key_delay: Duration::ZERO,
                verify_timeout,
                wake_key: "esc".into(),
                prompt_key: "a".into(),
                wake: crate::config::IosWake::KeySpace,
                wda: None,
                guard: guard(),
            })
        };
        let with_pin = || {
            Some(LaunchUnlock {
                unlocker: unlocker(Duration::ZERO),
                pin: Pin::new("123456").unwrap(),
            })
        };
        let mut t = IosTransport {
            runner: runner_arc.clone(),
            provisioner: crate::wda::from_config(&cfg, runner_arc.clone()),
            locked_unlock: None,
            cfg,
            poll: Duration::from_millis(5),
            forward_grace: Duration::from_millis(20),
        };
        let port = server.address().port();
        let typed = || {
            runner
                .lines()
                .iter()
                .filter(|l| l.starts_with("bt-kbd") && l.contains("type"))
                .count()
                / 6
        };
        async fn setup(t: &IosTransport, port: u16) -> Result<HelperClient> {
            t.setup("00008030-0001", port, true, &mut HelperProcesses::default())
                .await
        }

        // Locked, no PIN: device_locked, nothing typed.
        let e = setup(&t, port).await.unwrap_err();
        assert_eq!(e.code, code::DEVICE_LOCKED);
        assert_eq!(typed(), 0);

        // Unlocked, iOS waiting for "Enable UI Automation": XCTest still says
        // "Unlock ... to Continue", but nothing is typed and it is not
        // reported as locked.
        t.locked_unlock = with_pin();
        locked.store(false, Ordering::SeqCst);
        ui_prompt.store(true, Ordering::SeqCst);
        let e = setup(&t, port).await.unwrap_err();
        assert_ne!(e.code, code::DEVICE_LOCKED, "{}", e.message);
        assert!(e.hint.unwrap().contains("Enable UI Automation"));
        assert_eq!(typed(), 0);
        ui_prompt.store(false, Ordering::SeqCst);

        // Locked with a wrong PIN: one attempt, then no more (lockout guard).
        locked.store(true, Ordering::SeqCst);
        pin_ok.store(false, Ordering::SeqCst);
        let e = setup(&t, port).await.unwrap_err();
        assert_eq!(e.code, code::DEVICE_LOCKED);
        assert!(e.message.contains("still locked"), "{}", e.message);
        assert!(e.message.contains("Cmd+H"), "{}", e.message);
        assert_eq!(runner.lines().last().unwrap(), "bt-kbd shortcut home");
        assert_eq!(typed(), 1);
        assert_eq!(guard().record().unwrap().failures, 1);
        // The failure is persisted: a new session / process does not retry.
        t.locked_unlock = with_pin();
        let e = setup(&t, port).await.unwrap_err();
        assert!(
            e.message.contains("not typing the passcode again"),
            "{}",
            e.message
        );
        assert_eq!(typed(), 1);

        // Unlocked by hand: WDA launches and the count resets; the next
        // time the phone is locked the right PIN unlocks it, even though
        // devicectl still reports it locked for two more checks.
        locked.store(false, Ordering::SeqCst);
        setup(&t, port).await.unwrap();
        assert!(guard().record().is_none());
        up.store(false, Ordering::SeqCst);
        locked.store(true, Ordering::SeqCst);
        pin_ok.store(true, Ordering::SeqCst);
        lag.store(2, Ordering::SeqCst);
        t.locked_unlock = Some(LaunchUnlock {
            unlocker: unlocker(Duration::from_secs(5)),
            pin: Pin::new("123456").unwrap(),
        });
        let mut procs = HelperProcesses::default();
        t.setup("00008030-0001", port, true, &mut procs)
            .await
            .unwrap();
        assert!(procs.helper.is_some());
        assert_eq!(typed(), 2);
        assert!(guard().record().is_none(), "a success leaves no record");
        let kbd: Vec<String> = runner
            .lines()
            .into_iter()
            .filter(|l| l.starts_with("bt-kbd"))
            .collect();
        let mut want = vec!["bt-kbd status", "bt-kbd key esc", "bt-kbd key a"];
        want.extend(["bt-kbd --timeout 10 type -"; 6]);
        assert_eq!(&kbd[kbd.len() - want.len()..], want);
    }
}
