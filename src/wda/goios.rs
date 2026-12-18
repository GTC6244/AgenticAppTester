//! `GoIosProvisioner`: signs and installs WDA with `ios ui install` (a P12
//! and a `.mobileprovision`), then runs it with `ios runwda`. Works without
//! Xcode (Linux, Windows). iOS 17+ needs the go-ios tunnel agent, which needs
//! root, so it is checked, never started.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use super::{Target, WdaProvisioner, classify, not_configured, path_str, secret};
use crate::config::WdaConfig;
use crate::error::{Result, ToolError, code, redact};
use crate::runner::{Cmd, CommandRunner, run_ok};

pub struct GoIosProvisioner {
    cfg: WdaConfig,
    runner: Arc<dyn CommandRunner>,
}

impl GoIosProvisioner {
    pub fn new(cfg: WdaConfig, runner: Arc<dyn CommandRunner>) -> Self {
        Self { cfg, runner }
    }

    fn ios(&self, args: impl IntoIterator<Item = String>) -> Cmd {
        Cmd::new(&self.cfg.go_ios, args)
    }

    /// `ProductVersion` from `ios info`, e.g. "17.4.1".
    async fn ios_version(&self, udid: &str) -> Result<Option<String>> {
        let out = self
            .runner
            .run(&self.ios(["info".into(), format!("--udid={udid}")]))
            .await?;
        if !out.success() {
            return Err(classify::failure(
                &format!("{}\n{}", out.stdout, out.stderr),
                code::COMMAND_FAILED,
                &format!("`{} info` failed for {udid}", self.cfg.go_ios),
                "Check the device is connected, unlocked and paired (`ios list`).",
            ));
        }
        Ok(out.stdout.lines().find_map(|l| {
            serde_json::from_str::<serde_json::Value>(l)
                .ok()?
                .get("ProductVersion")?
                .as_str()
                .map(String::from)
        }))
    }

    /// iOS 17+ runs XCTest over a RemoteXPC tunnel; the go-ios agent must
    /// have one for this device.
    async fn check_tunnel(&self, udid: &str, version: &str) -> Result<()> {
        let out = self
            .runner
            .run(&self.ios(["tunnel".into(), "ls".into()]))
            .await?;
        if out.success() && out.stdout.contains(udid) {
            return Ok(());
        }
        let ios = &self.cfg.go_ios;
        Err(ToolError::transport(
            code::TUNNEL_MISSING,
            format!(
                "device {udid} runs iOS {version}, which needs a RemoteXPC tunnel to start WebDriverAgent, and the \
                 go-ios tunnel agent has none for it"
            ),
        )
        .with_hint(format!(
            "One-time setup: run `sudo {ios} tunnel start --udid={udid}` as a service that stays up (launchd on \
             macOS, systemd on Linux; see the README), or use ios.wda.provisioner = \"xcodebuild\" on macOS, which \
             needs no tunnel. This server never runs sudo itself."
        )))
    }

    async fn installed(&self, udid: &str, bundle: &str) -> Result<bool> {
        let out = run_ok(
            self.runner.as_ref(),
            &self.ios(["apps".into(), format!("--udid={udid}")]),
        )
        .await?;
        Ok(out.stdout.contains(&format!("\"{bundle}\"")))
    }

    async fn install(&self, udid: &str, bundle: &str) -> Result<()> {
        let missing = |what: &str, key: &str| {
            not_configured(
                &format!("WebDriverAgent is not installed on {udid} and ios.wda.{key} is not set"),
                &format!(
                    "go-ios signs WDA with a P12 certificate and a .mobileprovision: set ios.wda.p12_path and \
                     ios.wda.mobileprovision_path (the {what}), and put the P12 password in ${}.",
                    self.cfg.p12_password_env
                ),
            )
        };
        let p12 = self
            .cfg
            .p12_path
            .as_ref()
            .ok_or_else(|| missing("certificate", "p12_path"))?;
        let profile = self
            .cfg
            .mobileprovision_path
            .as_ref()
            .ok_or_else(|| missing("profile", "mobileprovision_path"))?;
        let mut args = vec![
            "ui".to_string(),
            "install".into(),
            "wda".into(),
            format!("--p12file={}", path_str(p12)),
            format!("--profile={}", path_str(profile)),
            format!("--bundleid={bundle}"),
            format!("--udid={udid}"),
        ];
        if let Some(p) = &self.cfg.wda_path {
            args.push(format!("--path={}", path_str(p)));
        }
        let mut cmd = self
            .ios(args)
            .timeout(Duration::from_secs(self.cfg.build_timeout_secs));
        // go-ios reads P12_PASSWORD itself, so the password is never in argv.
        let pw = secret(&self.cfg.p12_password_env);
        if let Some(pw) = &pw {
            cmd = cmd.env("P12_PASSWORD", pw.clone());
        }
        tracing::info!(command = %cmd.display(), "signing and installing WebDriverAgent");
        let out = self.runner.run(&cmd).await?;
        if out.success() {
            return Ok(());
        }
        let text = redact(
            &format!("{}\n{}", out.stdout, out.stderr),
            pw.as_deref().unwrap_or(""),
        );
        Err(classify::failure(
            &text,
            code::WDA_INSTALL_FAILED,
            &format!("`{}` exited with {}", cmd.display(), out.status),
            "Check the P12 matches the profile's certificate, the profile covers the bundle id and this device, \
             and the P12 password env var is set.",
        ))
    }
}

#[async_trait]
impl WdaProvisioner for GoIosProvisioner {
    fn name(&self) -> &'static str {
        "go-ios"
    }

    fn runner(&self) -> &dyn CommandRunner {
        self.runner.as_ref()
    }

    async fn prepare(&self, target: &Target) -> Result<Cmd> {
        if target.simulator {
            return super::sim::prepare(&self.cfg, self.runner.as_ref(), target).await;
        }
        let base = self
            .cfg
            .bundle_id
            .clone()
            .filter(|b| !b.trim().is_empty())
            .ok_or_else(|| {
                not_configured(
                    "ios.wda.bundle_id is not set",
                    "Set ios.wda.bundle_id to the bundle id your provisioning profile covers, e.g. \
                     com.<yourname>.WebDriverAgentRunner (the runner app is <bundle_id>.xctrunner).",
                )
            })?;
        let bundle = format!("{base}.xctrunner");
        let udid = &target.udid;
        if let Some(v) = self.ios_version(udid).await?
            && v.split('.').next().and_then(|m| m.parse::<u32>().ok()) >= Some(17)
        {
            self.check_tunnel(udid, &v).await?;
        }
        if self.installed(udid, &bundle).await? {
            tracing::info!(%bundle, "reusing installed WebDriverAgent");
        } else {
            self.install(udid, &bundle).await?;
        }
        Ok(self.ios([
            "runwda".into(),
            format!("--bundleid={bundle}"),
            format!("--testrunnerbundleid={bundle}"),
            "--xctestconfig=WebDriverAgentRunner.xctest".into(),
            format!("--env=USE_PORT={}", target.port),
            format!("--udid={udid}"),
        ]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::Output;
    use crate::runner::fake::FakeRunner;
    use std::sync::Mutex;

    const UDID: &str = "00008030-0000AAAABBBBCCCC";
    const RUNNER_ID: &str = "com.example.WebDriverAgentRunner.xctrunner";

    struct Device {
        version: &'static str,
        tunnel: bool,
        installed: Mutex<bool>,
        install_output: Option<&'static str>,
    }

    fn fake(dev: Device) -> FakeRunner {
        let dev = Arc::new(dev);
        FakeRunner::new(move |c| {
            let warn = r#"{"level":"WARN","msg":"go-ios agent is not running."}"#;
            Ok(match c.args.first().map(String::as_str) {
                Some("info") => Output {
                    status: 0,
                    stdout: format!(
                        r#"{{"DeviceClass":"iPhone","ProductVersion":"{}"}}"#,
                        dev.version
                    ),
                    stderr: warn.into(),
                },
                Some("tunnel") if dev.tunnel => Output::ok(format!(
                    r#"[{{"address":"fd00::1","rsdPort":5000,"udid":"{UDID}","userspaceTun":false}}]"#
                )),
                Some("tunnel") => Output {
                    status: 0,
                    stdout: String::new(),
                    stderr: include_str!("fixtures/goios_tunnel_ls_no_agent.txt").into(),
                },
                Some("apps") if *dev.installed.lock().unwrap() => {
                    Output::ok(format!(r#"[{{"CFBundleIdentifier":"{RUNNER_ID}"}}]"#))
                }
                Some("apps") => Output::ok(r#"[{"CFBundleIdentifier":"com.other.app"}]"#),
                Some("ui") => match dev.install_output {
                    Some(text) => Output::fail(1, text),
                    None => {
                        *dev.installed.lock().unwrap() = true;
                        Output::ok("")
                    }
                },
                _ => Output::ok(""),
            })
        })
    }

    fn device(version: &'static str, tunnel: bool, installed: bool) -> Device {
        Device {
            version,
            tunnel,
            installed: Mutex::new(installed),
            install_output: None,
        }
    }

    fn cfg() -> WdaConfig {
        WdaConfig {
            provisioner: crate::config::WdaBackend::GoIos,
            bundle_id: Some("com.example.WebDriverAgentRunner".into()),
            p12_path: Some("/certs/dev.p12".into()),
            mobileprovision_path: Some("/certs/wda.mobileprovision".into()),
            p12_password_env: "AAT_TEST_P12_PW_1".into(),
            ..Default::default()
        }
    }

    fn target() -> Target {
        Target {
            udid: UDID.into(),
            simulator: false,
            port: 8100,
        }
    }

    #[tokio::test]
    async fn ios17_without_tunnel_names_the_exact_command() {
        let runner = fake(device("27.2.1", false, true));
        let e = GoIosProvisioner::new(cfg(), Arc::new(runner.clone()))
            .prepare(&target())
            .await
            .unwrap_err();
        assert_eq!((e.is_transport(), e.code), (true, code::TUNNEL_MISSING));
        assert!(
            e.hint
                .unwrap()
                .contains(&format!("`sudo ios tunnel start --udid={UDID}`"))
        );
        // Nothing past the check ran, and sudo never does.
        assert!(
            runner
                .lines()
                .iter()
                .all(|l| !l.contains("runwda") && !l.contains("sudo"))
        );
    }

    #[tokio::test]
    async fn older_ios_needs_no_tunnel() {
        let runner = fake(device("16.7.2", false, true));
        GoIosProvisioner::new(cfg(), Arc::new(runner.clone()))
            .prepare(&target())
            .await
            .unwrap();
        assert!(runner.lines().iter().all(|l| !l.contains("tunnel")));
    }

    #[tokio::test]
    async fn installs_once_with_the_password_in_env_then_runs_wda() {
        // SAFETY: test-only env var with a unique name.
        unsafe { std::env::set_var("AAT_TEST_P12_PW_1", "p12-s3cret") };
        let runner = fake(device("27.2.1", true, false));
        let p = GoIosProvisioner::new(cfg(), Arc::new(runner.clone()));
        let cmd = p.prepare(&target()).await.unwrap();
        assert_eq!(
            cmd.display(),
            format!(
                "ios runwda --bundleid={RUNNER_ID} --testrunnerbundleid={RUNNER_ID} \
                 --xctestconfig=WebDriverAgentRunner.xctest --env=USE_PORT=8100 --udid={UDID}"
            )
        );
        let runs = runner.runs.lock().unwrap().clone();
        let install = runs.iter().find(|c| c.args[0] == "ui").unwrap();
        assert_eq!(
            install.display(),
            format!(
                "ios ui install wda --p12file=/certs/dev.p12 --profile=/certs/wda.mobileprovision \
                 --bundleid={RUNNER_ID} --udid={UDID}"
            )
        );
        assert_eq!(install.env, [("P12_PASSWORD".into(), "p12-s3cret".into())]);
        assert!(!format!("{install:?}").contains("p12-s3cret"));

        p.prepare(&target()).await.unwrap();
        assert_eq!(
            runner
                .lines()
                .iter()
                .filter(|l| l.starts_with("ios ui"))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn install_failures_are_classified_and_redacted() {
        // SAFETY: test-only env var with a unique name.
        unsafe { std::env::set_var("AAT_TEST_P12_PW_2", "pw-xyz") };
        let mut dev = device("27.2.1", true, false);
        dev.install_output = Some(include_str!("fixtures/goios_untrusted_developer.txt"));
        let c = WdaConfig {
            p12_password_env: "AAT_TEST_P12_PW_2".into(),
            ..cfg()
        };
        let e = GoIosProvisioner::new(c, Arc::new(fake(dev)))
            .prepare(&target())
            .await
            .unwrap_err();
        assert_eq!(e.code, code::DEVELOPER_CERT_NOT_TRUSTED);

        let mut dev = device("27.2.1", true, false);
        dev.install_output = Some("pkcs12: decryption password incorrect (tried pw-xyz)");
        let c = WdaConfig {
            p12_password_env: "AAT_TEST_P12_PW_2".into(),
            ..cfg()
        };
        let e = GoIosProvisioner::new(c, Arc::new(fake(dev)))
            .prepare(&target())
            .await
            .unwrap_err();
        assert_eq!(e.code, code::SIGNING_IDENTITY_MISSING);
        assert!(!e.message.contains("pw-xyz"), "{}", e.message);
    }

    #[tokio::test]
    async fn missing_signing_files_are_config_errors() {
        let c = WdaConfig {
            p12_path: None,
            ..cfg()
        };
        let e = GoIosProvisioner::new(c, Arc::new(fake(device("27.2.1", true, false))))
            .prepare(&target())
            .await
            .unwrap_err();
        assert_eq!(e.code, code::WDA_NOT_CONFIGURED);
        assert!(e.message.contains("p12_path"));
    }
}
