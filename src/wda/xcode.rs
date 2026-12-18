//! `XcodebuildProvisioner`: `build-for-testing` once per (WDA version, team,
//! bundle id, Xcode version) and device, then `test-without-building` as a
//! managed child. Xcode reaches iOS 17+ devices through CoreDevice, so no
//! go-ios tunnel is needed.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;

use super::{
    Target, WdaProvisioner, classify, mkdirs, not_configured, path_str, sanitize, secret, support,
};
use crate::config::WdaConfig;
use crate::error::{Result, ToolError, code};
use crate::runner::{Cmd, CommandRunner, run_ok};

pub struct XcodebuildProvisioner {
    cfg: WdaConfig,
    runner: Arc<dyn CommandRunner>,
    /// Derived data directory last used per device (for `invalidate`).
    derived: Mutex<HashMap<String, PathBuf>>,
}

impl XcodebuildProvisioner {
    pub fn new(cfg: WdaConfig, runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            cfg,
            runner,
            derived: Mutex::new(HashMap::new()),
        }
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
        let xcode = Xcode::new(&self.cfg, self.runner.as_ref());
        xcode.check_supports(&target.udid).await?;
        let (cmd, derived) = xcode.prepare(target, Some(signing)).await?;
        self.derived
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(target.udid.clone(), derived);
        Ok(cmd)
    }

    async fn invalidate(&self, target: &Target) -> bool {
        let derived = self
            .derived
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&target.udid);
        derived.is_some_and(|d| invalidate(&d))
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
                "Set ios.wda.team_id to your Apple team ID: the OU of your Apple Development certificate (also in Xcode > \
                 Settings > Accounts), not the ID in parentheses in the certificate's name.",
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

    /// Fails with `xcode_too_old` if the device runs a newer iOS major
    /// version than this Xcode's iOS SDK, before anything is built or
    /// launched (XCTest would otherwise time out "enabling automation mode"
    /// a minute later). Unknown versions pass: the launch decides.
    async fn check_supports(&self, udid: &str) -> Result<()> {
        let devices = support::devicectl_devices(self.runner).await;
        let Some(os) = support::os_version_of(&devices, udid) else {
            return Ok(());
        };
        let Some(sdk) = support::ios_sdk_version(self.runner, &self.cfg.xcodebuild).await else {
            return Ok(());
        };
        if support::supports(&sdk, os) == Some(false) {
            let xcode = self.version().await.unwrap_or_else(|_| "this Xcode".into());
            return Err(support::xcode_too_old(&xcode, &sdk, os, udid));
        }
        Ok(())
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
            // Two checkouts can carry the same (or no) version: key the
            // build on the checkout's path too.
            let path = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.clone());
            return Ok((
                dir.clone(),
                format!("{version}-{}", short_hash(&path_str(&path))),
            ));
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
    /// Returns the launch command and the derived data directory.
    pub async fn prepare(
        &self,
        target: &Target,
        signing: Option<Signing>,
    ) -> Result<(Cmd, PathBuf)> {
        let xcode = self.version().await?;
        let (src, wda_version) = self.source().await?;
        let key = match &signing {
            Some(s) => format!(
                "{wda_version}_{}_{}_{}_{xcode}",
                s.team,
                s.bundle,
                short_hash(&self.cfg.code_sign_identity)
            ),
            None => format!("{wda_version}_unsigned-sim_{xcode}"),
        };
        let derived = self
            .cfg
            .cache()
            .join("derived")
            .join(sanitize(&key))
            .join(sanitize(&target.udid));
        let mut cached = find_xctestrun(&derived);
        if cached.is_some() && signing.is_some() && self.profile_expires_soon(&derived).await {
            tracing::info!(derived = %derived.display(), "WebDriverAgent's provisioning profile expires soon; rebuilding to re-sign it");
            invalidate(&derived);
            cached = None;
        }
        let xctestrun = match cached {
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
        let cmd = Cmd::new(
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
        .env("TEST_RUNNER_USE_PORT", target.port.to_string());
        Ok((cmd, derived))
    }

    /// True if the profile embedded in the cached runner expires within
    /// `renew_profile_days` (or already has). Unknown = false.
    async fn profile_expires_soon(&self, derived: &Path) -> bool {
        let Some(profile) = embedded_profile(derived) else {
            return false;
        };
        let cmd = Cmd::new("security", ["cms", "-D", "-i", &path_str(&profile)]);
        let Ok(out) = run_ok(self.runner, &cmd).await else {
            return false;
        };
        let Some(expires) = plist_date(&out.stdout, "ExpirationDate") else {
            return false;
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default();
        let horizon = iso_utc(now + self.cfg.renew_profile_days * 86_400);
        expires <= horizon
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

/// Drops a cached build so the next `prepare` builds (and signs) again.
/// Returns whether there was one.
fn invalidate(derived: &Path) -> bool {
    std::fs::remove_dir_all(derived.join("Build").join("Products")).is_ok()
}

/// `Build/Products/<config>-iphoneos/WebDriverAgentRunner-Runner.app/embedded.mobileprovision`.
fn embedded_profile(derived: &Path) -> Option<PathBuf> {
    std::fs::read_dir(derived.join("Build").join("Products"))
        .ok()?
        .flatten()
        .map(|e| {
            e.path()
                .join("WebDriverAgentRunner-Runner.app")
                .join("embedded.mobileprovision")
        })
        .find(|p| p.is_file())
}

/// The `<date>` value following `<key>{key}</key>` in an XML plist.
fn plist_date(plist: &str, key: &str) -> Option<String> {
    let rest = &plist[plist.find(&format!("<key>{key}</key>"))?..];
    let start = rest.find("<date>")? + "<date>".len();
    let end = rest[start..].find("</date>")?;
    Some(rest[start..start + end].trim().to_string())
}

/// Unix seconds as `YYYY-MM-DDTHH:MM:SSZ` (the plist date format, which
/// sorts as text).
fn iso_utc(secs: u64) -> String {
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Howard Hinnant's civil_from_days.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// 8 hex digits of FNV-1a: a stable, path-safe cache key part.
fn short_hash(s: &str) -> String {
    let h = s.bytes().fold(0x811c_9dc5_u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
    });
    format!("{h:08x}")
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
            "/00008030-0001",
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
    async fn the_cache_key_covers_checkout_and_identity() {
        let runner = fake_xcode(None);
        let c = cfg();
        let key_dirs = |r: &FakeRunner| -> Vec<String> {
            builds(r)
                .iter()
                .map(|b| {
                    let d = b.split(" -derivedDataPath ").nth(1).unwrap();
                    d.split(' ').next().unwrap().to_string()
                })
                .collect()
        };
        XcodebuildProvisioner::new(c.clone(), Arc::new(runner.clone()))
            .prepare(&device())
            .await
            .unwrap();
        // Same version, different checkout: its own build.
        let other = WdaConfig {
            project_dir: Some(wda_checkout()),
            ..c.clone()
        };
        XcodebuildProvisioner::new(other, Arc::new(runner.clone()))
            .prepare(&device())
            .await
            .unwrap();
        // Different signing identity: its own build.
        let ident = WdaConfig {
            code_sign_identity: "Apple Distribution".into(),
            ..c.clone()
        };
        XcodebuildProvisioner::new(ident, Arc::new(runner.clone()))
            .prepare(&device())
            .await
            .unwrap();
        // Unchanged: reused.
        XcodebuildProvisioner::new(c, Arc::new(runner.clone()))
            .prepare(&device())
            .await
            .unwrap();
        let dirs = key_dirs(&runner);
        assert_eq!(dirs.len(), 3, "{dirs:?}");
        assert!(dirs.iter().all(|d| d.contains("v16.15.3-")
            && d.contains("_TEAM123456_com.example.WebDriverAgentRunner_")
            && d.ends_with("_Xcode-26.3-17C529/00008030-0001")));
        assert_ne!(dirs[0], dirs[1]);
        assert_ne!(dirs[0], dirs[2]);
        assert_eq!(
            short_hash("Apple Development"),
            short_hash("Apple Development")
        );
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

    /// devicectl's JSON with one device.
    fn devicectl_json(udid: &str, os: &str) -> String {
        format!(
            r#"{{"result":{{"devices":[{{"identifier":"ID-1","deviceProperties":{{"osVersionNumber":"{os}"}},"hardwareProperties":{{"udid":"{udid}"}}}}]}}}}"#
        )
    }

    /// A fake Mac: devicectl writes `devices` (fails when `None`), and
    /// `xcodebuild -showsdks -json` prints `sdks` (fails when `None`).
    fn fake_mac(devices: Option<String>, sdks: Option<&'static str>) -> FakeRunner {
        FakeRunner::new(move |c| {
            if c.program == "xcrun" && c.args.first().map(String::as_str) == Some("devicectl") {
                return Ok(match &devices {
                    Some(json) => {
                        std::fs::write(c.args.last().unwrap(), json).unwrap();
                        Output::ok("")
                    }
                    None => Output::fail(1, "xcrun: error: unable to find utility \"devicectl\""),
                });
            }
            if c.args.first().map(String::as_str) == Some("-showsdks") {
                return Ok(match sdks {
                    Some(s) => Output::ok(s),
                    None => Output::fail(64, "xcodebuild: error: invalid option '-json'"),
                });
            }
            xcode_response(c, None)
        })
    }

    /// A fake Mac whose devicectl reports `os` for `00008030-0001`.
    fn mac_with_device(os: &'static str) -> FakeRunner {
        fake_mac(
            Some(devicectl_json("00008030-0001", os)),
            Some(include_str!("fixtures/xcodebuild_showsdks_26_3.json")),
        )
    }

    /// Whenever a version is unknown the pre-check passes and the build
    /// goes ahead (the launch decides): no false `xcode_too_old`.
    #[tokio::test]
    async fn unknown_versions_never_block_the_build() {
        let sdks = Some(include_str!("fixtures/xcodebuild_showsdks_26_3.json"));
        let ios27 = || Some(devicectl_json("00008030-0001", "27.2.1"));
        for (why, runner) in [
            ("devicectl unavailable", fake_mac(None, sdks)),
            (
                "device not listed",
                fake_mac(Some(devicectl_json("OTHER", "27.2.1")), sdks),
            ),
            ("devicectl JSON garbage", fake_mac(Some("{".into()), sdks)),
            (
                "no OS version",
                fake_mac(Some(devicectl_json("00008030-0001", "")), sdks),
            ),
            ("-showsdks failing", fake_mac(ios27(), None)),
            (
                "no iphoneos SDK",
                fake_mac(
                    ios27(),
                    Some(r#"[{"platform":"macosx","sdkVersion":"26.2"}]"#),
                ),
            ),
            ("-showsdks garbage", fake_mac(ios27(), Some("not json"))),
        ] {
            XcodebuildProvisioner::new(cfg(), Arc::new(runner.clone()))
                .prepare(&device())
                .await
                .unwrap_or_else(|e| panic!("{why}: {e:?}"));
            assert_eq!(builds(&runner).len(), 1, "{why}");
        }
    }

    #[tokio::test]
    async fn a_device_newer_than_the_ios_sdk_fails_before_building() {
        let runner = mac_with_device("27.2.1");
        let e = XcodebuildProvisioner::new(cfg(), Arc::new(runner.clone()))
            .prepare(&device())
            .await
            .unwrap_err();
        assert_eq!((e.is_transport(), e.code), (true, code::XCODE_TOO_OLD));
        for want in ["iOS 27.2.1", "Xcode 26.3 (17C529)", "iOS 26.2 SDK"] {
            assert!(e.message.contains(want), "{want}: {}", e.message);
        }
        assert!(
            e.hint
                .unwrap()
                .contains("Install an Xcode that supports iOS 27")
        );
        assert!(builds(&runner).is_empty());

        // A newer minor release of the SDK's major version is fine.
        let runner = mac_with_device("26.5.2");
        XcodebuildProvisioner::new(cfg(), Arc::new(runner.clone()))
            .prepare(&device())
            .await
            .unwrap();
        assert_eq!(builds(&runner).len(), 1);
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

    #[test]
    fn plist_dates_and_iso_time() {
        let plist = "<dict><key>CreationDate</key><date>2026-01-01T00:00:00Z</date>\n<key>ExpirationDate</key>\n<date>2026-12-24T03:44:54Z</date></dict>";
        assert_eq!(
            plist_date(plist, "ExpirationDate").unwrap(),
            "2026-12-24T03:44:54Z"
        );
        assert_eq!(iso_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso_utc(1_798_083_894), "2026-12-24T03:44:54Z");
        assert_eq!(iso_utc(951_782_400), "2000-02-29T00:00:00Z");
    }

    #[tokio::test]
    async fn a_profile_expiring_soon_is_re_signed_before_launch() {
        let expires = Arc::new(Mutex::new(String::from("2999-01-01T00:00:00Z")));
        let e2 = expires.clone();
        let runner = FakeRunner::new(move |c| {
            if c.program == "security" {
                return Ok(Output::ok(format!(
                    "<plist><dict><key>ExpirationDate</key><date>{}</date></dict></plist>",
                    e2.lock().unwrap()
                )));
            }
            let out = xcode_response(c, None);
            if c.args.first().map(String::as_str) == Some("build-for-testing") {
                let i = c.args.iter().position(|a| a == "-derivedDataPath").unwrap();
                let app = Path::new(&c.args[i + 1])
                    .join("Build/Products/Debug-iphoneos/WebDriverAgentRunner-Runner.app");
                std::fs::create_dir_all(&app).unwrap();
                std::fs::write(app.join("embedded.mobileprovision"), "p").unwrap();
            }
            out
        });
        let p = XcodebuildProvisioner::new(cfg(), Arc::new(runner.clone()));
        p.prepare(&device()).await.unwrap();
        p.prepare(&device()).await.unwrap();
        assert_eq!(builds(&runner).len(), 1, "a valid profile is reused");
        *expires.lock().unwrap() = "2001-01-01T00:00:00Z".into();
        p.prepare(&device()).await.unwrap();
        assert_eq!(builds(&runner).len(), 2, "an expiring profile is re-signed");
        // And invalidate() drops the build for the expired-at-launch path.
        assert!(p.invalidate(&device()).await);
        assert!(!p.invalidate(&device()).await);
    }
}
