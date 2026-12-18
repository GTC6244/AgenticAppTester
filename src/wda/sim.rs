//! Simulators need no signing: install the prebuilt `Build-Sim` zip with
//! `simctl` (when `ios.wda.sim_prebuilt_zip` is set), else build WDA with
//! `CODE_SIGNING_ALLOWED=NO`. Either way WDA listens on `target.port` on the
//! host, so several simulators can run side by side.

use std::path::Path;

use super::xcode::Xcode;
use super::{Target, mkdirs, not_configured, path_str, sanitize};
use crate::config::WdaConfig;
use crate::error::{Result, ToolError, code};
use crate::runner::{Cmd, CommandRunner, run_ok};

/// Bundle id of the prebuilt simulator runner from the WDA releases.
pub const PREBUILT_BUNDLE_ID: &str = "com.facebook.WebDriverAgentRunner.xctrunner";
const APP: &str = "WebDriverAgentRunner-Runner.app";

pub async fn prepare(cfg: &WdaConfig, runner: &dyn CommandRunner, target: &Target) -> Result<Cmd> {
    match &cfg.sim_prebuilt_zip {
        Some(zip) => prebuilt(cfg, runner, target, zip).await,
        None => Ok(Xcode::new(cfg, runner).prepare(target, None).await?.0),
    }
}

/// Terminates the simulator runner (prebuilt and unsigned builds share the
/// bundle id).
pub fn stop_command(target: &Target) -> Cmd {
    Cmd::new(
        "xcrun",
        ["simctl", "terminate", &target.udid, PREBUILT_BUNDLE_ID],
    )
}

async fn prebuilt(
    cfg: &WdaConfig,
    runner: &dyn CommandRunner,
    target: &Target,
    zip: &Path,
) -> Result<Cmd> {
    if !zip.is_file() {
        return Err(not_configured(
            &format!("ios.wda.sim_prebuilt_zip {} does not exist", zip.display()),
            "Download WebDriverAgentRunner-Build-Sim-<arch>.zip from the WebDriverAgent releases, or remove the \
             setting to build WDA from source.",
        ));
    }
    let name = zip
        .file_stem()
        .map(|s| sanitize(&s.to_string_lossy()))
        .unwrap_or_else(|| "prebuilt".into());
    let root = cfg.cache().join("sim-prebuilt");
    let dir = root.join(&name);
    let app = dir.join(APP);
    if !app.exists() {
        let tmp = root.join(format!(".tmp-{}-{name}", std::process::id()));
        mkdirs(&tmp)?;
        let r = run_ok(
            runner,
            &Cmd::new("unzip", ["-q", "-o", &path_str(zip), "-d", &path_str(&tmp)]),
        )
        .await;
        if r.is_ok() && tmp.join(APP).exists() {
            let _ = std::fs::rename(&tmp, &dir);
        }
        let _ = std::fs::remove_dir_all(&tmp);
        r?;
        if !app.exists() {
            return Err(ToolError::transport(
                code::WDA_INSTALL_FAILED,
                format!("{} does not contain {APP}", zip.display()),
            ));
        }
    }
    let installed = runner
        .run(&Cmd::new(
            "xcrun",
            [
                "simctl",
                "get_app_container",
                &target.udid,
                PREBUILT_BUNDLE_ID,
            ],
        ))
        .await?
        .success();
    if !installed {
        run_ok(
            runner,
            &Cmd::new(
                "xcrun",
                ["simctl", "install", &target.udid, &path_str(&app)],
            ),
        )
        .await?;
    }
    // `--console` keeps simctl attached, so WDA is a managed child whose
    // output lands in the ring buffer; SIMCTL_CHILD_X reaches WDA as X.
    Ok(Cmd::new(
        "xcrun",
        [
            "simctl",
            "launch",
            "--console",
            "--terminate-running-process",
            &target.udid,
            PREBUILT_BUNDLE_ID,
        ],
    )
    .env("SIMCTL_CHILD_USE_PORT", target.port.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::Output;
    use crate::runner::fake::FakeRunner;
    use crate::wda::xcode::tests::xcode_response;
    use crate::wda::{WdaProvisioner, XcodebuildProvisioner};
    use std::sync::Arc;

    fn sim(port: u16) -> Target {
        Target {
            udid: "SIM-1".into(),
            simulator: true,
            port,
        }
    }

    #[tokio::test]
    async fn unsigned_build_needs_no_signing_config() {
        let runner = FakeRunner::new(|c| xcode_response(c, None));
        let cfg = WdaConfig {
            project_dir: Some(crate::wda::xcode::tests::wda_checkout()),
            cache_dir: Some(crate::lease::tests::temp_dir()),
            ..Default::default()
        };
        assert!(cfg.team_id.is_none());
        let p = XcodebuildProvisioner::new(cfg, Arc::new(runner.clone()));
        let cmd = p.prepare(&sim(8123)).await.unwrap();
        let lines = runner.lines();
        let build = lines
            .iter()
            .find(|l| l.contains("build-for-testing"))
            .unwrap();
        assert!(build.contains("CODE_SIGNING_ALLOWED=NO"), "{build}");
        // Simulators skip the Xcode/iOS version pre-check entirely.
        assert!(
            lines
                .iter()
                .all(|l| !l.contains("devicectl") && !l.contains("-showsdks")),
            "{lines:?}"
        );
        assert!(!build.contains("DEVELOPMENT_TEAM"));
        assert!(cmd.args[2].contains("iphonesimulator"));
        assert_eq!(cmd.env, [("TEST_RUNNER_USE_PORT".into(), "8123".into())]);
        p.prepare(&sim(8123)).await.unwrap();
        assert_eq!(
            runner
                .lines()
                .iter()
                .filter(|l| l.contains("build-for-testing"))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn prebuilt_zip_is_unpacked_once_installed_and_launched() {
        let installed = Arc::new(std::sync::Mutex::new(false));
        let inst = installed.clone();
        let runner = FakeRunner::new(move |c| {
            let a: Vec<&str> = c.args.iter().map(String::as_str).collect();
            match (c.program.as_str(), a.as_slice()) {
                ("unzip", [.., "-d", dir]) => {
                    std::fs::create_dir_all(Path::new(dir).join(APP)).unwrap();
                }
                ("xcrun", ["simctl", "get_app_container", ..]) if !*inst.lock().unwrap() => {
                    return Ok(Output::fail(2, "No such file"));
                }
                ("xcrun", ["simctl", "install", ..]) => *inst.lock().unwrap() = true,
                _ => {}
            }
            Ok(Output::ok(""))
        });
        let zip = crate::lease::tests::temp_dir().join("WebDriverAgentRunner-Build-Sim-arm64.zip");
        std::fs::write(&zip, "zip").unwrap();
        let cfg = WdaConfig {
            sim_prebuilt_zip: Some(zip),
            cache_dir: Some(crate::lease::tests::temp_dir()),
            ..Default::default()
        };
        let cmd = prepare(&cfg, &runner, &sim(8101)).await.unwrap();
        assert_eq!(
            cmd.display(),
            "xcrun simctl launch --console --terminate-running-process SIM-1 \
             com.facebook.WebDriverAgentRunner.xctrunner"
        );
        assert_eq!(cmd.env, [("SIMCTL_CHILD_USE_PORT".into(), "8101".into())]);
        prepare(&cfg, &runner, &sim(8101)).await.unwrap();
        let lines = runner.lines();
        assert_eq!(lines.iter().filter(|l| l.starts_with("unzip")).count(), 1);
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.contains("simctl install"))
                .count(),
            1
        );
        assert!(lines.iter().all(|l| !l.contains("xcodebuild")));
    }
}
