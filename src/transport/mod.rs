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

use adb::{Adb, UIA2_SERVER_PKG};

/// Background processes owned on behalf of one device's helper.
#[derive(Default)]
pub struct HelperProcesses {
    /// Port forwarder (iOS); killed when the session ends.
    pub forwarder: Option<Box<dyn Background>>,
    /// Helper launcher (UiA2 instrumentation / WDA xcodebuild). Survives
    /// `end_session` unless `stop_helper` is requested.
    pub helper: Option<Box<dyn Background>>,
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
        if let Some(cmd) = self.template(&self.cfg.forward_command, udid, host_port) {
            procs.kill_forwarder();
            procs.forwarder = Some(self.runner.spawn(&cmd).await?);
        }
        if wait_ready(&client, self.forward_grace, self.poll).await {
            return Ok(client);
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

    pub fn teardown(&self, stop_helper: bool, procs: &mut HelperProcesses) {
        procs.kill_forwarder();
        if stop_helper {
            procs.kill_helper();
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
        };
        let mut procs = HelperProcesses::default();
        let c = t.setup("UDID-1", port, true, &mut procs).await.unwrap();
        assert_eq!(c.base(), format!("http://127.0.0.1:{port}"));
        assert_eq!(
            runner.spawn_lines(),
            [format!("iproxy {port}:8100 -u UDID-1")]
        );
        t.teardown(false, &mut procs);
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
}
