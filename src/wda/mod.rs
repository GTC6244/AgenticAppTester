//! Automatic WebDriverAgent provisioning: build / sign / install / launch.
//!
//! Enabled with `[ios.wda] provisioner = "xcodebuild" | "go_ios"`. When the
//! forwarded `/status` does not answer, the iOS transport calls
//! [`WdaProvisioner::ensure_running`], which builds or installs WDA if needed,
//! launches it as a managed child (recorded in the device lease, so a crashed
//! server's WDA is reaped), and waits for `/status`. The child's output is
//! kept in a ring buffer and attached to `transport` errors, and known
//! signing / trust / tunnel / lock failures get their own error codes.
//!
//! Simulators need no signing: they use a prebuilt `Build-Sim` zip
//! (`ios.wda.sim_prebuilt_zip`) or a `CODE_SIGNING_ALLOWED=NO` build.

pub mod classify;
pub mod goios;
pub mod sim;
pub mod support;
pub mod xcode;

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;

use crate::config::{IosConfig, WdaBackend};
use crate::error::{Result, ToolError, code};
use crate::helper::HelperClient;
use crate::runner::{Background, Cmd, CommandRunner};

pub use goios::GoIosProvisioner;
pub use xcode::XcodebuildProvisioner;

/// The device WDA is provisioned for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub udid: String,
    pub simulator: bool,
    /// Port WDA listens on: on the device for real devices, on the host for
    /// simulators (which share the host's network, so each gets its own).
    pub port: u16,
}

#[async_trait]
pub trait WdaProvisioner: Send + Sync {
    /// Backend name, for messages.
    fn name(&self) -> &'static str;

    fn runner(&self) -> &dyn CommandRunner;

    /// Checks prerequisites (tunnel, signing settings), builds or installs WDA
    /// if needed, and returns the long-running command that runs it.
    async fn prepare(&self, target: &Target) -> Result<Cmd>;

    /// Command that stops WDA when killing its launcher does not (on a
    /// simulator, `simctl launch` exits but the app keeps running).
    fn stop_command(&self, target: &Target) -> Option<Cmd> {
        target.simulator.then(|| sim::stop_command(target))
    }

    /// Drops a cached build for `target` so the next `prepare` rebuilds and
    /// re-signs it. Returns whether there was one.
    async fn invalidate(&self, _target: &Target) -> bool {
        false
    }

    /// Builds / installs WDA if needed, launches it and waits until `client`
    /// answers `/status`. Returns the running child; on failure it is killed
    /// and the error carries its last output lines. An expired profile is
    /// handled without a human: the build is dropped and redone once.
    async fn ensure_running(
        &self,
        target: &Target,
        client: &HelperClient,
        timeout: Duration,
        poll: Duration,
    ) -> Result<Box<dyn Background>> {
        match self.launch(target, client, timeout, poll).await {
            Err(e) if e.code == code::PROFILE_EXPIRED && self.invalidate(target).await => {
                tracing::warn!("WebDriverAgent's profile expired; rebuilding and relaunching");
                self.launch(target, client, timeout, poll).await
            }
            r => r,
        }
    }

    /// Whether the phone is locked (passcode required), from `xcrun devicectl
    /// device info lockState`. `None` when unknown (not macOS, a simulator,
    /// devicectl missing or failing). Callers must treat `None` as "maybe
    /// unlocked": never type a passcode on it.
    async fn lock_state(&self, target: &Target) -> Option<bool> {
        if target.simulator {
            return None;
        }
        devicectl_lock_state(self.runner(), &target.udid).await
    }

    /// One `prepare` + launch + wait for `/status`. On every failure after
    /// the launch the child is killed and `stop_command` runs, so a simulator
    /// WDA does not outlive a failed launch.
    async fn launch(
        &self,
        target: &Target,
        client: &HelperClient,
        timeout: Duration,
        poll: Duration,
    ) -> Result<Box<dyn Background>> {
        let cmd = self.prepare(target).await?;
        let mut child = self.runner().spawn(&cmd).await?;
        match self
            .wait_ready(target, &cmd, child.as_mut(), client, timeout, poll)
            .await
        {
            Ok(()) => Ok(child),
            Err(e) => {
                child.kill();
                if let Some(stop) = self.stop_command(target)
                    && let Err(se) = self.runner().run(&stop).await
                {
                    tracing::warn!(error = %se, "stopping WebDriverAgent after a failed launch failed");
                }
                Err(e)
            }
        }
    }

    /// Polls `/status` until it answers, the child exits, a known failure
    /// shows up in its output, or `timeout` passes.
    async fn wait_ready(
        &self,
        target: &Target,
        cmd: &Cmd,
        child: &mut dyn Background,
        client: &HelperClient,
        timeout: Duration,
        poll: Duration,
    ) -> Result<()> {
        let deadline = Instant::now() + timeout;
        let mut exited = None;
        // Codes not to fail fast on: "Unlock ... to Continue" also shows
        // while iOS waits for the "Enable UI Automation" confirmation on an
        // unlocked phone, so a lock report counts only once devicectl
        // confirms it.
        let mut skip: Vec<&'static str> = Vec::new();
        loop {
            if client.is_ready().await {
                return Ok(());
            }
            // Known failures (device locked, untrusted certificate...) fail
            // fast: xcodebuild may wait forever for a locked device.
            let output = child.output();
            if let Some(mut e) = classify::classify_except(&output, &skip) {
                if e.code == code::XCODE_TOO_OLD {
                    // The DeviceSupport line alone is not fatal yet (WDA may
                    // still come up); once XCTest fails too, it names the
                    // cause. `prepare` already rejected a known mismatch.
                    let mut also = skip.clone();
                    also.push(code::XCODE_TOO_OLD);
                    if child.exit_status().is_some()
                        || classify::classify_except(&output, &also).is_some()
                    {
                        return Err(e);
                    }
                } else if e.code != code::DEVICE_LOCKED {
                    return Err(e);
                } else {
                    match self.lock_state(target).await {
                        Some(false) => {
                            tracing::info!(
                                udid = %target.udid,
                                "XCTest reported the phone locked, but devicectl says it is unlocked; waiting \
                                 (iOS may be asking to Enable UI Automation)"
                            );
                            skip.push(code::DEVICE_LOCKED);
                        }
                        Some(true) => return Err(e),
                        None => {
                            e.message.push_str(
                            "\n(the lock state could not be confirmed with devicectl; if the phone is unlocked, \
                             check Settings > Developer > Enable UI Automation)",
                        );
                            return Err(e);
                        }
                    }
                }
            }
            if let Some(status) = child.exit_status() {
                exited = Some(status);
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(poll).await;
        }
        let output = child.output();
        let what = match exited {
            Some(s) => format!(
                "WebDriverAgent launcher `{}` exited with {s} before /status answered",
                cmd.display()
            ),
            None => format!("WebDriverAgent did not answer /status within {timeout:?}"),
        };
        let mut hint = String::from(
            "See the output above. Check the device trusts the developer certificate, UI automation is enabled \
             (Settings > Developer > Enable UI Automation), and the forwarder works.",
        );
        if !skip.is_empty() {
            hint.push_str(
                " XCTest said the phone was locked while devicectl reported it unlocked: iOS is most likely \
                 waiting for the \"Enable UI Automation\" confirmation on the phone.",
            );
        }
        Err(classify::failure_except(
            &output,
            &skip,
            code::HELPER_START_FAILED,
            &what,
            hint,
        ))
    }
}

/// `xcrun devicectl device info lockState`: `Some(true)` if a passcode is
/// required (locked), `Some(false)` if unlocked, `None` if unknown.
pub async fn devicectl_lock_state(runner: &dyn CommandRunner, udid: &str) -> Option<bool> {
    let text = devicectl_json(
        runner,
        "lockstate",
        &["device", "info", "lockState", "--device", udid],
    )
    .await?;
    parse_lock_state(&text)
}

/// Runs `xcrun devicectl <args> --quiet --json-output <tmp>` and returns the
/// JSON it wrote. `None` when unknown: not macOS, devicectl missing (Xcode
/// older than 15) or failing, or no output file. `tag` names the temp file.
pub(crate) async fn devicectl_json(
    runner: &dyn CommandRunner,
    tag: &str,
    args: &[&str],
) -> Option<String> {
    // Tests run it against a fake runner on every OS.
    if !cfg!(target_os = "macos") && !cfg!(test) {
        return None;
    }
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let json = std::env::temp_dir().join(format!("aat-{tag}-{}-{nonce}.json", std::process::id()));
    let mut argv = vec!["devicectl".to_string()];
    argv.extend(args.iter().map(|a| a.to_string()));
    argv.extend(["--quiet".into(), "--json-output".into(), path_str(&json)]);
    let cmd = Cmd::new("xcrun", argv).timeout(Duration::from_secs(30));
    let ran = runner.run(&cmd).await;
    let text = std::fs::read_to_string(&json).ok();
    let _ = std::fs::remove_file(&json);
    if !ran.is_ok_and(|o| o.success()) {
        return None;
    }
    text
}

/// `result.passcodeRequired` from devicectl's JSON output.
fn parse_lock_state(json: &str) -> Option<bool> {
    serde_json::from_str::<serde_json::Value>(json)
        .ok()?
        .pointer("/result/passcodeRequired")?
        .as_bool()
}

/// The configured provisioner, if provisioning is enabled.
pub fn from_config(
    ios: &IosConfig,
    runner: Arc<dyn CommandRunner>,
) -> Option<Arc<dyn WdaProvisioner>> {
    let cfg = &ios.wda;
    match cfg.backend(&ios.wda_launch_command) {
        WdaBackend::None | WdaBackend::Auto => None,
        WdaBackend::Xcodebuild => Some(Arc::new(XcodebuildProvisioner::new(cfg.clone(), runner))),
        WdaBackend::GoIos => Some(Arc::new(GoIosProvisioner::new(cfg.clone(), runner))),
    }
}

/// True if `udid` is an iOS simulator known to `simctl` (macOS only).
pub async fn is_simulator(runner: &dyn CommandRunner, udid: &str) -> bool {
    if !cfg!(target_os = "macos") {
        return false;
    }
    let cmd = Cmd::new("xcrun", ["simctl", "list", "devices", "-j"]);
    match runner.run(&cmd).await {
        Ok(out) if out.success() => simctl_has(&out.stdout, udid),
        _ => false,
    }
}

fn simctl_has(json: &str, udid: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(json)
        .ok()
        .and_then(|v| v.get("devices").cloned())
        .and_then(|d| d.as_object().cloned())
        .is_some_and(|runtimes| {
            runtimes
                .values()
                .filter_map(|v| v.as_array())
                .flatten()
                .any(|d| d.get("udid").and_then(|u| u.as_str()) == Some(udid))
        })
}

/// A setting provisioning needs is missing.
pub(crate) fn not_configured(what: &str, hint: &str) -> ToolError {
    ToolError::transport(
        code::WDA_NOT_CONFIGURED,
        format!("WebDriverAgent provisioning: {what}"),
    )
    .with_hint(hint.to_string())
}

/// Reads a secret from the environment (never from the config file).
pub(crate) fn secret(var: &str) -> Option<String> {
    std::env::var(var).ok().filter(|v| !v.is_empty())
}

/// Keeps a path segment to `[A-Za-z0-9._-]`.
pub(crate) fn sanitize(s: &str) -> String {
    let mut out: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    while out.contains("--") {
        out = out.replace("--", "-");
    }
    let out = out.trim_start_matches(['-', '.']).trim_end_matches('-');
    if out.is_empty() {
        "_".into()
    } else {
        out.to_string()
    }
}

pub(crate) fn path_str(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

pub(crate) fn mkdirs(p: &Path) -> Result<()> {
    std::fs::create_dir_all(p).map_err(|e| {
        ToolError::transport(
            code::COMMAND_FAILED,
            format!("creating {}: {e}", p.display()),
        )
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::runner::Output;
    use crate::runner::fake::FakeRunner;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    pub async fn ready_server() -> MockServer {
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

    pub fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    /// `/status` answers only while the flag is set.
    pub struct Gate(pub Arc<std::sync::atomic::AtomicBool>);

    impl wiremock::Respond for Gate {
        fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
            if self.0.load(std::sync::atomic::Ordering::SeqCst) {
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"value": {"ready": true}}))
            } else {
                ResponseTemplate::new(503)
            }
        }
    }

    /// Launches `echo`; tests script the child via `FakeRunner::with_spawn`.
    struct Echo(FakeRunner);

    #[async_trait]
    impl WdaProvisioner for Echo {
        fn name(&self) -> &'static str {
            "echo"
        }
        fn runner(&self) -> &dyn CommandRunner {
            &self.0
        }
        async fn prepare(&self, _: &Target) -> Result<Cmd> {
            Ok(Cmd::new("wda", ["run"]))
        }
    }

    fn target() -> Target {
        Target {
            udid: "U".into(),
            simulator: false,
            port: 8100,
        }
    }

    const SHORT: Duration = Duration::from_millis(30);
    const POLL: Duration = Duration::from_millis(5);

    #[tokio::test]
    async fn ensure_running_returns_the_child_once_status_answers() {
        let server = ready_server().await;
        let runner = FakeRunner::default();
        let p = Echo(runner.clone());
        let client = HelperClient::for_port(server.address().port());
        let child = p
            .ensure_running(&target(), &client, SHORT, POLL)
            .await
            .unwrap();
        assert_eq!(child.description(), "wda run");
        assert!(runner.killed.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn device_locked_fails_fast_with_its_own_code() {
        let runner = FakeRunner::default().with_spawn(|_| {
            (
                include_str!("fixtures/xcodebuild_unlock_to_continue.txt").into(),
                None,
            )
        });
        let p = Echo(runner.clone());
        let client = HelperClient::for_port(free_port());
        let e = p
            .ensure_running(&target(), &client, Duration::from_secs(30), POLL)
            .await
            .err()
            .unwrap();
        assert_eq!((e.is_transport(), e.code), (true, code::DEVICE_LOCKED));
        assert!(e.message.contains("Unlock"), "{}", e.message);
        assert_eq!(runner.killed.lock().unwrap().len(), 1);
    }

    /// Like `Echo`, with a fixed devicectl lock state.
    struct LockEcho(FakeRunner, Option<bool>);

    #[async_trait]
    impl WdaProvisioner for LockEcho {
        fn name(&self) -> &'static str {
            "lock-echo"
        }
        fn runner(&self) -> &dyn CommandRunner {
            &self.0
        }
        async fn prepare(&self, _: &Target) -> Result<Cmd> {
            Ok(Cmd::new("wda", ["run"]))
        }
        async fn lock_state(&self, _: &Target) -> Option<bool> {
            self.1
        }
    }

    fn preflight_runner() -> FakeRunner {
        FakeRunner::default().with_spawn(|_| {
            (
                include_str!("fixtures/xcodebuild_unlock_to_continue.txt").into(),
                None,
            )
        })
    }

    #[tokio::test]
    async fn unlock_to_continue_on_an_unlocked_phone_is_not_device_locked() {
        // devicectl says unlocked: keep waiting, never report device_locked.
        let client = HelperClient::for_port(free_port());
        let e = LockEcho(preflight_runner(), Some(false))
            .ensure_running(&target(), &client, Duration::from_millis(80), POLL)
            .await
            .err()
            .unwrap();
        assert_eq!(e.code, code::HELPER_START_FAILED, "{}", e.message);
        assert!(
            e.message.contains("did not answer /status"),
            "{}",
            e.message
        );
        assert!(e.hint.unwrap().contains("Enable UI Automation"));

        // Confirmed locked: device_locked, fast.
        let e = LockEcho(preflight_runner(), Some(true))
            .ensure_running(&target(), &client, Duration::from_secs(30), POLL)
            .await
            .err()
            .unwrap();
        assert_eq!(e.code, code::DEVICE_LOCKED);

        // The real automation-mode timeout gets its own code, never device_locked.
        let runner = FakeRunner::default().with_spawn(|_| {
            (
                include_str!("fixtures/xcodebuild_ui_automation_timeout.txt").into(),
                Some(65),
            )
        });
        let e = LockEcho(runner, Some(false))
            .ensure_running(&target(), &client, Duration::from_secs(30), POLL)
            .await
            .err()
            .unwrap();
        assert_eq!(e.code, code::UI_AUTOMATION_DISABLED);
    }

    #[tokio::test]
    async fn device_support_errors_report_xcode_too_old_not_ui_automation() {
        let client = HelperClient::for_port(free_port());
        // The captured run: DeviceSupport error, then the automation timeout.
        let runner = FakeRunner::default().with_spawn(|_| {
            (
                include_str!("fixtures/xcodebuild_device_support_timeout.txt").into(),
                Some(65),
            )
        });
        let e = LockEcho(runner, Some(false))
            .ensure_running(&target(), &client, Duration::from_secs(30), POLL)
            .await
            .err()
            .unwrap();
        assert_eq!(e.code, code::XCODE_TOO_OLD, "{}", e.message);
        assert!(e.hint.unwrap().contains("Install an Xcode"));

        // The DeviceSupport line alone, XCTest still running: keep waiting
        // (WDA may come up), and name it if /status never answers.
        let runner = FakeRunner::default().with_spawn(|_| {
            (
                "[MT] DVTDevice: Error locating DeviceSupport directory using Optional(\"arm64e\"): nilError"
                    .into(),
                None,
            )
        });
        let e = Echo(runner)
            .ensure_running(&target(), &client, Duration::from_millis(80), POLL)
            .await
            .err()
            .unwrap();
        assert_eq!(e.code, code::XCODE_TOO_OLD);
        let server = ready_server().await;
        let runner = FakeRunner::default()
            .with_spawn(|_| ("Error locating DeviceSupport directory".into(), None));
        Echo(runner)
            .ensure_running(
                &target(),
                &HelperClient::for_port(server.address().port()),
                SHORT,
                POLL,
            )
            .await
            .unwrap();

        // XCTest exits with only the DeviceSupport line: that is the cause.
        let runner = FakeRunner::default()
            .with_spawn(|_| ("Error locating DeviceSupport directory".into(), Some(65)));
        let e = Echo(runner)
            .ensure_running(&target(), &client, Duration::from_secs(30), POLL)
            .await
            .err()
            .unwrap();
        assert_eq!(e.code, code::XCODE_TOO_OLD);

        // Next to "Unlock ... to Continue", the lock is confirmed with
        // devicectl as usual instead of being reported as xcode_too_old.
        let both = || {
            FakeRunner::default().with_spawn(|_| {
                (
                    format!(
                        "Error locating DeviceSupport directory\n{}",
                        include_str!("fixtures/xcodebuild_unlock_to_continue.txt")
                    ),
                    None,
                )
            })
        };
        let e = LockEcho(both(), Some(true))
            .ensure_running(&target(), &client, Duration::from_secs(30), POLL)
            .await
            .err()
            .unwrap();
        assert_eq!(e.code, code::DEVICE_LOCKED);
        // Unlocked: keep waiting; /status never answers, so the
        // DeviceSupport line names the cause.
        let e = LockEcho(both(), Some(false))
            .ensure_running(&target(), &client, Duration::from_millis(80), POLL)
            .await
            .err()
            .unwrap();
        assert_eq!(e.code, code::XCODE_TOO_OLD, "{}", e.message);
    }

    #[tokio::test]
    async fn a_failed_simulator_launch_stops_the_simulator_app() {
        let runner = FakeRunner::default().with_spawn(|_| ("boom".into(), Some(1)));
        let client = HelperClient::for_port(free_port());
        let sim = Target {
            udid: "SIM-1".into(),
            simulator: true,
            port: 8130,
        };
        Echo(runner.clone())
            .ensure_running(&sim, &client, Duration::from_secs(30), POLL)
            .await
            .err()
            .unwrap();
        assert_eq!(runner.killed.lock().unwrap().len(), 1);
        assert_eq!(
            runner.lines(),
            ["xcrun simctl terminate SIM-1 com.facebook.WebDriverAgentRunner.xctrunner"]
        );
    }

    #[tokio::test]
    async fn devicectl_lock_state_is_read_from_its_json_output() {
        let reply = |required: &'static str| {
            FakeRunner::new(move |c| {
                let out = c.args.last().unwrap();
                std::fs::write(
                    out,
                    format!(r#"{{"info":{{"outcome":"success"}},"result":{{"passcodeRequired":{required},"unlockedSinceBoot":true}}}}"#),
                )
                .unwrap();
                Ok(Output::ok(""))
            })
        };
        assert_eq!(devicectl_lock_state(&reply("true"), "U").await, Some(true));
        assert_eq!(
            devicectl_lock_state(&reply("false"), "U").await,
            Some(false)
        );
        let r = reply("false");
        devicectl_lock_state(&r, "U").await;
        assert!(r.lines()[0].starts_with("xcrun devicectl device info lockState --device U"));
        let failing = FakeRunner::new(|_| Ok(Output::fail(1, "no device")));
        assert_eq!(devicectl_lock_state(&failing, "U").await, None);
        assert_eq!(parse_lock_state("{}"), None);
    }

    #[tokio::test]
    async fn early_exit_and_timeout_carry_the_ring_buffer() {
        let runner = FakeRunner::default().with_spawn(|_| ("boom: odd failure".into(), Some(70)));
        let client = HelperClient::for_port(free_port());
        let e = Echo(runner)
            .ensure_running(&target(), &client, Duration::from_secs(30), POLL)
            .await
            .err()
            .unwrap();
        assert_eq!(e.code, code::HELPER_START_FAILED);
        assert!(e.message.contains("exited with 70"), "{}", e.message);
        assert!(e.message.contains("boom: odd failure"));

        let runner = FakeRunner::default().with_spawn(|_| ("still waiting".into(), None));
        let e = Echo(runner)
            .ensure_running(&target(), &client, SHORT, POLL)
            .await
            .err()
            .unwrap();
        assert!(e.message.contains("did not answer /status"));
        assert!(e.message.contains("still waiting"));
    }

    #[tokio::test]
    async fn simulators_are_recognised_from_simctl() {
        let json = r#"{"devices":{"com.apple.CoreSimulator.SimRuntime.iOS-26-3":[{"udid":"SIM-1","state":"Booted"}]}}"#;
        let runner = FakeRunner::new(move |_| Ok(Output::ok(json)));
        assert_eq!(
            is_simulator(&runner, "SIM-1").await,
            cfg!(target_os = "macos")
        );
        assert!(!is_simulator(&runner, "00008030-0001").await);
        let failing = FakeRunner::new(|_| Ok(Output::fail(1, "no xcrun")));
        assert!(!is_simulator(&failing, "SIM-1").await);
    }

    #[test]
    fn sanitize_keeps_paths_safe() {
        assert_eq!(sanitize("Xcode 26.3 (17C529)"), "Xcode-26.3-17C529");
        assert_eq!(sanitize("../a/b"), "a-b");
        assert_eq!(sanitize(".."), "_");
    }

    #[test]
    fn disabled_means_no_provisioner() {
        let r: Arc<dyn CommandRunner> = Arc::new(FakeRunner::default());
        let mut ios = IosConfig::default();
        ios.wda.provisioner = WdaBackend::None;
        assert!(from_config(&ios, r.clone()).is_none());
        ios.wda.provisioner = WdaBackend::Auto;
        ios.wda_launch_command = vec!["ios".into(), "runwda".into()];
        assert!(from_config(&ios, r.clone()).is_none());
        ios.wda.provisioner = WdaBackend::GoIos;
        assert_eq!(from_config(&ios, r).unwrap().name(), "go-ios");
    }

    /// Fails once with an expired profile, then works after `invalidate`.
    struct Expiring {
        runner: FakeRunner,
        invalidated: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl WdaProvisioner for Expiring {
        fn name(&self) -> &'static str {
            "expiring"
        }
        fn runner(&self) -> &dyn CommandRunner {
            &self.runner
        }
        async fn prepare(&self, _: &Target) -> Result<Cmd> {
            let fresh = self.invalidated.load(std::sync::atomic::Ordering::SeqCst);
            Ok(Cmd::new("wda", [if fresh { "fresh" } else { "stale" }]))
        }
        async fn invalidate(&self, _: &Target) -> bool {
            self.invalidated
                .store(true, std::sync::atomic::Ordering::SeqCst);
            true
        }
    }

    #[tokio::test]
    async fn an_expired_profile_is_rebuilt_and_relaunched_once() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let up = Arc::new(AtomicBool::new(false));
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/status"))
            .respond_with(Gate(up.clone()))
            .mount(&server)
            .await;
        let up2 = up.clone();
        let runner = FakeRunner::default().with_spawn(move |c| {
            if c.args[0] == "fresh" {
                up2.store(true, Ordering::SeqCst);
                (String::new(), None)
            } else {
                (
                    include_str!("fixtures/xcodebuild_profile_expired.txt").into(),
                    Some(65),
                )
            }
        });
        let p = Expiring {
            runner: runner.clone(),
            invalidated: AtomicBool::new(false),
        };
        let client = HelperClient::for_port(server.address().port());
        let child = p
            .ensure_running(&target(), &client, Duration::from_secs(5), POLL)
            .await
            .unwrap();
        assert_eq!(child.description(), "wda fresh");
        assert_eq!(runner.spawn_lines(), ["wda stale", "wda fresh"]);
    }
}
