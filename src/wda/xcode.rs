//! `XcodebuildProvisioner`: `build-for-testing` once per (WDA version, team,
//! bundle id, Xcode version) and device, then `test-without-building` as a
//! managed child. Xcode reaches iOS 17+ devices through CoreDevice, so no
//! go-ios tunnel is needed.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use super::{Target, WdaProvisioner, classify, mkdirs, not_configured, path_str, sanitize, secret};
use crate::config::WdaConfig;
use crate::error::{Result, ToolError, code};
use crate::runner::{Cmd, CommandRunner, run_ok};

pub struct XcodebuildProvisioner {
    cfg: WdaConfig,
    runner: Arc<dyn CommandRunner>,
}

impl XcodebuildProvisioner {
    pub fn new(cfg: WdaConfig, runner: Arc<dyn CommandRunner>) -> Self {
        Self { cfg, runner }
    }
}

#[async_trait]
impl WdaProvisioner for XcodebuildProvisioner {
    fn name(&self) -> &'static str {
        "xcodebuild"
    }

    fn runner(&self) -> &dyn CommandRunner {
        self.runner.as_ref()
    }

    async fn prepare(&self, target: &Target) -> Result<Cmd> {
        if target.simulator {
            return super::sim::prepare(&self.cfg, self.runner.as_ref(), target).await;
        }
        let signing = Signing::from_config(&self.cfg)?;
        Xcode::new(&self.cfg, self.runner.as_ref())
            .prepare(target, Some(signing))
            .await
    }
}

/// Real-device signing settings.
pub(crate) struct Signing {
    team: String,
    bundle: String,
}

impl Signing {
    fn from_config(cfg: &WdaConfig) -> Result<Self> {
        let get = |v: &Option<String>| v.clone().filter(|s| !s.trim().is_empty());
        let team = get(&cfg.team_id).ok_or_else(|| {
            not_configured(
                "ios.wda.team_id is not set",
                "Set ios.wda.team_id to your Apple team ID (the OU of your Apple Development certificate).",
            )
        })?;
        let bundle = get(&cfg.bundle_id).ok_or_else(|| {
            not_configured(
                "ios.wda.bundle_id is not set",
                "Set ios.wda.bundle_id to a bundle id unique to you, e.g. com.<yourname>.WebDriverAgentRunner.",
            )
        })?;
        Ok(Self { team, bundle })
    }
}

/// xcodebuild steps shared by real devices and unsigned simulator builds.
pub(crate) struct Xcode<'a> {
    cfg: &'a WdaConfig,
    runner: &'a dyn CommandRunner,
}

impl<'a> Xcode<'a> {
    pub fn new(cfg: &'a WdaConfig, runner: &'a dyn CommandRunner) -> Self {
        Self { cfg, runner }
    }

    fn build_timeout(&self) -> Duration {
        Duration::from_secs(self.cfg.build_timeout_secs)
    }

    /// "Xcode 26.3 (17C529)".
    async fn version(&self) -> Result<String> {
        let out = run_ok(self.runner, &Cmd::new(&self.cfg.xcodebuild, ["-version"])).await?;
        let mut lines = out.stdout.lines().map(str::trim).filter(|l| !l.is_empty());
        let name = lines.next().unwrap_or("Xcode");
        let build = lines
            .next()
            .map(|b| b.trim_start_matches("Build version").trim())
            .unwrap_or("");
        Ok(format!("{name} ({build})"))
    }

    /// The WebDriverAgent checkout and its version.
    async fn source(&self) -> Result<(PathBuf, String)> {
        if let Some(dir) = &self.cfg.project_dir {
            if !dir.join("WebDriverAgent.xcodeproj").exists() {
                return Err(not_configured(
                    &format!(
                        "ios.wda.project_dir {} has no WebDriverAgent.xcodeproj",
                        dir.display()
                    ),
                    "Point it at a WebDriverAgent checkout, or remove it to download the pinned version.",
                ));
            }
            let version = std::fs::read_to_string(dir.join("package.json"))
                .ok()
                .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
                .and_then(|v| v["version"].as_str().map(|s| format!("v{s}")))
                .unwrap_or_else(|| "custom".into());
            return Ok((dir.clone(), version));
        }
        let version = self.cfg.version.clone();
        let root = self.cfg.cache().join("src");
        let dest = root.join(sanitize(&version));
        if !dest.join("WebDriverAgent.xcodeproj").exists() {
            self.download(&root, &dest, &version).await?;
        }
        Ok((dest, version))
    }

    /// Downloads and unpacks the source tarball into `dest` (via a temp dir
    /// and a rename, so concurrent servers never see a half-written tree).
    async fn download(&self, root: &Path, dest: &Path, version: &str) -> Result<()> {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let tmp = root.join(format!(".tmp-{}-{nonce}", std::process::id()));
        mkdirs(&tmp)?;
        let r = self.download_into(&tmp, dest, version).await;
        let _ = std::fs::remove_dir_all(&tmp);
        r
    }

    async fn download_into(&self, tmp: &Path, dest: &Path, version: &str) -> Result<()> {
        let tarball = path_str(&tmp.join("wda.tar.gz"));
        let url =
            format!("https://github.com/appium/WebDriverAgent/archive/refs/tags/{version}.tar.gz");
        tracing::info!(%url, "downloading WebDriverAgent source");
        run_ok(
            self.runner,
            &Cmd::new("curl", ["-fsSL", "--retry", "3", "-o", &tarball, &url])
                .timeout(self.build_timeout()),
        )
        .await?;
        let want = self.cfg.source_hash();
        if !want.is_empty() {
            let out = run_ok(self.runner, &Cmd::new("shasum", ["-a", "256", &tarball])).await?;
            let got = out.stdout.split_whitespace().next().unwrap_or("");
            if !got.eq_ignore_ascii_case(&want) {
                return Err(ToolError::transport(
                    code::WDA_BUILD_FAILED,
                    format!("SHA-256 mismatch for {url}: got {got}, want {want}"),
                )
                .with_hint("Set ios.wda.source_sha256 to the hash of the version you configured (\"\" skips the check)."));
            }
        }
        run_ok(
            self.runner,
            &Cmd::new("tar", ["-xzf", &tarball, "-C", &path_str(tmp)]),
        )
        .await?;
        let unpacked = std::fs::read_dir(tmp)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.join("WebDriverAgent.xcodeproj").exists())
            .ok_or_else(|| {
                ToolError::transport(
                    code::WDA_BUILD_FAILED,
                    format!("{url} has no WebDriverAgent.xcodeproj"),
                )
            })?;
        if let Err(e) = std::fs::rename(&unpacked, dest)
            && !dest.join("WebDriverAgent.xcodeproj").exists()
        {
            return Err(ToolError::transport(
                code::WDA_BUILD_FAILED,
                format!("moving WebDriverAgent source to {}: {e}", dest.display()),
            ));
        }
        Ok(())
    }

    /// Unlocks the configured keychain (password from the environment, on
    /// stdin) so codesign does not block on a prompt.
    async fn unlock_keychain(&self) -> Result<()> {
        let Some(kc) = &self.cfg.keychain_path else {
            return Ok(());
        };
        let var = &self.cfg.keychain_password_env;
        let pw = secret(var).ok_or_else(|| {
            not_configured(
                &format!("ios.wda.keychain_path is set but ${var} is empty"),
                &format!("Export the keychain password in ${var}."),
            )
        })?;
        let cmd = Cmd::new("security", ["unlock-keychain".to_string(), path_str(kc)])
            .stdin(format!("{pw}\n"))
            .sensitive();
        run_ok(self.runner, &cmd).await.map(drop).map_err(|e| {
            ToolError::transport(
                code::KEYCHAIN_LOCKED,
                format!("unlocking keychain {} failed: {}", kc.display(), e.message),
            )
            .with_hint(format!(
                "Check ${var} holds the password of {}.",
                kc.display()
            ))
        })
    }

    /// Returns the `test-without-building` command, building first unless
    /// this (version, team, bundle id, Xcode, device) is already built.
    pub async fn prepare(&self, target: &Target, signing: Option<Signing>) -> Result<Cmd> {
        let xcode = self.version().await?;
        let (src, wda_version) = self.source().await?;
        let key = match &signing {
            Some(s) => format!("{wda_version}_{}_{}_{xcode}", s.team, s.bundle),
            None => format!("{wda_version}_unsigned-sim_{xcode}"),
        };
        let derived = self
            .cfg
            .cache()
            .join("derived")
            .join(sanitize(&key))
            .join(sanitize(&target.udid));
        let xctestrun = match find_xctestrun(&derived) {
            Some(f) => {
                tracing::info!(xctestrun = %f.display(), "reusing WebDriverAgent build");
                f
            }
            None => {
                if signing.is_some() {
                    self.unlock_keychain().await?;
                }
                self.build(&src, &derived, target, signing.as_ref()).await?;
                find_xctestrun(&derived).ok_or_else(|| {
                    ToolError::transport(
                        code::WDA_BUILD_FAILED,
                        format!(
                            "build-for-testing left no .xctestrun in {}",
                            derived.display()
                        ),
                    )
                })?
            }
        };
        Ok(Cmd::new(
            &self.cfg.xcodebuild,
            [
                "test-without-building".to_string(),
                "-xctestrun".into(),
                path_str(&xctestrun),
                "-destination".into(),
                format!("id={}", target.udid),
            ],
        )
        // xcodebuild passes TEST_RUNNER_<X> to the runner as <X>.
        .env("TEST_RUNNER_USE_PORT", target.port.to_string()))
    }

    async fn build(
        &self,
        src: &Path,
        derived: &Path,
        target: &Target,
        signing: Option<&Signing>,
    ) -> Result<()> {
        mkdirs(derived)?;
        let mut args = vec![
            "build-for-testing".to_string(),
            "-project".into(),
            path_str(&src.join("WebDriverAgent.xcodeproj")),
            "-scheme".into(),
            "WebDriverAgentRunner".into(),
            "-destination".into(),
            format!("id={}", target.udid),
            "-derivedDataPath".into(),
            path_str(derived),
        ];
        match signing {
            Some(s) => {
                args.extend([
                    format!("DEVELOPMENT_TEAM={}", s.team),
                    format!("CODE_SIGN_IDENTITY={}", self.cfg.code_sign_identity),
                    "CODE_SIGN_STYLE=Automatic".into(),
                    format!("PRODUCT_BUNDLE_IDENTIFIER={}", s.bundle),
                ]);
                if self.cfg.allow_provisioning_updates {
                    args.extend([
                        "-allowProvisioningUpdates".into(),
                        "-allowProvisioningDeviceRegistration".into(),
                    ]);
                }
            }
            None => args.push("CODE_SIGNING_ALLOWED=NO".into()),
        }
        let cmd = Cmd::new(&self.cfg.xcodebuild, args).timeout(self.build_timeout());
        tracing::info!(command = %cmd.display(), "building WebDriverAgent (first run for this device takes a few minutes)");
        let out = self.runner.run(&cmd).await?;
        if out.success() {
            return Ok(());
        }
        // A failed build must not look like a cached one next time.
        let _ = std::fs::remove_dir_all(derived.join("Build").join("Products"));
        Err(classify::failure(
            &format!("{}\n{}", out.stdout, out.stderr),
            code::WDA_BUILD_FAILED,
            &format!("`xcodebuild build-for-testing` exited with {}", out.status),
            "See the `error:` lines above.",
        ))
    }
}

fn find_xctestrun(derived: &Path) -> Option<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(derived.join("Build").join("Products"))
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "xctestrun"))
        .collect();
    found.sort();
    found.pop()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::runner::Output;
    use crate::runner::fake::FakeRunner;

    /// A fake xcodebuild whose build writes an .xctestrun into the derived
    /// data path, like the real one (or fails with `build_output`).
    pub(crate) fn xcode_response(c: &Cmd, build_output: Option<&str>) -> Result<Output> {
        if c.args.first().map(String::as_str) == Some("-version") {
            return Ok(Output::ok("Xcode 26.3\nBuild version 17C529\n"));
        }
        if c.args.first().map(String::as_str) == Some("build-for-testing") {
            if let Some(text) = build_output {
                return Ok(Output {
                    status: 65,
                    stdout: text.into(),
                    stderr: String::new(),
                });
            }
            let sdk = if c.args.iter().any(|a| a == "CODE_SIGNING_ALLOWED=NO") {
                "iphonesimulator"
            } else {
                "iphoneos"
            };
            let i = c.args.iter().position(|a| a == "-derivedDataPath").unwrap();
            let products = Path::new(&c.args[i + 1]).join("Build/Products");
            std::fs::create_dir_all(&products).unwrap();
            std::fs::write(
                products.join(format!("WebDriverAgentRunner_{sdk}26.2-arm64.xctestrun")),
                "",
            )
            .unwrap();
        }
        Ok(Output::ok(""))
    }

    pub(crate) fn fake_xcode(build_output: Option<&'static str>) -> FakeRunner {
        FakeRunner::new(move |c| xcode_response(c, build_output))
    }

    pub(crate) fn wda_checkout() -> PathBuf {
        let dir = crate::lease::tests::temp_dir();
        std::fs::create_dir_all(dir.join("WebDriverAgent.xcodeproj")).unwrap();
        std::fs::write(dir.join("package.json"), r#"{"version": "16.15.3"}"#).unwrap();
        dir
    }

    fn cfg() -> WdaConfig {
        WdaConfig {
            project_dir: Some(wda_checkout()),
            cache_dir: Some(crate::lease::tests::temp_dir()),
            team_id: Some("TEAM123456".into()),
            bundle_id: Some("com.example.WebDriverAgentRunner".into()),
            ..Default::default()
        }
    }

    fn device() -> Target {
        Target {
            udid: "00008030-0001".into(),
            simulator: false,
            port: 8100,
        }
    }

    fn builds(r: &FakeRunner) -> Vec<String> {
        r.lines()
            .into_iter()
            .filter(|l| l.contains("build-for-testing"))
            .collect()
    }

    #[tokio::test]
    async fn builds_once_then_reuses_the_xctestrun() {
        let runner = fake_xcode(None);
        let p = XcodebuildProvisioner::new(cfg(), Arc::new(runner.clone()));
        let cmd = p.prepare(&device()).await.unwrap();
        let b = builds(&runner);
        assert_eq!(b.len(), 1);
        for want in [
            "-destination id=00008030-0001",
            "DEVELOPMENT_TEAM=TEAM123456",
            "CODE_SIGN_IDENTITY=Apple Development",
            "PRODUCT_BUNDLE_IDENTIFIER=com.example.WebDriverAgentRunner",
            "v16.15.3_TEAM123456_com.example.WebDriverAgentRunner_Xcode-26.3-17C529/00008030-0001",
        ] {
            assert!(b[0].contains(want), "{want} not in {}", b[0]);
        }
        assert!(!b[0].contains("-allowProvisioningUpdates"));
        assert_eq!(cmd.args[0], "test-without-building");
        assert!(cmd.args[2].ends_with("WebDriverAgentRunner_iphoneos26.2-arm64.xctestrun"));
        assert_eq!(cmd.args[4], "id=00008030-0001");
        assert_eq!(cmd.env, [("TEST_RUNNER_USE_PORT".into(), "8100".into())]);

        // Second session: no rebuild.
        p.prepare(&device()).await.unwrap();
        assert_eq!(builds(&runner).len(), 1);
    }

    #[tokio::test]
    async fn a_new_team_or_bundle_id_rebuilds() {
        let runner = fake_xcode(None);
        let mut c = cfg();
        let p = XcodebuildProvisioner::new(c.clone(), Arc::new(runner.clone()));
        p.prepare(&device()).await.unwrap();
        c.bundle_id = Some("com.other.WebDriverAgentRunner".into());
        let p = XcodebuildProvisioner::new(c, Arc::new(runner.clone()));
        p.prepare(&device()).await.unwrap();
        assert_eq!(builds(&runner).len(), 2);
    }

    #[tokio::test]
    async fn provisioning_updates_only_when_allowed() {
        let runner = fake_xcode(None);
        let c = WdaConfig {
            allow_provisioning_updates: true,
            ..cfg()
        };
        XcodebuildProvisioner::new(c, Arc::new(runner.clone()))
            .prepare(&device())
            .await
            .unwrap();
        let b = &builds(&runner)[0];
        assert!(b.contains("-allowProvisioningUpdates -allowProvisioningDeviceRegistration"));
    }

    #[tokio::test]
    async fn missing_team_or_bundle_is_a_config_error() {
        let c = WdaConfig {
            team_id: None,
            ..cfg()
        };
        let e = XcodebuildProvisioner::new(c, Arc::new(fake_xcode(None)))
            .prepare(&device())
            .await
            .unwrap_err();
        assert_eq!((e.is_transport(), e.code), (true, code::WDA_NOT_CONFIGURED));
    }

    #[tokio::test]
    async fn build_failures_are_classified_and_not_cached() {
        let runner = fake_xcode(Some(include_str!("fixtures/xcodebuild_no_account.txt")));
        let p = XcodebuildProvisioner::new(cfg(), Arc::new(runner.clone()));
        let e = p.prepare(&device()).await.unwrap_err();
        assert_eq!(e.code, code::SIGNING_IDENTITY_MISSING);
        assert!(e.message.contains("No Account for Team"), "{}", e.message);
        p.prepare(&device()).await.unwrap_err();
        assert_eq!(builds(&runner).len(), 2);

        let runner = fake_xcode(Some("error: something new\n** TEST BUILD FAILED **"));
        let e = XcodebuildProvisioner::new(cfg(), Arc::new(runner))
            .prepare(&device())
            .await
            .unwrap_err();
        assert_eq!(e.code, code::WDA_BUILD_FAILED);
        assert!(e.message.contains("something new"));
    }

    #[tokio::test]
    async fn keychain_is_unlocked_over_stdin_before_building() {
        // SAFETY: test-only env var with a unique name.
        unsafe { std::env::set_var("AAT_TEST_KC_PW_1", "s3cret-kc") };
        let runner = fake_xcode(None);
        let c = WdaConfig {
            keychain_path: Some("/tmp/ci.keychain-db".into()),
            keychain_password_env: "AAT_TEST_KC_PW_1".into(),
            ..cfg()
        };
        XcodebuildProvisioner::new(c, Arc::new(runner.clone()))
            .prepare(&device())
            .await
            .unwrap();
        let runs = runner.runs.lock().unwrap().clone();
        let unlock = runs.iter().find(|c| c.program == "security").unwrap();
        assert_eq!(unlock.args, ["unlock-keychain", "/tmp/ci.keychain-db"]);
        assert_eq!(unlock.stdin.as_deref(), Some("s3cret-kc\n"));
        assert!(!format!("{unlock:?}").contains("s3cret"));
        assert!(
            runs.iter()
                .all(|c| !c.args.iter().any(|a| a.contains("s3cret")))
        );
        let pos = |p: &str| runs.iter().position(|c| c.args.iter().any(|a| a == p));
        assert!(pos("unlock-keychain") < pos("build-for-testing"));

        let c = WdaConfig {
            keychain_path: Some("/tmp/ci.keychain-db".into()),
            keychain_password_env: "AAT_TEST_KC_PW_UNSET".into(),
            ..cfg()
        };
        let e = XcodebuildProvisioner::new(c, Arc::new(fake_xcode(None)))
            .prepare(&device())
            .await
            .unwrap_err();
        assert_eq!(e.code, code::WDA_NOT_CONFIGURED);
    }

    #[tokio::test]
    async fn downloads_and_verifies_the_pinned_source_once() {
        let runner = FakeRunner::new(|c| {
            match c.program.as_str() {
                "shasum" => {
                    return Ok(Output::ok(format!(
                        "{}  {}\n",
                        crate::config::WDA_SOURCE_SHA256,
                        c.args[2]
                    )));
                }
                "tar" => {
                    let dir = Path::new(&c.args[3]).join("WebDriverAgent-16.15.3");
                    std::fs::create_dir_all(dir.join("WebDriverAgent.xcodeproj")).unwrap();
                }
                _ => {}
            }
            xcode_response(c, None)
        });
        let c = WdaConfig {
            project_dir: None,
            ..cfg()
        };
        let cache = c.cache();
        let p = XcodebuildProvisioner::new(c, Arc::new(runner.clone()));
        p.prepare(&device()).await.unwrap();
        p.prepare(&device()).await.unwrap();
        let curls: Vec<_> = runner
            .lines()
            .into_iter()
            .filter(|l| l.starts_with("curl"))
            .collect();
        assert_eq!(curls.len(), 1);
        assert!(curls[0].ends_with("/archive/refs/tags/v16.15.3.tar.gz"));
        assert!(cache.join("src/v16.15.3/WebDriverAgent.xcodeproj").exists());

        // A bad hash fails and leaves nothing behind.
        let runner = FakeRunner::new(|c| {
            Ok(if c.program == "shasum" {
                Output::ok("deadbeef  x\n")
            } else {
                Output::ok("Xcode 26.3\nBuild version 17C529\n")
            })
        });
        let c = WdaConfig {
            project_dir: None,
            ..cfg()
        };
        let cache = c.cache();
        let e = XcodebuildProvisioner::new(c, Arc::new(runner))
            .prepare(&device())
            .await
            .unwrap_err();
        assert!(e.message.contains("SHA-256 mismatch"), "{}", e.message);
        assert_eq!(std::fs::read_dir(cache.join("src")).unwrap().count(), 0);
    }
}
