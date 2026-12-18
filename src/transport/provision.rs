//! Provisioning of the UiA2 helper: the two upstream APKs
//! (`io.appium.uiautomator2.server` and its `.test` instrumentation package).
//!
//! - **Pin.** The version and both SHA-256 hashes come from `uia2_pin.env`
//!   (also sourced by `ci/fetch-pinned.sh`), overridable in the config.
//! - **Fetch.** Both release assets are downloaded once into a per-version
//!   cache directory and verified; a hash mismatch is refused. Local APK
//!   paths in the config (offline mode) skip the download.
//! - **Install policy.** The installed server `versionName` (from `dumpsys`)
//!   and the presence of the test package are checked. If either package is
//!   missing or the version is not the pinned one, both are uninstalled and
//!   reinstalled with `adb install -r -t`, because the two must come from the
//!   same release (same signing key). The pinned version installed is a no-op.
//! - **Install prompts.** Before installing, a locked device is unlocked
//!   with its configured PIN (else just woken), and while each `adb install`
//!   runs, the OEM confirmation dialog for that helper package is accepted
//!   (see `install_prompt`; `android.auto_accept_install_prompts`).
//! - **Failures.** `INSTALL_FAILED_*` results are `transport` errors with
//!   remediation text (OEM "Install via USB", Play Protect, signatures, …).

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::config::AndroidConfig;
use crate::error::{Result, ToolError, code};
use crate::unlock::adb::AdbPinUnlocker;
use crate::unlock::{Pin, PinUnlocker};

use super::adb::{Adb, UIA2_SERVER_PKG, UIA2_TEST_PKG};
use super::install_prompt;

/// Where the UiA2 helper releases are published (upstream project:
/// appium-uiautomator2-server).
pub const DEFAULT_RELEASE_URL: &str =
    "https://github.com/appium/appium-uiautomator2-server/releases/download";

/// Name of the test (instrumentation) APK asset. It carries no version, so it
/// is always taken from the same release tag as the server APK.
pub const TEST_ASSET: &str = "appium-uiautomator2-server-debug-androidTest.apk";

const PIN_FILE: &str = include_str!("uia2_pin.env");

/// A UiA2 helper release: version plus the SHA-256 of both APKs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperPin {
    pub version: String,
    pub server_sha256: String,
    pub test_sha256: String,
}

impl HelperPin {
    /// The pin compiled into this build (`uia2_pin.env`).
    pub fn builtin() -> Self {
        parse_pin(PIN_FILE).expect("src/transport/uia2_pin.env is malformed")
    }

    /// The builtin pin with the config's overrides applied. Overriding the
    /// version requires both hashes for that release.
    pub fn from_config(cfg: &AndroidConfig) -> Result<Self> {
        let mut pin = Self::builtin();
        if let Some(v) = &cfg.helper_version {
            let v = v.trim().trim_start_matches('v').to_string();
            // It becomes a URL segment and a cache directory name.
            if v.is_empty()
                || v.starts_with('.')
                || !v
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
            {
                return Err(ToolError::transport(
                    code::HELPER_CONFIG_INVALID,
                    format!("android.helper_version = {v:?} is not a release version"),
                )
                .with_hint("Use the release version without the leading \"v\", e.g. \"10.6.6\"."));
            }
            if v != pin.version
                && (cfg.helper_server_sha256.is_none() || cfg.helper_test_sha256.is_none())
            {
                return Err(ToolError::transport(
                    code::HELPER_CONFIG_INVALID,
                    format!(
                        "android.helper_version = {v:?} is set without the SHA-256 hashes of that release"
                    ),
                )
                .with_hint(
                    "Also set android.helper_server_sha256 and android.helper_test_sha256 \
                     (`ci/fetch-pinned.sh uia2-hashes` prints them), or remove helper_version \
                     to use the pinned version.",
                ));
            }
            pin.version = v;
        }
        if let Some(h) = &cfg.helper_server_sha256 {
            pin.server_sha256 = sha256_setting("helper_server_sha256", h)?;
        }
        if let Some(h) = &cfg.helper_test_sha256 {
            pin.test_sha256 = sha256_setting("helper_test_sha256", h)?;
        }
        Ok(pin)
    }

    /// Release asset name of the server APK.
    pub fn server_asset(&self) -> String {
        format!("appium-uiautomator2-server-v{}.apk", self.version)
    }
}

/// A configured SHA-256: 64 hex digits (any case), returned lowercased.
fn sha256_setting(key: &str, value: &str) -> Result<String> {
    let v = value.trim().to_ascii_lowercase();
    if v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(v);
    }
    Err(ToolError::transport(
        code::HELPER_CONFIG_INVALID,
        format!("android.{key} = {value:?} is not a SHA-256 (64 hex digits)"),
    )
    .with_hint("Copy the hash exactly as `ci/fetch-pinned.sh uia2-hashes` prints it."))
}

fn parse_pin(text: &str) -> Option<HelperPin> {
    let get = |key: &str| {
        text.lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .find_map(|l| l.trim().strip_prefix(key)?.strip_prefix('='))
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    Some(HelperPin {
        version: get("UIA2_VERSION")?,
        server_sha256: get("UIA2_SERVER_SHA256")?,
        test_sha256: get("UIA2_TEST_SHA256")?,
    })
}

/// `$XDG_CACHE_HOME/agentic-app-tester/uia2`, else
/// `~/.cache/agentic-app-tester/uia2`. `None` without either variable: there
/// is deliberately no fallback to the shared temp directory, where another
/// local user could swap an APK between the hash check and the install.
pub fn default_cache_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".cache"))
        })?;
    Some(base.join("agentic-app-tester").join("uia2"))
}

/// Largest APK accepted from a download (the real ones are a few MB).
pub const MAX_APK_BYTES: u64 = 64 * 1024 * 1024;

/// Temporary files older than this in the cache are leftovers of a crashed
/// download and are removed.
const STALE_PART_AGE: Duration = Duration::from_secs(3600);

pub fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// What is installed on a device.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct InstalledHelper {
    /// `versionName` of the server package; `None` when it is not installed.
    pub server_version: Option<String>,
    pub test_installed: bool,
}

/// Parses `dumpsys package io.appium.uiautomator2.server`: `None` when the
/// package is not installed, else its `versionName` (possibly empty).
pub fn parse_version_name(dumpsys: &str, pkg: &str) -> Option<String> {
    let marker = format!("Package [{pkg}]");
    let mut lines = dumpsys.lines().skip_while(|l| !l.contains(&marker));
    lines.next()?;
    Some(
        lines
            .find_map(|l| l.trim().strip_prefix("versionName="))
            .unwrap_or("")
            .trim()
            .to_string(),
    )
}

pub async fn installed(adb: &Adb, serial: &str) -> Result<InstalledHelper> {
    let out = adb
        .shell(serial, ["dumpsys", "package", UIA2_SERVER_PKG])
        .await?;
    Ok(InstalledHelper {
        server_version: parse_version_name(&out.stdout, UIA2_SERVER_PKG),
        test_installed: adb.is_package_installed(serial, UIA2_TEST_PKG).await?,
    })
}

/// Installed vs pinned helper version of one device (for `list_devices`).
pub async fn status(adb: &Adb, cfg: &AndroidConfig, serial: &str) -> Value {
    let pinned = HelperPin::from_config(cfg).map(|p| p.version);
    match installed(adb, serial).await {
        Ok(i) => {
            let up_to_date = match &pinned {
                Ok(p) => i.test_installed && i.server_version.as_deref() == Some(p.as_str()),
                Err(_) => false,
            };
            let mut v = json!({
                "installed": i.server_version,
                "test_installed": i.test_installed,
                "up_to_date": up_to_date,
            });
            match pinned {
                Ok(p) => v["pinned"] = json!(p),
                Err(e) => v["pinned_error"] = json!(e),
            }
            if cfg.server_apk.is_some() && cfg.test_apk.is_some() {
                v["local_apks"] = json!(true);
            }
            v
        }
        Err(e) => json!({"error": e}),
    }
}

/// What `ensure` did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Outcome {
    /// `false`: the right version was already installed.
    pub installed: bool,
    /// Server version now on the device.
    pub version: Option<String>,
}

/// Local APK pair plus the version they are known to be (when their hashes
/// match the pin), else `None` (a custom build: any installed version is
/// accepted and it is only installed when missing).
struct Apks {
    server: PathBuf,
    test: PathBuf,
    version: Option<String>,
}

pub struct Provisioner<'a> {
    pub adb: &'a Adb,
    pub cfg: &'a AndroidConfig,
    /// The device's lock-screen PIN, used to unlock it before an install so
    /// the install prompt can be accepted.
    pub pin: Option<Pin>,
    pub unlock_step_delay: Duration,
    /// Pause between screen reads while an install runs.
    pub prompt_poll: Duration,
}

impl<'a> Provisioner<'a> {
    pub fn new(adb: &'a Adb, cfg: &'a AndroidConfig) -> Self {
        Self {
            adb,
            cfg,
            pin: None,
            unlock_step_delay: Duration::from_millis(cfg.unlock_step_delay_ms),
            prompt_poll: Duration::from_millis(500),
        }
    }
}

impl Provisioner<'_> {
    fn cache_dir(&self) -> Result<PathBuf> {
        self.cfg
            .helper_cache_dir
            .clone()
            .or_else(default_cache_dir)
            .ok_or_else(|| {
                ToolError::transport(
                    code::HELPER_CONFIG_INVALID,
                    "no cache directory for the UiA2 helper download: neither XDG_CACHE_HOME nor HOME is set",
                )
                .with_hint(
                    "Set android.helper_cache_dir to a private directory, or use offline mode \
                     (android.server_apk and android.test_apk).",
                )
            })
    }

    /// Makes sure the pinned UiA2 helper is installed on `serial`.
    pub async fn ensure(&self, serial: &str) -> Result<Outcome> {
        let pin = HelperPin::from_config(self.cfg)?;
        let local = self.local_apks(&pin).await?;
        let expected = match &local {
            Some(a) => a.version.clone(),
            None => Some(pin.version.clone()),
        };
        let have = installed(self.adb, serial).await?;
        let ok = have.test_installed
            && match (&expected, &have.server_version) {
                (Some(want), Some(got)) => want == got,
                (None, Some(_)) => true,
                (_, None) => false,
            };
        if ok {
            tracing::debug!(serial, version = ?have.server_version, "UiA2 helper up to date");
            return Ok(Outcome {
                installed: false,
                version: have.server_version,
            });
        }
        let describe = format!(
            "installed server: {}, test package: {}, wanted: {}",
            have.server_version.as_deref().unwrap_or("none"),
            if have.test_installed {
                "present"
            } else {
                "missing"
            },
            expected.as_deref().unwrap_or("any (local APKs)"),
        );
        if !self.cfg.helper_auto_install {
            return Err(ToolError::transport(
                code::HELPER_START_FAILED,
                format!("the UiA2 helper on {serial} is missing or not the pinned version ({describe})"),
            )
            .with_hint(
                "Set android.helper_auto_install = true (the default) to install it, or install both \
                 APKs yourself (see the README).",
            ));
        }
        let apks = match local {
            Some(a) => a,
            None => self.fetch(&pin).await?,
        };
        tracing::info!(serial, %describe, "installing the UiA2 helper");
        let locked_without_pin = if self.cfg.auto_accept_install_prompts {
            self.prepare_screen(serial).await?
        } else {
            false
        };
        // Both packages must come from one release (same signing key), so a
        // partial or mismatched pair is replaced as a whole.
        if have.test_installed {
            self.uninstall(serial, UIA2_TEST_PKG).await;
        }
        if have.server_version.is_some() {
            self.uninstall(serial, UIA2_SERVER_PKG).await;
        }
        let installs = async {
            self.install(serial, UIA2_SERVER_PKG, &apks.server).await?;
            self.install(serial, UIA2_TEST_PKG, &apks.test).await
        };
        if let Err(mut e) = installs.await {
            if locked_without_pin && e.code == code::HELPER_INSTALL_FAILED {
                e.hint = Some(format!(
                    "The device was locked and no PIN is configured for it, so the install prompt could \
                     not be accepted: set `pin` under [devices.\"{serial}\"] (or unlock it). {}",
                    e.hint.unwrap_or_default()
                ));
            }
            return Err(e);
        }

        let now = installed(self.adb, serial).await?;
        let complete = now.test_installed
            && match (&apks.version, &now.server_version) {
                (Some(want), Some(got)) => want == got,
                (None, Some(_)) => true,
                (_, None) => false,
            };
        if !complete {
            return Err(ToolError::transport(
                code::HELPER_INSTALL_FAILED,
                format!(
                    "adb reported success, but the UiA2 helper on {serial} is still not installed \
                     (server: {}, test package: {})",
                    now.server_version.as_deref().unwrap_or("none"),
                    if now.test_installed {
                        "present"
                    } else {
                        "missing"
                    },
                ),
            )
            .with_hint(OEM_HINT));
        }
        Ok(Outcome {
            installed: true,
            version: now.server_version,
        })
    }

    /// Offline mode: both `server_apk` and `test_apk` set.
    async fn local_apks(&self, pin: &HelperPin) -> Result<Option<Apks>> {
        match (&self.cfg.server_apk, &self.cfg.test_apk) {
            (None, None) => Ok(None),
            (Some(server), Some(test)) => {
                let s = read(server).await?;
                let t = read(test).await?;
                let pinned =
                    sha256_hex(&s) == pin.server_sha256 && sha256_hex(&t) == pin.test_sha256;
                if !pinned {
                    tracing::warn!(
                        "android.server_apk/test_apk are not the pinned UiA2 helper {}; \
                         installing them only when the helper is missing",
                        pin.version
                    );
                }
                Ok(Some(Apks {
                    server: server.clone(),
                    test: test.clone(),
                    version: pinned.then(|| pin.version.clone()),
                }))
            }
            _ => Err(ToolError::transport(
                code::HELPER_CONFIG_INVALID,
                "only one of android.server_apk / android.test_apk is set",
            )
            .with_hint(
                "Set both (offline mode, e.g. from `ci/fetch-pinned.sh uia2 <dir>`), or neither to \
                 download the pinned release.",
            )),
        }
    }

    /// Returns the pinned APKs from the cache, downloading what is missing.
    async fn fetch(&self, pin: &HelperPin) -> Result<Apks> {
        let dir = self.cache_dir()?.join(&pin.version);
        create_private_dir(&dir).await?;
        remove_stale_parts(&dir).await;
        let server = dir.join(pin.server_asset());
        let test = dir.join(TEST_ASSET);
        self.fetch_one(pin, &pin.server_asset(), &pin.server_sha256, &server)
            .await?;
        self.fetch_one(pin, TEST_ASSET, &pin.test_sha256, &test)
            .await?;
        Ok(Apks {
            server,
            test,
            version: Some(pin.version.clone()),
        })
    }

    async fn fetch_one(&self, pin: &HelperPin, asset: &str, want: &str, dest: &Path) -> Result<()> {
        if let Ok(data) = tokio::fs::read(dest).await {
            if sha256_hex(&data) == want {
                tracing::debug!(path = %dest.display(), "UiA2 helper cache hit");
                return Ok(());
            }
            tracing::warn!(path = %dest.display(), "cached UiA2 helper APK has the wrong hash; downloading again");
        }
        let url = format!(
            "{}/v{}/{asset}",
            self.cfg.helper_release_url.trim_end_matches('/'),
            pin.version
        );
        tracing::info!(%url, "downloading the UiA2 helper");
        let data = download(&url, MAX_APK_BYTES).await?;
        let got = sha256_hex(&data);
        if got != want {
            return Err(ToolError::transport(
                code::HELPER_CHECKSUM_MISMATCH,
                format!(
                    "SHA-256 mismatch for {url}: got {got}, want {want}; refusing to install it"
                ),
            )
            .with_hint(
                "If you changed android.helper_version, set the matching helper_server_sha256 / \
                 helper_test_sha256 (`ci/fetch-pinned.sh uia2-hashes`). Otherwise the download was \
                 corrupted or tampered with (check proxies / helper_release_url).",
            ));
        }
        // Write a uniquely named temporary file, then rename it into place,
        // so neither another server process nor a concurrent download in
        // this one (two devices at once) ever sees or clobbers a partial
        // file. Readers re-verify the hash anyway.
        let tmp = part_path(dest);
        let write = async {
            tokio::fs::write(&tmp, &data).await?;
            tokio::fs::rename(&tmp, dest).await
        };
        if let Err(e) = write.await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(ToolError::transport(
                code::HELPER_DOWNLOAD_FAILED,
                format!("writing {}: {e}", dest.display()),
            )
            .with_hint("Set android.helper_cache_dir to a writable directory."));
        }
        Ok(())
    }

    /// Wakes the device and, if it is locked, unlocks it with the configured
    /// PIN. Returns `true` when it is locked and there is no PIN (the install
    /// then goes ahead and fails as usual if the ROM prompts).
    async fn prepare_screen(&self, serial: &str) -> Result<bool> {
        let unlocker = AdbPinUnlocker {
            adb: self.adb.clone(),
            serial: serial.to_string(),
            step_delay: self.unlock_step_delay,
            verify_timeout: if self.unlock_step_delay.is_zero() {
                Duration::ZERO
            } else {
                Duration::from_millis(self.cfg.unlock_verify_timeout_ms)
            },
        };
        match unlocker.is_locked().await {
            Ok(true) => match &self.pin {
                Some(pin) => {
                    tracing::info!(serial, "unlocking the device to install the UiA2 helper");
                    unlocker.unlock(pin).await?;
                    Ok(false)
                }
                None => {
                    tracing::warn!(
                        serial,
                        "the device is locked and has no PIN configured; an install prompt cannot be accepted"
                    );
                    Ok(true)
                }
            },
            Ok(false) => {
                let _ = self
                    .adb
                    .shell(serial, ["input", "keyevent", "KEYCODE_WAKEUP"])
                    .await;
                Ok(false)
            }
            Err(e) => {
                tracing::debug!(serial, error = %e, "lock state unknown before the helper install");
                Ok(false)
            }
        }
    }

    async fn uninstall(&self, serial: &str, pkg: &str) {
        match self.adb.run(serial, ["uninstall", pkg]).await {
            Ok(o) if o.success() => {}
            Ok(o) => {
                tracing::warn!(pkg, out = %format!("{}{}", o.stdout, o.stderr).trim(), "uninstall failed")
            }
            Err(e) => tracing::warn!(pkg, error = %e, "uninstall failed"),
        }
    }

    async fn install(&self, serial: &str, pkg: &str, apk: &Path) -> Result<()> {
        let apk = apk.to_string_lossy().into_owned();
        let run = self.adb.run(serial, ["install", "-r", "-t", apk.as_str()]);
        let (result, seen) = if self.cfg.auto_accept_install_prompts {
            install_prompt::while_installing(
                run,
                self.adb,
                serial,
                pkg,
                &self.cfg.install_prompt_buttons(),
                self.prompt_poll,
            )
            .await
        } else {
            (run.await, install_prompt::Seen::default())
        };
        let with_seen = |e: ToolError| match &seen.unmatched_buttons {
            Some(texts) if seen.taps == 0 && e.code == code::HELPER_INSTALL_FAILED => {
                let hint = format!(
                    "The install dialog for {pkg} was on screen, but none of its texts {texts:?} is in \
                     android.install_prompt_buttons, so it was not tapped: add the positive button's text \
                     (e.g. for this device's language). {}",
                    e.hint.as_deref().unwrap_or_default()
                );
                e.with_hint(hint)
            }
            _ => e,
        };
        let out = match result {
            Ok(o) => o,
            Err(e) if e.code == code::COMMAND_TIMED_OUT => {
                return Err(with_seen(
                    ToolError::transport(
                        code::HELPER_INSTALL_FAILED,
                        format!(
                            "installing the UiA2 helper ({pkg}) on {serial}: {}",
                            e.message
                        ),
                    )
                    .with_hint(
                        "The install is probably waiting for a confirmation on the device screen \
                         (MIUI/HyperOS, ColorOS, vivo ask before every adb install). Accept it and \
                         retry; see the README for the OEM settings that allow adb installs.",
                    ),
                ));
            }
            Err(e) => return Err(e),
        };
        let text = format!("{}\n{}", out.stdout, out.stderr);
        if out.success() && !text.contains("Failure") {
            return Ok(());
        }
        Err(with_seen(classify_install_failure(serial, pkg, &text)))
    }
}

fn download_error(url: &str, e: impl std::fmt::Display) -> ToolError {
    ToolError::transport(
        code::HELPER_DOWNLOAD_FAILED,
        format!("downloading {url}: {e}"),
    )
    .with_hint(
        "Check network access to GitHub (or set android.helper_release_url to a mirror), \
         or use offline mode: download both APKs (`ci/fetch-pinned.sh uia2 <dir>`) and set \
         android.server_apk and android.test_apk.",
    )
}

/// GETs `url` into memory, refusing bodies larger than `limit` bytes (checked
/// against `Content-Length` up front and while streaming).
pub async fn download(url: &str, limit: u64) -> Result<Vec<u8>> {
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(300))
        .build()
        .map_err(|e| download_error(url, e))?;
    let mut resp = http
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| download_error(url, e))?;
    let too_large = || {
        download_error(
            url,
            format!("larger than the {limit}-byte limit for an APK"),
        )
    };
    if resp.content_length().is_some_and(|n| n > limit) {
        return Err(too_large());
    }
    let mut data = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| download_error(url, e))? {
        if (data.len() + chunk.len()) as u64 > limit {
            return Err(too_large());
        }
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

/// A temporary path next to `dest`, unique per process and per call.
fn part_path(dest: &Path) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = dest.file_name().unwrap_or_default().to_string_lossy();
    dest.with_file_name(format!(".{name}.{}.{n}.part", std::process::id()))
}

/// Deletes `*.part` files older than `STALE_PART_AGE` (crashed downloads).
/// Younger ones may belong to a download in progress in another process.
async fn remove_stale_parts(dir: &Path) {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return;
    };
    while let Ok(Some(e)) = entries.next_entry().await {
        if !e.file_name().to_string_lossy().ends_with(".part") {
            continue;
        }
        let old = e
            .metadata()
            .await
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > STALE_PART_AGE);
        if old {
            let _ = tokio::fs::remove_file(e.path()).await;
        }
    }
}

/// Creates the cache directory (owner-only on Unix) and refuses one that
/// other users can write to, since the APKs in it are installed after their
/// hash was checked.
async fn create_private_dir(dir: &Path) -> Result<()> {
    let failed = |e: String| {
        ToolError::transport(
            code::HELPER_DOWNLOAD_FAILED,
            format!("UiA2 helper cache {}: {e}", dir.display()),
        )
        .with_hint("Set android.helper_cache_dir to a private, writable directory.")
    };
    let mut b = tokio::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    b.mode(0o700);
    b.create(dir).await.map_err(|e| failed(e.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = tokio::fs::metadata(dir)
            .await
            .map_err(|e| failed(e.to_string()))?
            .permissions()
            .mode();
        if mode & 0o022 != 0 {
            return Err(failed(format!(
                "is writable by other users (mode {:o}); refusing to install APKs from it",
                mode & 0o777
            )));
        }
    }
    Ok(())
}

async fn read(path: &Path) -> Result<Vec<u8>> {
    tokio::fs::read(path).await.map_err(|e| {
        ToolError::transport(
            code::HELPER_CONFIG_INVALID,
            format!("reading {}: {e}", path.display()),
        )
        .with_hint("Fix android.server_apk / android.test_apk, or unset both to download the pinned release.")
    })
}

const OEM_HINT: &str = "The device blocked the install from adb. Xiaomi (MIUI/HyperOS): Developer options -> \
     enable \"Install via USB\" (needs a Mi account; sometimes a SIM) and \"USB debugging (Security settings)\". \
     Its per-install prompt is tapped automatically (android.auto_accept_install_prompts) when the phone is \
     unlocked or has a PIN configured; otherwise tap Install within ~10 s (an untapped prompt fails as \
     INSTALL_FAILED_USER_RESTRICTED). OPPO/realme/OnePlus (ColorOS): Developer options -> disable \
     \"Permission monitoring\" and enable \"Install via USB\". vivo: enable \"Install via USB\". Then call \
     start_session again.";

/// Extracts the `INSTALL_FAILED_*` / `INSTALL_PARSE_FAILED_*` code from
/// `adb install` output.
pub fn install_failure_code(output: &str) -> Option<&str> {
    let start = output.find("INSTALL_")?;
    let rest = &output[start..];
    let end = rest
        .find(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'))
        .unwrap_or(rest.len());
    Some(&rest[..end])
}

/// Classifies a failed `adb install` of a UiA2 helper package as a
/// `transport` error with remediation text.
pub fn classify_install_failure(serial: &str, pkg: &str, output: &str) -> ToolError {
    let failure = install_failure_code(output);
    let detail: String = output.split_whitespace().collect::<Vec<_>>().join(" ");
    let detail = if detail.len() > 300 {
        let mut end = 300;
        while !detail.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &detail[..end])
    } else {
        detail
    };
    let hint = match failure.unwrap_or("") {
        "INSTALL_FAILED_UPDATE_INCOMPATIBLE" | "INSTALL_FAILED_SHARED_USER_INCOMPATIBLE" => format!(
            "A copy of the UiA2 helper signed with a different key (e.g. a local build) is installed and \
             was not removed. Remove both packages: `adb -s {serial} uninstall {UIA2_TEST_PKG}` and \
             `adb -s {serial} uninstall {UIA2_SERVER_PKG}`, then call start_session again."
        ),
        "INSTALL_FAILED_USER_RESTRICTED" | "INSTALL_FAILED_ABORTED" | "INSTALL_FAILED_INTERNAL_ERROR" => {
            OEM_HINT.to_string()
        }
        "INSTALL_FAILED_VERIFICATION_FAILURE" | "INSTALL_FAILED_VERIFICATION_TIMEOUT" => {
            "Package verification (Google Play Protect) rejected the install or timed out. Approve the \
             prompt on the device, or turn off Developer options -> \"Verify apps over USB\" \
             (`adb shell settings put global verifier_verify_adb_installs 0`), then retry."
                .to_string()
        }
        "INSTALL_FAILED_INSUFFICIENT_STORAGE" => {
            "The device is out of storage. Free some space and retry.".to_string()
        }
        "INSTALL_FAILED_OLDER_SDK" => {
            "The device's Android version is too old for this UiA2 helper release (it needs Android 8.0 / \
             API 26 or newer)."
                .to_string()
        }
        f if f.starts_with("INSTALL_PARSE_FAILED") || f == "INSTALL_FAILED_INVALID_APK" => {
            "The APK is corrupt or not an APK. Check android.server_apk / test_apk, or delete the UiA2 \
             helper cache directory to download it again."
                .to_string()
        }
        _ => format!(
            "Check the device screen for an install confirmation prompt, and `adb -s {serial} logcat` \
             for the reason. {OEM_HINT}"
        ),
    };
    ToolError::transport(
        code::HELPER_INSTALL_FAILED,
        format!(
            "installing the UiA2 helper ({pkg}) on {serial} failed: {}{detail}",
            failure.map(|f| format!("{f}: ")).unwrap_or_default()
        ),
    )
    .with_hint(hint)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorKind;
    use crate::runner::Output;
    use crate::runner::fake::FakeRunner;
    use crate::transport::install_prompt::fixtures;
    use std::sync::{Arc, Mutex};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const SERVER: &[u8] = b"fake server apk";
    const TEST: &[u8] = b"fake test apk";

    fn dumpsys(version: &str) -> String {
        format!(
            "Packages:\n  Package [{UIA2_SERVER_PKG}] (1a2b3c):\n    userId=10123\n    versionCode=278 minSdk=26\n    versionName={version}\n"
        )
    }

    /// A fake device: `server` is the installed server version, `test` the
    /// test package presence; installs/uninstalls update that state.
    /// `install_result` overrides the install output.
    fn device(server: Option<&str>, test: bool, install_result: Option<Output>) -> FakeRunner {
        let state = Arc::new(Mutex::new((server.map(String::from), test)));
        FakeRunner::new(move |c| {
            let a = c.args.join(" ");
            let mut s = state.lock().unwrap();
            Ok(if a.contains("dumpsys package") {
                Output::ok(s.0.as_deref().map(dumpsys).unwrap_or_default())
            } else if a.contains("pm list packages") {
                Output::ok(if s.1 {
                    format!("package:{UIA2_TEST_PKG}\n")
                } else {
                    String::new()
                })
            } else if a.contains(" uninstall ") {
                if a.ends_with(UIA2_TEST_PKG) {
                    s.1 = false;
                } else {
                    s.0 = None;
                }
                Output::ok("Success\n")
            } else if a.contains(" install ") {
                if let Some(r) = &install_result {
                    return Ok(r.clone());
                }
                if a.contains("androidTest") {
                    s.1 = true;
                } else {
                    s.0 = Some("9.9.9".into());
                }
                Output::ok("Performing Streamed Install\nSuccess\n")
            } else {
                Output::ok("")
            })
        })
    }

    /// Config pinned to the fake APKs, with them already in the cache (so
    /// no network is used).
    fn cached_cfg(dir: &Path) -> AndroidConfig {
        let cfg = AndroidConfig {
            helper_version: Some("9.9.9".into()),
            helper_server_sha256: Some(sha256_hex(SERVER)),
            helper_test_sha256: Some(sha256_hex(TEST)),
            helper_cache_dir: Some(dir.to_path_buf()),
            helper_release_url: "http://127.0.0.1:9/unused".into(),
            ..Default::default()
        };
        let v = dir.join("9.9.9");
        std::fs::create_dir_all(&v).unwrap();
        std::fs::write(v.join("appium-uiautomator2-server-v9.9.9.apk"), SERVER).unwrap();
        std::fs::write(v.join(TEST_ASSET), TEST).unwrap();
        cfg
    }

    async fn ensure(runner: &FakeRunner, cfg: &AndroidConfig) -> Result<Outcome> {
        let adb = Adb::new(Arc::new(runner.clone()), "adb");
        Provisioner::new(&adb, cfg).ensure("emu-1").await
    }

    fn installs(runner: &FakeRunner) -> Vec<String> {
        runner
            .lines()
            .into_iter()
            .filter(|l| l.contains("install"))
            .collect()
    }

    fn reinstall_lines(dir: &Path, with_test: bool, with_server: bool) -> Vec<String> {
        let v = dir.join("9.9.9");
        let mut out = Vec::new();
        if with_test {
            out.push(format!("adb -s emu-1 uninstall {UIA2_TEST_PKG}"));
        }
        if with_server {
            out.push(format!("adb -s emu-1 uninstall {UIA2_SERVER_PKG}"));
        }
        out.push(format!(
            "adb -s emu-1 install -r -t {}",
            v.join("appium-uiautomator2-server-v9.9.9.apk").display()
        ));
        out.push(format!(
            "adb -s emu-1 install -r -t {}",
            v.join(TEST_ASSET).display()
        ));
        out
    }

    #[test]
    fn builtin_pin_matches_the_shared_file() {
        let p = HelperPin::builtin();
        assert_eq!(p.version, "10.6.6");
        assert_eq!(p.server_sha256.len(), 64);
        assert_eq!(p.test_sha256.len(), 64);
        assert_eq!(p.server_asset(), "appium-uiautomator2-server-v10.6.6.apk");
        assert_eq!(
            HelperPin::from_config(&AndroidConfig::default()).unwrap(),
            p
        );
    }

    #[test]
    fn version_override_needs_hashes() {
        let cfg = AndroidConfig {
            helper_version: Some("v11.0.0".into()),
            ..Default::default()
        };
        let e = HelperPin::from_config(&cfg).unwrap_err();
        assert!(e.is_transport());
        assert!(e.hint.unwrap().contains("helper_server_sha256"));
        assert_eq!(e.code, code::HELPER_CONFIG_INVALID);
        let cfg = AndroidConfig {
            helper_server_sha256: Some(format!(" {} ", "AB".repeat(32))),
            helper_test_sha256: Some("cd".repeat(32)),
            ..cfg
        };
        let p = HelperPin::from_config(&cfg).unwrap();
        assert_eq!(
            (p.version.as_str(), p.server_sha256.as_str()),
            ("11.0.0", "ab".repeat(32).as_str())
        );
    }

    #[test]
    fn malformed_settings_are_config_errors() {
        let good = "ab".repeat(32);
        for (version, server, test) in [
            (None, "abc", good.as_str()),             // truncated
            (None, good.as_str(), &*"zz".repeat(32)), // not hex
            (Some("../../etc"), good.as_str(), good.as_str()),
            (Some(""), good.as_str(), good.as_str()),
        ] {
            let cfg = AndroidConfig {
                helper_version: version.map(String::from),
                helper_server_sha256: Some(server.into()),
                helper_test_sha256: Some(test.into()),
                ..Default::default()
            };
            let e = HelperPin::from_config(&cfg).unwrap_err();
            assert_eq!(
                e.code,
                code::HELPER_CONFIG_INVALID,
                "{version:?} {server} {test}"
            );
        }
    }

    #[tokio::test]
    async fn local_apk_mistakes_are_config_errors() {
        let dir = tempfile::tempdir().unwrap();
        let only_one = AndroidConfig {
            server_apk: Some(dir.path().join("s.apk")),
            ..Default::default()
        };
        let missing = AndroidConfig {
            server_apk: Some(dir.path().join("nope.apk")),
            test_apk: Some(dir.path().join("nope2.apk")),
            ..Default::default()
        };
        for cfg in [only_one, missing] {
            let r = device(None, false, None);
            let e = ensure(&r, &cfg).await.unwrap_err();
            assert_eq!(
                (e.kind, e.code),
                (ErrorKind::Transport, code::HELPER_CONFIG_INVALID)
            );
            assert!(r.lines().is_empty(), "nothing touched the device");
        }
    }

    #[tokio::test]
    async fn install_timeout_points_at_the_confirmation_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = cached_cfg(dir.path());
        let r = FakeRunner::new(|c| {
            if c.args.iter().any(|a| a == "install") {
                Err(ToolError::transport(
                    code::COMMAND_TIMED_OUT,
                    "`adb install` timed out after 120s",
                ))
            } else {
                Ok(Output::ok(""))
            }
        });
        let e = ensure(&r, &cfg).await.unwrap_err();
        assert_eq!(e.code, code::HELPER_INSTALL_FAILED);
        assert!(e.hint.unwrap().contains("confirmation"));

        // Any other runner error passes through unchanged, even if its
        // message mentions a timeout.
        let r = FakeRunner::new(|c| {
            if c.args.iter().any(|a| a == "install") {
                Err(ToolError::transport(
                    code::COMMAND_FAILED,
                    "device timed out",
                ))
            } else {
                Ok(Output::ok(""))
            }
        });
        let e = ensure(&r, &cfg).await.unwrap_err();
        assert_eq!(e.code, code::COMMAND_FAILED);
    }

    #[test]
    fn parses_dumpsys_version_name() {
        assert_eq!(
            parse_version_name(&dumpsys("10.6.6"), UIA2_SERVER_PKG).as_deref(),
            Some("10.6.6")
        );
        assert_eq!(
            parse_version_name("Unable to find package: x\n", UIA2_SERVER_PKG),
            None
        );
        assert_eq!(parse_version_name("", UIA2_SERVER_PKG), None);
    }

    #[tokio::test]
    async fn none_installed_installs_both() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = cached_cfg(dir.path());
        let r = device(None, false, None);
        let o = ensure(&r, &cfg).await.unwrap();
        assert_eq!(
            o,
            Outcome {
                installed: true,
                version: Some("9.9.9".into())
            }
        );
        assert_eq!(installs(&r), reinstall_lines(dir.path(), false, false));
    }

    #[tokio::test]
    async fn older_version_uninstalls_both_and_reinstalls() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = cached_cfg(dir.path());
        let r = device(Some("5.0.0"), true, None);
        assert!(ensure(&r, &cfg).await.unwrap().installed);
        assert_eq!(installs(&r), reinstall_lines(dir.path(), true, true));
    }

    #[tokio::test]
    async fn mismatched_pair_is_replaced_as_a_whole() {
        // Right server version, test package missing.
        let dir = tempfile::tempdir().unwrap();
        let cfg = cached_cfg(dir.path());
        let r = device(Some("9.9.9"), false, None);
        assert!(ensure(&r, &cfg).await.unwrap().installed);
        assert_eq!(installs(&r), reinstall_lines(dir.path(), false, true));
        // Test package present, server missing.
        let r = device(None, true, None);
        assert!(ensure(&r, &cfg).await.unwrap().installed);
        assert_eq!(installs(&r), reinstall_lines(dir.path(), true, false));
    }

    #[tokio::test]
    async fn pinned_version_installed_is_a_no_op() {
        // No cache and an unreachable release URL: nothing may be fetched.
        let dir = tempfile::tempdir().unwrap();
        let cfg = AndroidConfig {
            helper_cache_dir: Some(dir.path().into()),
            helper_release_url: "http://127.0.0.1:9/unused".into(),
            ..Default::default()
        };
        let r = device(Some("10.6.6"), true, None);
        let o = ensure(&r, &cfg).await.unwrap();
        assert_eq!(
            o,
            Outcome {
                installed: false,
                version: Some("10.6.6".into())
            }
        );
        assert!(installs(&r).is_empty());
        assert_eq!(
            r.lines(),
            [
                format!("adb -s emu-1 shell dumpsys package {UIA2_SERVER_PKG}"),
                format!("adb -s emu-1 shell pm list packages {UIA2_TEST_PKG}"),
            ]
        );
        assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
    }

    #[tokio::test]
    async fn auto_install_off_reports_instead_of_installing() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = AndroidConfig {
            helper_auto_install: false,
            ..cached_cfg(dir.path())
        };
        let r = device(Some("5.0.0"), true, None);
        let e = ensure(&r, &cfg).await.unwrap_err();
        assert_eq!(
            (e.kind, e.code),
            (ErrorKind::Transport, code::HELPER_START_FAILED)
        );
        assert!(e.message.contains("5.0.0"), "{}", e.message);
        assert!(installs(&r).is_empty());
    }

    #[tokio::test]
    async fn install_failures_are_transport_errors_with_remediation() {
        let cases = [
            (
                "adb: failed to install x.apk: Failure [INSTALL_FAILED_UPDATE_INCOMPATIBLE: Package io.appium.uiautomator2.server signatures do not match previously installed version; ignoring!]",
                "INSTALL_FAILED_UPDATE_INCOMPATIBLE",
                "uninstall io.appium.uiautomator2.server",
            ),
            (
                "adb: failed to install x.apk: Failure [INSTALL_FAILED_USER_RESTRICTED: Install canceled by user]",
                "INSTALL_FAILED_USER_RESTRICTED",
                "Install via USB",
            ),
            (
                "Failure [INSTALL_FAILED_VERIFICATION_FAILURE]",
                "INSTALL_FAILED_VERIFICATION_FAILURE",
                "Play Protect",
            ),
            (
                "Failure [INSTALL_FAILED_INSUFFICIENT_STORAGE]",
                "INSTALL_FAILED_INSUFFICIENT_STORAGE",
                "storage",
            ),
            (
                "Failure [INSTALL_PARSE_FAILED_NOT_APK: Failed to parse]",
                "INSTALL_PARSE_FAILED_NOT_APK",
                "corrupt",
            ),
        ];
        for (out, failure, hint) in cases {
            let dir = tempfile::tempdir().unwrap();
            let cfg = cached_cfg(dir.path());
            let r = device(None, false, Some(Output::fail(1, out)));
            let e = ensure(&r, &cfg).await.unwrap_err();
            assert_eq!(
                (e.kind, e.code),
                (ErrorKind::Transport, code::HELPER_INSTALL_FAILED)
            );
            assert!(e.message.contains(failure), "{}", e.message);
            assert!(
                e.hint.as_deref().unwrap().contains(hint),
                "{failure}: {:?}",
                e.hint
            );
        }
        // Old adb: exit 0 but "Failure [...]" on stdout.
        let dir = tempfile::tempdir().unwrap();
        let r = device(
            None,
            false,
            Some(Output::ok(
                "Failure [INSTALL_FAILED_ABORTED: User rejected permissions]",
            )),
        );
        let e = ensure(&r, &cached_cfg(dir.path())).await.unwrap_err();
        assert!(e.hint.unwrap().contains("Install via USB"));
    }

    #[tokio::test]
    async fn silent_install_failure_is_detected() {
        // adb says Success but nothing got installed (seen on some OEM ROMs).
        let dir = tempfile::tempdir().unwrap();
        let r = device(None, false, Some(Output::ok("Success\n")));
        let e = ensure(&r, &cached_cfg(dir.path())).await.unwrap_err();
        assert_eq!(e.code, code::HELPER_INSTALL_FAILED);
        assert!(e.hint.unwrap().contains("Install via USB"));
    }

    #[tokio::test]
    async fn local_apks_skip_the_download() {
        let dir = tempfile::tempdir().unwrap();
        let (s, t) = (dir.path().join("s.apk"), dir.path().join("androidTest.apk"));
        std::fs::write(&s, b"custom server").unwrap();
        std::fs::write(&t, b"custom test").unwrap();
        let cfg = AndroidConfig {
            server_apk: Some(s.clone()),
            test_apk: Some(t.clone()),
            helper_cache_dir: Some(dir.path().join("cache")),
            helper_release_url: "http://127.0.0.1:9/unused".into(),
            ..Default::default()
        };
        // Not the pinned build: installed only when missing.
        let r = device(None, false, None);
        assert!(ensure(&r, &cfg).await.unwrap().installed);
        assert_eq!(
            installs(&r),
            [
                format!("adb -s emu-1 install -r -t {}", s.display()),
                format!("adb -s emu-1 install -r -t {}", t.display()),
            ]
        );
        let r = device(Some("1.2.3"), true, None);
        assert!(!ensure(&r, &cfg).await.unwrap().installed);
        assert!(!dir.path().join("cache").exists());

        // Hashes match the pin: the full version policy applies.
        let cfg = AndroidConfig {
            helper_version: Some("9.9.9".into()),
            helper_server_sha256: Some(sha256_hex(b"custom server")),
            helper_test_sha256: Some(sha256_hex(b"custom test")),
            ..cfg
        };
        let r = device(Some("1.2.3"), true, None);
        assert!(ensure(&r, &cfg).await.unwrap().installed);
        assert!(!dir.path().join("cache").exists());
    }

    async fn release(server: &[u8], test: &[u8]) -> MockServer {
        let m = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v9.9.9/appium-uiautomator2-server-v9.9.9.apk"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(server.to_vec()))
            .mount(&m)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/v9.9.9/{TEST_ASSET}")))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(test.to_vec()))
            .mount(&m)
            .await;
        m
    }

    fn download_cfg(dir: &Path, uri: &str) -> AndroidConfig {
        AndroidConfig {
            helper_version: Some("9.9.9".into()),
            helper_server_sha256: Some(sha256_hex(SERVER)),
            helper_test_sha256: Some(sha256_hex(TEST)),
            helper_cache_dir: Some(dir.to_path_buf()),
            helper_release_url: format!("{uri}/"),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn downloads_verifies_and_caches() {
        let m = release(SERVER, TEST).await;
        let dir = tempfile::tempdir().unwrap();
        let cfg = download_cfg(dir.path(), &m.uri());
        let r = device(None, false, None);
        assert!(ensure(&r, &cfg).await.unwrap().installed);
        assert_eq!(installs(&r), reinstall_lines(dir.path(), false, false));
        assert_eq!(m.received_requests().await.unwrap().len(), 2);
        let cached = dir.path().join("9.9.9");
        assert_eq!(std::fs::read(cached.join(TEST_ASSET)).unwrap(), TEST);
        // No temporary files left behind.
        assert_eq!(std::fs::read_dir(&cached).unwrap().count(), 2);

        // Second run (another fresh device): served from the cache.
        let r = device(None, false, None);
        assert!(ensure(&r, &cfg).await.unwrap().installed);
        assert_eq!(m.received_requests().await.unwrap().len(), 2);

        // A corrupted cache entry is downloaded again.
        std::fs::write(cached.join(TEST_ASSET), b"garbage").unwrap();
        let r = device(None, false, None);
        ensure(&r, &cfg).await.unwrap();
        assert_eq!(m.received_requests().await.unwrap().len(), 3);
        assert_eq!(std::fs::read(cached.join(TEST_ASSET)).unwrap(), TEST);
    }

    #[tokio::test]
    async fn concurrent_downloads_in_one_process_do_not_collide() {
        let m = release(SERVER, TEST).await;
        let dir = tempfile::tempdir().unwrap();
        let cfg = download_cfg(dir.path(), &m.uri());
        let (r1, r2, r3) = (
            device(None, false, None),
            device(None, false, None),
            device(None, false, None),
        );
        let (a, b, c) = tokio::join!(ensure(&r1, &cfg), ensure(&r2, &cfg), ensure(&r3, &cfg));
        for o in [a, b, c] {
            assert!(o.unwrap().installed);
        }
        let cached = dir.path().join("9.9.9");
        let names: Vec<_> = std::fs::read_dir(&cached)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names.len(), 2, "{names:?}");
        assert_eq!(std::fs::read(cached.join(TEST_ASSET)).unwrap(), TEST);
    }

    #[tokio::test]
    async fn stale_partial_downloads_are_removed() {
        let m = release(SERVER, TEST).await;
        let dir = tempfile::tempdir().unwrap();
        let cached = dir.path().join("9.9.9");
        std::fs::create_dir_all(&cached).unwrap();
        let (old, fresh) = (cached.join(".x.1.0.part"), cached.join(".x.2.0.part"));
        std::fs::write(&old, b"half").unwrap();
        std::fs::write(&fresh, b"half").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - 2 * STALE_PART_AGE)
            .unwrap();
        ensure(
            &device(None, false, None),
            &download_cfg(dir.path(), &m.uri()),
        )
        .await
        .unwrap();
        assert!(!old.exists(), "crashed download removed");
        assert!(fresh.exists(), "possibly in-progress download kept");
    }

    #[tokio::test]
    async fn oversized_download_is_refused() {
        let m = release(SERVER, TEST).await;
        let url = format!("{}/v9.9.9/{TEST_ASSET}", m.uri());
        assert_eq!(download(&url, TEST.len() as u64).await.unwrap(), TEST);
        let e = download(&url, TEST.len() as u64 - 1).await.unwrap_err();
        assert_eq!(e.code, code::HELPER_DOWNLOAD_FAILED);
        assert!(e.message.contains("limit"), "{}", e.message);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cache_is_private_and_a_shared_one_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let m = release(SERVER, TEST).await;
        let dir = tempfile::tempdir().unwrap();
        let cfg = download_cfg(dir.path(), &m.uri());
        ensure(&device(None, false, None), &cfg).await.unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir.path().join("9.9.9")), 0o700);

        std::fs::set_permissions(
            dir.path().join("9.9.9"),
            std::fs::Permissions::from_mode(0o777),
        )
        .unwrap();
        let r = device(None, false, None);
        let e = ensure(&r, &cfg).await.unwrap_err();
        assert_eq!(e.code, code::HELPER_DOWNLOAD_FAILED);
        assert!(
            e.message.contains("writable by other users"),
            "{}",
            e.message
        );
        assert!(installs(&r).is_empty());
    }

    #[tokio::test]
    async fn hash_mismatch_is_refused() {
        let m = release(SERVER, b"tampered").await;
        let dir = tempfile::tempdir().unwrap();
        let cfg = download_cfg(dir.path(), &m.uri());
        let r = device(None, false, None);
        let e = ensure(&r, &cfg).await.unwrap_err();
        assert_eq!(
            (e.kind, e.code),
            (ErrorKind::Transport, code::HELPER_CHECKSUM_MISMATCH)
        );
        assert!(e.message.contains("SHA-256 mismatch"), "{}", e.message);
        assert!(installs(&r).is_empty(), "nothing installed or uninstalled");
        assert!(!dir.path().join("9.9.9").join(TEST_ASSET).exists());
    }

    #[tokio::test]
    async fn download_error_is_a_transport_error() {
        let m = MockServer::start().await; // 404 for everything
        let dir = tempfile::tempdir().unwrap();
        let r = device(None, false, None);
        let e = ensure(&r, &download_cfg(dir.path(), &m.uri()))
            .await
            .unwrap_err();
        assert_eq!(e.code, code::HELPER_DOWNLOAD_FAILED);
        assert!(e.hint.unwrap().contains("offline mode"));
    }

    #[tokio::test]
    async fn status_reports_installed_vs_pinned() {
        let adb_runner = device(Some("10.6.5"), true, None);
        let adb = Adb::new(Arc::new(adb_runner), "adb");
        let v = status(&adb, &AndroidConfig::default(), "emu-1").await;
        assert_eq!(v["installed"], "10.6.5");
        assert_eq!(v["pinned"], "10.6.6");
        assert_eq!(v["up_to_date"], false);
        let adb = Adb::new(Arc::new(device(Some("10.6.6"), true, None)), "adb");
        let v = status(&adb, &AndroidConfig::default(), "emu-1").await;
        assert_eq!(v["up_to_date"], true);
        let adb = Adb::new(Arc::new(device(None, false, None)), "adb");
        let v = status(&adb, &AndroidConfig::default(), "emu-1").await;
        assert_eq!(v["installed"], serde_json::Value::Null);
    }

    /// A device that shows an install prompt during each `adb install` and
    /// installs only if the prompt got tapped; otherwise the install fails
    /// after `give_up` screen reads, like MIUI's untapped prompt.
    /// `screen(pkg, n)` is the screen at the `n`th read while `pkg` installs.
    #[derive(Default)]
    struct Prompting {
        installing: Option<&'static str>,
        tapped: bool,
        reads: usize,
        idle_reads: usize,
        taps: Vec<String>,
        server: bool,
        test: bool,
        locked: bool,
    }

    type Screen = dyn Fn(&str, usize) -> String + Send + Sync;

    fn prompting(
        screen: impl Fn(&str, usize) -> String + Send + Sync + 'static,
        give_up: usize,
        locked: bool,
    ) -> (FakeRunner, Arc<Mutex<Prompting>>) {
        let st = Arc::new(Mutex::new(Prompting {
            locked,
            ..Default::default()
        }));
        let screen: Arc<Screen> = Arc::new(screen);
        let (s1, s2) = (st.clone(), st.clone());
        let runner = FakeRunner::new(move |c| {
            let a = c.args.join(" ");
            let mut s = s1.lock().unwrap();
            Ok(if a.contains("uiautomator dump") {
                match s.installing {
                    Some(pkg) => {
                        s.reads += 1;
                        Output::ok(screen(pkg, s.reads))
                    }
                    None => {
                        s.idle_reads += 1;
                        Output::ok(fixtures::NO_DIALOG)
                    }
                }
            } else if a.contains("input tap") {
                s.taps.push(a.rsplitn(3, ' ').take(2).collect::<Vec<_>>().join(","));
                if s.installing.is_some() {
                    s.tapped = true;
                }
                Output::ok("")
            } else if a.contains("dumpsys window") {
                Output::ok(format!("isKeyguardShowing={}\n", s.locked))
            } else if a.contains("KEYCODE_ENTER") {
                s.locked = false;
                Output::ok("")
            } else if a.contains("dumpsys package") {
                Output::ok(if s.server { dumpsys("9.9.9") } else { String::new() })
            } else if a.contains("pm list packages") {
                Output::ok(if s.test {
                    format!("package:{UIA2_TEST_PKG}\n")
                } else {
                    String::new()
                })
            } else if a.contains(" install ") {
                let (pkg, tapped) = (s.installing.take(), std::mem::take(&mut s.tapped));
                s.reads = 0;
                if !tapped {
                    return Ok(Output::fail(
                        1,
                        "adb: failed to install x.apk: Failure [INSTALL_FAILED_USER_RESTRICTED: Install canceled by user]",
                    ));
                }
                if pkg == Some(UIA2_TEST_PKG) {
                    s.test = true;
                } else {
                    s.server = true;
                }
                Output::ok("Performing Streamed Install\nSuccess\n")
            } else {
                Output::ok("")
            })
        })
        .hold_while(move |c| {
            let a = c.args.join(" ");
            if !a.contains(" install ") {
                return false;
            }
            let mut s = s2.lock().unwrap();
            if s.installing.is_none() {
                s.installing = Some(if a.contains("androidTest") {
                    UIA2_TEST_PKG
                } else {
                    UIA2_SERVER_PKG
                });
            }
            !s.tapped && s.reads < give_up
        });
        (runner, st)
    }

    async fn ensure_prompting(
        runner: &FakeRunner,
        cfg: &AndroidConfig,
        pin: Option<&str>,
    ) -> Result<Outcome> {
        let adb = Adb::new(Arc::new(runner.clone()), "adb");
        Provisioner {
            pin: pin.map(|p| Pin::new(p).unwrap()),
            unlock_step_delay: Duration::ZERO,
            prompt_poll: Duration::from_millis(1),
            ..Provisioner::new(&adb, cfg)
        }
        .ensure("emu-1")
        .await
    }

    /// The real MIUI dialog for whichever package is being installed.
    fn miui(pkg: &str, _: usize) -> String {
        if pkg == UIA2_TEST_PKG {
            fixtures::MIUI_TEST.to_string()
        } else {
            fixtures::MIUI_SERVER.to_string()
        }
    }

    #[tokio::test]
    async fn miui_prompt_naming_our_helper_is_accepted_and_polling_stops() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = cached_cfg(dir.path());
        let (r, st) = prompting(miui, 50, false);
        let o = ensure_prompting(&r, &cfg, None).await.unwrap();
        assert!(o.installed);
        // Center of Install [99,2033][523,2171], once per package.
        assert_eq!(st.lock().unwrap().taps, ["2102,311", "2102,311"]);
        // No screen read once the installs returned.
        let lines = r.lines();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(r.lines().len(), lines.len(), "nothing polls afterwards");
        assert_eq!(st.lock().unwrap().idle_reads, 0);
    }

    #[tokio::test]
    async fn dialog_for_another_app_is_never_tapped() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = cached_cfg(dir.path());
        let other =
            |_: &str, _: usize| fixtures::MIUI_SERVER.replace(UIA2_SERVER_PKG, "com.example.other");
        let (r, st) = prompting(other, 5, false);
        let e = ensure_prompting(&r, &cfg, None).await.unwrap_err();
        assert!(e.message.contains("INSTALL_FAILED_USER_RESTRICTED"));
        assert!(st.lock().unwrap().taps.is_empty());
        // The other helper package's dialog is not ours either.
        let swapped = |pkg: &str, n: usize| {
            let other = if pkg == UIA2_TEST_PKG {
                UIA2_SERVER_PKG
            } else {
                UIA2_TEST_PKG
            };
            miui(other, n)
        };
        let (r, st) = prompting(swapped, 5, false);
        assert!(ensure_prompting(&r, &cfg, None).await.is_err());
        assert!(st.lock().unwrap().taps.is_empty());
    }

    #[tokio::test]
    async fn no_dialog_no_tap() {
        let dir = tempfile::tempdir().unwrap();
        let (r, st) = prompting(|_: &str, _: usize| fixtures::NO_DIALOG.into(), 5, false);
        assert!(
            ensure_prompting(&r, &cached_cfg(dir.path()), None)
                .await
                .is_err()
        );
        assert!(st.lock().unwrap().taps.is_empty());
    }

    #[tokio::test]
    async fn countdown_button_is_tapped_only_once_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let counting = |pkg: &str, n: usize| {
            if n < 4 {
                fixtures::disabled_install(&miui(pkg, n))
            } else {
                miui(pkg, n)
            }
        };
        let (r, st) = prompting(counting, 50, false);
        ensure_prompting(&r, &cached_cfg(dir.path()), None)
            .await
            .unwrap();
        assert_eq!(st.lock().unwrap().taps.len(), 2);
        // The first tap comes after the 5th read: 3 disabled ones, then two
        // that agree on the enabled button.
        let lines = r.lines();
        let first_tap = lines.iter().position(|l| l.contains("input tap")).unwrap();
        let reads = lines[..first_tap]
            .iter()
            .filter(|l| l.contains("uiautomator dump"))
            .count();
        assert_eq!(reads, 5, "{lines:?}");
    }

    #[tokio::test]
    async fn auto_accept_off_never_reads_or_touches_the_screen() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = AndroidConfig {
            auto_accept_install_prompts: false,
            ..cached_cfg(dir.path())
        };
        let (r, st) = prompting(miui, 3, true);
        // Nothing reads the screen, so the fake gives up only by timing out:
        // make the hold release by itself.
        let r = r.hold_while(|_| false);
        assert!(ensure_prompting(&r, &cfg, Some("1234")).await.is_err());
        assert!(st.lock().unwrap().taps.is_empty());
        assert!(!r.lines().iter().any(|l| l.contains("uiautomator dump")
            || l.contains(" input ")
            || l.contains("dumpsys window")));
    }

    #[tokio::test]
    async fn locked_device_is_unlocked_with_its_pin_before_installing() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = cached_cfg(dir.path());
        let (r, st) = prompting(miui, 50, true);
        ensure_prompting(&r, &cfg, Some("1234")).await.unwrap();
        assert!(!st.lock().unwrap().locked);
        let lines = r.lines();
        let enter = lines
            .iter()
            .position(|l| l.contains("KEYCODE_ENTER"))
            .unwrap();
        let first_install = lines.iter().position(|l| l.contains(" install ")).unwrap();
        assert!(enter < first_install, "{lines:?}");
        assert!(!lines.iter().any(|l| l.contains("1234")), "PIN not in argv");

        // No PIN: the install goes ahead and fails as before, with a hint.
        let (r, st) = prompting(miui, 3, true);
        // Locked: the prompt never shows, so nothing to tap.
        let r = r.hold_while(|_| false);
        let e = ensure_prompting(&r, &cfg, None).await.unwrap_err();
        assert_eq!(e.code, code::HELPER_INSTALL_FAILED);
        assert!(e.hint.unwrap().contains("no PIN"));
        assert!(st.lock().unwrap().locked);
    }

    #[tokio::test]
    async fn unlocked_device_with_a_pin_gets_no_pin_typed() {
        let dir = tempfile::tempdir().unwrap();
        let (r, st) = prompting(miui, 50, false);
        ensure_prompting(&r, &cached_cfg(dir.path()), Some("1234"))
            .await
            .unwrap();
        assert_eq!(st.lock().unwrap().taps.len(), 2);
        let runs = r.runs.lock().unwrap();
        assert!(!runs.iter().any(|c| {
            c.stdin.as_deref().is_some_and(|s| s.contains("1234"))
                || c.args
                    .iter()
                    .any(|a| a.contains("1234") || a.contains("KEYCODE_ENTER"))
        }));
    }

    #[tokio::test]
    async fn unmatched_button_texts_are_named_in_the_hint() {
        let dir = tempfile::tempdir().unwrap();
        let german =
            |pkg: &str, n: usize| miui(pkg, n).replace("text=\"Install\"", "text=\"Installieren\"");
        let (r, st) = prompting(german, 5, false);
        let e = ensure_prompting(&r, &cached_cfg(dir.path()), None)
            .await
            .unwrap_err();
        assert!(st.lock().unwrap().taps.is_empty());
        let hint = e.hint.unwrap();
        assert!(hint.contains("install_prompt_buttons"), "{hint}");
        assert!(hint.contains("Installieren"), "{hint}");
    }

    #[tokio::test]
    async fn a_screen_that_changes_between_reads_is_not_tapped() {
        let dir = tempfile::tempdir().unwrap();
        // The dialog flickers: no two consecutive reads agree.
        let flicker = |pkg: &str, n: usize| {
            if n.is_multiple_of(2) {
                fixtures::NO_DIALOG.to_string()
            } else {
                miui(pkg, n)
            }
        };
        let (r, st) = prompting(flicker, 20, false);
        assert!(
            ensure_prompting(&r, &cached_cfg(dir.path()), None)
                .await
                .is_err()
        );
        assert!(st.lock().unwrap().taps.is_empty());
    }

    #[test]
    fn failure_codes_are_extracted() {
        assert_eq!(
            install_failure_code("Failure [INSTALL_FAILED_ABORTED: x]"),
            Some("INSTALL_FAILED_ABORTED")
        );
        assert_eq!(install_failure_code("adb: device offline"), None);
        let e = classify_install_failure("s", UIA2_SERVER_PKG, "weird");
        assert!(e.is_transport());
        assert!(e.hint.unwrap().contains("logcat"));
    }
}
