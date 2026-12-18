//! Session manager and tool logic, independent of the MCP wire layer.
//!
//! One session per device (adb serial / iOS UDID). Each session owns its host
//! port, helper client, driver and unlocker, so devices never share state.
//! Devices and host ports are also leased across server processes (see
//! [`crate::lease`]), so concurrent agents never share a device or port.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use crate::config::Config;
use crate::driver::android::AndroidUiA2Driver;
use crate::driver::ios::IosWdaDriver;
use crate::driver::{DeviceDriver, Locator, Platform, Rect, Target, TextMatch};
use crate::error::{Result, ToolError, code};
use crate::flutter::discovery::{self, VmUri};
use crate::flutter::{self as fl, FlutterContext, Forward, Mode};
use crate::idle::Settle;
use crate::lease::{DeviceLease, Leases};
use crate::runner::{Cmd, CommandRunner};
use crate::transport::adb::Adb;
use crate::transport::ports::{PortAllocator, PortProbe, os_probe};
use crate::transport::provision;
use crate::transport::{AndroidTransport, HelperProcesses, IosTransport};
use crate::uitree::{self, Filter, Node};
use crate::unlock::adb::AdbPinUnlocker;
use crate::unlock::esp32::Esp32PinUnlocker;
use crate::unlock::{Pin, PinUnlocker};
use crate::wda::WdaProvisioner;

pub struct Session {
    pub device: String,
    pub platform: Platform,
    pub host_port: u16,
    pub driver: Arc<dyn DeviceDriver>,
    pub unlocker: Arc<dyn PinUnlocker>,
    /// Optional Flutter VM service layer (falls back to native silently).
    pub flutter: FlutterContext,
}

/// Where `get_ui_tree` reads from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UiSource {
    /// UiA2 helper / WebDriverAgent page source (Flutter: semantics nodes only).
    #[default]
    Native,
    /// Flutter widget tree from the VM service inspector (debug builds);
    /// falls back to native with a note when unavailable.
    Flutter,
}

pub struct Engine {
    cfg: Config,
    runner: Arc<dyn CommandRunner>,
    adb: Adb,
    leases: Arc<Leases>,
    /// Device leases held by this process (one per session, kept across a
    /// session replacement).
    device_leases: Mutex<HashMap<String, DeviceLease>>,
    /// MCP client name/version, recorded in leases.
    client: Mutex<Option<String>>,
    android_ports: PortAllocator,
    ios_ports: PortAllocator,
    /// Host ports for Dart VM service forwards (real devices).
    flutter_android_ports: PortAllocator,
    flutter_ios_ports: PortAllocator,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    /// Helper processes per device; outlive sessions (helper lifecycle is
    /// separate from the AUT/session lifecycle).
    helpers: Mutex<HashMap<String, HelperProcesses>>,
    /// Devices whose `auto_unlock_on_start` attempt failed: no further PIN is
    /// typed automatically until the device is seen unlocked or
    /// `unlock_device` succeeds. (iOS also has the persisted guard in
    /// `crate::unlock::guard`; Android has no other guard against retyping a
    /// wrong configured PIN on every launch.)
    auto_unlock_failed: Mutex<HashSet<String>>,
    /// WebDriverAgent provisioner (`[ios.wda]`), if enabled.
    wda: Option<Arc<dyn WdaProvisioner>>,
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
        let leases = Arc::new(Leases::new(
            cfg.lease.dir(),
            runner.clone(),
            cfg.android.adb.clone(),
            Duration::from_secs(cfg.lease.timeout_secs),
        ));
        Self {
            adb: Adb::new(runner.clone(), cfg.android.adb.clone()),
            android_ports: PortAllocator::new(
                cfg.android.port_range,
                probe.clone(),
                Platform::Android,
                leases.clone(),
            ),
            ios_ports: PortAllocator::new(
                cfg.ios.port_range,
                probe.clone(),
                Platform::Ios,
                leases.clone(),
            ),
            flutter_android_ports: PortAllocator::new(
                cfg.flutter.port_range,
                probe.clone(),
                Platform::Android,
                leases.clone(),
            ),
            flutter_ios_ports: PortAllocator::new(
                cfg.flutter.port_range,
                probe,
                Platform::Ios,
                leases.clone(),
            ),
            leases,
            device_leases: Mutex::new(HashMap::new()),
            client: Mutex::new(None),
            wda: crate::wda::from_config(&cfg.ios, runner.clone()),
            cfg,
            runner,
            sessions: Mutex::new(HashMap::new()),
            helpers: Mutex::new(HashMap::new()),
            auto_unlock_failed: Mutex::new(HashSet::new()),
            poll: Duration::from_millis(500),
            forward_grace: Duration::from_secs(3),
            tree_retry_delay: Duration::from_millis(1500),
            unlock_delay_override: None,
        }
    }

    fn sessions(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<Session>>> {
        self.sessions.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn device_leases(&self) -> std::sync::MutexGuard<'_, HashMap<String, DeviceLease>> {
        self.device_leases.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn holds(&self, device: &str) -> bool {
        self.device_leases().contains_key(device)
    }

    /// Records the MCP client (name and version) in future device leases.
    pub fn set_client(&self, client: Option<String>) {
        *self.client.lock().unwrap_or_else(|p| p.into_inner()) = client;
    }

    /// Cleans up leases left behind by dead server processes (their forwards,
    /// forwarders and helper launchers). Returns what was reaped.
    pub async fn reap_stale(&self) -> Vec<String> {
        self.leases.sweep().await
    }

    async fn lease_status(&self, device: &str) -> Value {
        if self.holds(device) {
            json!({"state": "leased_by_me"})
        } else {
            self.leases.status(device).await
        }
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
        let reaped = self.reap_stale().await;
        let android = match self.adb.devices().await {
            Ok(d) => {
                let mut out = Vec::new();
                for d in d {
                    let lease = self.lease_status(&d.serial).await;
                    let mut v =
                        json!({"id": d.serial, "state": d.state, "model": d.model, "lease": lease});
                    // Installed vs pinned UiA2 helper (only reachable devices).
                    if d.state == "device" {
                        v["helper"] =
                            provision::status(&self.adb, &self.cfg.android, &d.serial).await;
                    }
                    out.push(v);
                }
                json!(out)
            }
            Err(e) => json!({"error": e}),
        };
        let ios = match self.ios_udids().await {
            Ok(u) => {
                // iOS version and, when Xcode launches WDA, whether the
                // selected Xcode can test it.
                let xcodebuild = (self.cfg.ios.wda.backend(&self.cfg.ios.wda_launch_command)
                    == crate::config::WdaBackend::Xcodebuild)
                    .then_some(self.cfg.ios.wda.xcodebuild.as_str());
                let fields =
                    crate::wda::support::list_fields(self.runner.as_ref(), xcodebuild, &u).await;
                let mut out = Vec::new();
                for (id, f) in u.into_iter().zip(fields) {
                    let lease = self.lease_status(&id).await;
                    out.push(json!({"id": id, "lease": lease,
                        "os_version": f["os_version"], "xcode_supported": f["xcode_supported"]}));
                }
                json!(out)
            }
            Err(e) => json!({"error": e}),
        };
        let sessions: Vec<Value> = self
            .sessions()
            .values()
            .map(|s| json!({"device": s.device, "platform": s.platform, "host_port": s.host_port}))
            .collect();
        let mut v = json!({"android": android, "ios": ios, "sessions": sessions});
        if !reaped.is_empty() {
            v["reaped_stale_leases"] = json!(reaped);
        }
        Ok(v)
    }

    /// Connected devices matching the optional platform / model filter
    /// (model: case-insensitive substring of the adb model; iOS devices have
    /// no model here, so a model filter selects Android only).
    async fn candidates(
        &self,
        platform: Option<Platform>,
        model: Option<&str>,
    ) -> Vec<(String, Platform)> {
        let norm = |s: &str| s.to_ascii_lowercase().replace(' ', "_");
        let mut all = Vec::new();
        if platform != Some(Platform::Ios)
            && let Ok(devices) = self.adb.devices().await
        {
            all.extend(
                devices
                    .into_iter()
                    .filter(|d| d.state == "device")
                    .filter(|d| {
                        model.is_none_or(|m| {
                            d.model
                                .as_deref()
                                .is_some_and(|dm| norm(dm).contains(&norm(m)))
                        })
                    })
                    .map(|d| (d.serial, Platform::Android)),
            );
        }
        if platform != Some(Platform::Android) && model.is_none() {
            all.extend(
                self.ios_udids()
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .map(|u| (u, Platform::Ios)),
            );
        }
        all
    }

    /// Takes this process's lease on `device` (a no-op if already held).
    async fn lease(&self, device: &str, platform: Platform, wait: bool) -> Result<()> {
        if self.holds(device) {
            return Ok(());
        }
        let client = self
            .client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let l = self
            .leases
            .acquire_device(device, platform, client, wait)
            .await?;
        self.device_leases().insert(device.to_string(), l);
        Ok(())
    }

    fn release_lease(&self, device: &str) {
        self.device_leases().remove(device);
    }

    /// Picks the device for a new session and leases it. With no `device`,
    /// the first connected device matching `platform` / `model` that no
    /// other process holds is used.
    async fn lease_new(
        &self,
        device: Option<String>,
        platform: Option<Platform>,
        model: Option<String>,
    ) -> Result<(String, Platform)> {
        if device.is_some() {
            let (d, p) = self.resolve_new(device, platform).await?;
            self.lease(&d, p, true).await?;
            return Ok((d, p));
        }
        let all = self.candidates(platform, model.as_deref()).await;
        if let [(d, p)] = all.as_slice() {
            self.lease(d, *p, true).await?;
            return Ok((d.clone(), *p));
        }
        if all.is_empty() {
            return Err(ToolError::transport(
                code::COMMAND_FAILED,
                match &model {
                    Some(m) => format!("no connected device matches model {m:?}"),
                    None => "no connected device found".into(),
                },
            )
            .with_hint("Check `adb devices` / `idevice_id -l`, or pass device explicitly."));
        }
        let mut busy = Vec::new();
        for (d, p) in &all {
            if self.holds(d) {
                busy.push(format!("{d} has a session in this server"));
                continue;
            }
            match self.lease(d, *p, false).await {
                Ok(()) => return Ok((d.clone(), *p)),
                Err(e) if e.code == code::DEVICE_BUSY => busy.push(e.message),
                Err(e) => return Err(e),
            }
        }
        Err(ToolError::app(
            code::DEVICE_BUSY,
            format!("every matching device is in use: {}", busy.join("; ")),
        )
        .with_hint(
            "Pass `device` to pick one (end_session first if it is yours), wait and retry, or connect another device.",
        ))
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
            verify_timeout: self.unlock_delay(self.cfg.android.unlock_verify_timeout_ms),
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
            settle_delay: self.unlock_delay(self.cfg.ios.unlock_settle_ms),
            key_delay: self.unlock_delay(self.cfg.ios.unlock_key_delay_ms),
            verify_timeout: self
                .unlock_delay(self.cfg.ios.unlock_verify_timeout_secs.saturating_mul(1000)),
            wake_key: self.cfg.ios.unlock_wake_key.clone(),
            prompt_key: self.cfg.ios.unlock_prompt_key.clone(),
            wake: self.cfg.ios.wake,
            wda,
            guard: self.unlock_guard(udid),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn start_session(
        &self,
        device: Option<String>,
        platform: Option<Platform>,
        model: Option<String>,
        app_id: Option<String>,
        port: Option<u16>,
        launch_helper: bool,
    ) -> Result<Value> {
        let (device, platform) = self.lease_new(device, platform, model).await?;
        let r = self
            .start_leased(device.clone(), platform, app_id, port, launch_helper)
            .await;
        if r.is_err() {
            // No session is left on the device (a replaced one is gone too).
            self.release_lease(&device);
        }
        r
    }

    async fn start_leased(
        &self,
        device: String,
        platform: Platform,
        app_id: Option<String>,
        port: Option<u16>,
        launch_helper: bool,
    ) -> Result<Value> {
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
                    let host_port = self.android_ports.allocate(&device, preferred).await?;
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
                    // A provisioned simulator WDA keeps listening on the
                    // host port it was launched with.
                    let preferred = preferred.or(procs.wda_port).or_else(|| {
                        self.cfg
                            .ios
                            .forward_command
                            .is_empty()
                            .then_some(self.cfg.ios.wda_device_port)
                    });
                    let host_port = self.ios_ports.allocate(&device, preferred).await?;
                    let mut t = self.ios_transport();
                    t.locked_unlock = self.ios_launch_unlock(&device);
                    let client = match t.setup(&device, host_port, launch_helper, &mut procs).await
                    {
                        Ok(c) => c,
                        Err(e) => {
                            self.put_procs(&device, procs);
                            self.ios_ports.release(&device);
                            return Err(e);
                        }
                    };
                    let forwarder = self.leases.identify(procs.forwarder_pid()).await;
                    self.ios_ports.set_forwarder(&device, forwarder);
                    let unlocker = Arc::new(self.ios_unlocker(&device, Some(client.clone())));
                    (host_port, Arc::new(IosWdaDriver::new(client)), unlocker)
                }
            };
        let helper = self.leases.identify(procs.helper_pid()).await;
        self.put_procs(&device, procs);
        let session = Arc::new(Session {
            device: device.clone(),
            platform,
            host_port,
            driver,
            unlocker,
            flutter: FlutterContext::new(self.cfg.flutter.clone()),
        });
        // Before the app launches: a locked phone is reported (or, opted in,
        // unlocked) so the agent does not read the lock screen as the app.
        let lock = self.lock_check(&device, &session.unlocker).await;
        // On an iOS device the VM service URI is only printed at launch, so
        // the syslog is read while the app starts.
        let (started, captured) = tokio::join!(
            session.driver.start_session(app_id.as_deref()),
            self.launch_capture(&session, app_id.is_some())
        );
        let session_id = match started {
            Ok(id) => id,
            Err(e) => {
                // Undo the forward / port (and any helper session that was
                // created before e.g. the app launch failed).
                let _ = self.close(&session, false).await;
                return Err(e);
            }
        };
        self.detect_flutter(&session, app_id.clone(), app_id.is_some(), captured)
            .await;
        let flutter = if app_id.is_some() {
            session.flutter.report().await
        } else {
            start_flutter_block(session.flutter.status().await)
        };
        self.sessions().insert(device.clone(), session);
        if let Some(l) = self.device_leases().get_mut(&device)
            && let Err(e) = l.update(|r| {
                r.session_id = Some(session_id.clone());
                r.host_port = Some(host_port);
                r.helper = helper;
            })
        {
            tracing::warn!(error = %e, "updating device lease record failed");
        }
        let mut v = json!({
            "device": device,
            "platform": platform,
            "host_port": host_port,
            "session_id": session_id,
            "app_id": app_id,
        });
        lock.merge_into(&mut v, &device, None);
        v["flutter"] = flutter;
        Ok(v)
    }

    /// Reads the lock state; with `auto_unlock_on_start` and a PIN configured
    /// for the device, unlocks a locked one. Never fails: an unreadable state
    /// is `locked: null`.
    async fn lock_check(&self, device: &str, u: &Arc<dyn PinUnlocker>) -> LockState {
        let locked = match u.is_locked().await {
            Ok(l) => l,
            Err(e) => {
                tracing::debug!(error = %e, "lock state unavailable");
                return LockState::default();
            }
        };
        if !locked {
            self.auto_unlock_ok(device);
            return LockState {
                locked: Some(false),
                ..Default::default()
            };
        }
        let dev = self.cfg.device(device);
        let pin = match (dev.auto_unlock_on_start, dev.pin) {
            (true, Some(p)) => p,
            _ => {
                return LockState {
                    locked: Some(true),
                    ..Default::default()
                };
            }
        };
        if self.auto_unlock_paused(device) {
            return LockState {
                locked: Some(true),
                auto_unlocked: false,
                error: Some(
                    ToolError::app(
                        code::UNLOCK_FAILED,
                        "automatic unlock is paused: an earlier auto_unlock_on_start attempt on this \
                         device failed, so the configured PIN is not typed again automatically",
                    )
                    .with_hint(
                        "Check the PIN and the screen (screenshot), then call unlock_device; automatic \
                         unlocking resumes once the device has been seen unlocked.",
                    ),
                ),
            };
        }
        let r = match Pin::new(pin) {
            Ok(pin) => u.unlock(&pin).await,
            Err(e) => Err(e),
        };
        match r {
            Ok(o) => {
                if o.locked_after == Some(false) {
                    self.auto_unlock_ok(device);
                }
                LockState {
                    // Unknown after typing: not claimed as unlocked.
                    locked: o.locked_after,
                    auto_unlocked: o.locked_after == Some(false),
                    error: None,
                }
            }
            Err(e) => {
                self.auto_unlock_failed
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(device.to_string());
                LockState {
                    locked: Some(true),
                    auto_unlocked: false,
                    error: Some(e),
                }
            }
        }
    }

    /// The device was seen unlocked: automatic unlocking may type again.
    fn auto_unlock_ok(&self, device: &str) {
        self.auto_unlock_failed
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(device);
    }

    fn auto_unlock_paused(&self, device: &str) -> bool {
        self.auto_unlock_failed
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(device)
    }

    // ---- Flutter VM service ------------------------------------------------

    fn ios_is_simulator(&self) -> bool {
        // No forwarder = WebDriverAgent (and the VM service) on the host's loopback.
        self.cfg.ios.forward_command.is_empty()
    }

    /// Reads an iOS device's syslog while an app launches (`None` elsewhere).
    async fn launch_capture(&self, s: &Session, launching: bool) -> Option<String> {
        if !launching
            || !self.cfg.flutter.enabled
            || s.platform != Platform::Ios
            || self.ios_is_simulator()
        {
            return None;
        }
        let cmd = self.ios_log_cmd(&self.cfg.flutter.ios_device_log_command, &s.device)?;
        let window = Duration::from_millis(self.cfg.flutter.discovery_timeout_ms);
        let cmd = cmd.capture(window, Some("listening on"));
        match self.runner.run(&cmd).await {
            Ok(o) => Some(o.stdout),
            Err(e) => {
                tracing::debug!(error = %e, "iOS syslog capture failed");
                Some(String::new())
            }
        }
    }

    fn ios_log_cmd(&self, template: &[String], udid: &str) -> Option<Cmd> {
        let t = crate::config::expand(template, &[("udid", udid)]);
        let (program, args) = t.split_first()?;
        Some(Cmd::new(program.clone(), args.to_vec()))
    }

    /// The foreground app's package / bundle id.
    async fn foreground_app(&self, s: &Session) -> Option<(String, Option<u32>)> {
        let v = s.driver.active_app().await.ok()?;
        let app = v["package"].as_str().or_else(|| v["bundleId"].as_str())?;
        Some((app.to_string(), v["pid"].as_u64().map(|p| p as u32)))
    }

    async fn teardown_flutter_forward(&self, s: &Session, f: Forward) {
        match f {
            Forward::None => {}
            Forward::Adb { serial, host_port } => {
                if let Err(e) = self.adb.remove_forward(&serial, host_port).await {
                    tracing::warn!(error = %e, "removing VM service forward failed");
                }
                self.flutter_android_ports.release(&s.device);
            }
            Forward::Proc { mut proc, .. } => {
                proc.kill();
                self.flutter_ios_ports.release(&s.device);
            }
        }
    }

    /// Looks for the app's Dart VM service and connects to it. Never fails:
    /// without one, the session silently stays on the native path and the
    /// reason is recorded for `capabilities`.
    async fn detect_flutter(
        &self,
        s: &Session,
        app: Option<String>,
        launched: bool,
        captured: Option<String>,
    ) {
        if !self.cfg.flutter.enabled {
            return;
        }
        let _detecting = s.flutter.detect_guard().await;
        let old = s.flutter.take_forward().await;
        self.teardown_flutter_forward(s, old).await;
        let fg = self.foreground_app(s).await;
        let (app, pid) = match (app, fg) {
            (Some(a), Some((f, pid))) if a == f => (a, pid),
            (Some(a), _) => (a, None),
            (None, Some((f, pid))) => (f, pid),
            (None, None) => {
                let _ = s
                    .flutter
                    .set_unavailable(
                        None,
                        Mode::Unknown,
                        "no app under test known (pass app_id to start_session, or call get_active_app \
                         with the app in the foreground)",
                    )
                    .await;
                return;
            }
        };
        let found = match s.platform {
            Platform::Android => self.android_vm_uri(&s.device, &app, launched).await,
            Platform::Ios => {
                self.ios_vm_uri(&s.device, &app, pid, launched, captured)
                    .await
            }
        };
        let uri = match found {
            Ok(u) => u,
            Err((mode, reason)) => {
                let _ = s.flutter.set_unavailable(Some(app), mode, reason).await;
                return;
            }
        };
        if let Err(e) = self.attach_flutter(s, app.clone(), uri).await {
            let _ = s
                .flutter
                .set_unavailable(
                    Some(app),
                    Mode::Unknown,
                    format!("could not forward the VM service: {}", e.message),
                )
                .await;
        }
    }

    async fn attach_flutter(&self, s: &Session, app: String, uri: VmUri) -> Result<()> {
        let (host_port, forward, scale) = match s.platform {
            Platform::Android => {
                let host = self.flutter_android_ports.allocate(&s.device, None).await?;
                if let Err(e) = self.adb.forward(&s.device, host, uri.port).await {
                    self.flutter_android_ports.release(&s.device);
                    return Err(e);
                }
                let scale = match self.adb.shell(&s.device, ["wm", "density"]).await {
                    Ok(o) => discovery::parse_wm_density(&o.stdout).unwrap_or(1.0),
                    Err(_) => 1.0,
                };
                let f = Forward::Adb {
                    serial: s.device.clone(),
                    host_port: host,
                };
                (host, f, scale)
            }
            Platform::Ios if self.ios_is_simulator() => (uri.port, Forward::None, 1.0),
            Platform::Ios => {
                let host = self.flutter_ios_ports.allocate(&s.device, None).await?;
                let t = crate::config::expand(
                    &self.cfg.ios.forward_command,
                    &[
                        ("udid", &s.device),
                        ("host_port", &host.to_string()),
                        ("device_port", &uri.port.to_string()),
                    ],
                );
                let (program, args) = t.split_first().expect("non-empty forward_command");
                let proc = match self
                    .runner
                    .spawn(&Cmd::new(program.clone(), args.to_vec()))
                    .await
                {
                    Ok(p) => p,
                    Err(e) => {
                        self.flutter_ios_ports.release(&s.device);
                        return Err(e);
                    }
                };
                let pid = self.leases.identify(proc.pid()).await;
                self.flutter_ios_ports.set_forwarder(&s.device, pid);
                // Give the forwarder a moment to listen.
                tokio::time::sleep(self.forward_grace.min(Duration::from_millis(500))).await;
                (
                    host,
                    Forward::Proc {
                        host_port: host,
                        proc,
                    },
                    1.0,
                )
            }
        };
        let endpoint = format!("127.0.0.1:{host_port} (device port {})", uri.port);
        // On success this is the forward it replaced (none: detection holds
        // the lock and took it first); on failure, the new one.
        let stale = match s
            .flutter
            .attach(Some(app), &uri.ws_url(host_port), endpoint, forward, scale)
            .await
        {
            Ok(old) | Err(old) => old,
        };
        self.teardown_flutter_forward(s, stale).await;
        Ok(())
    }

    /// VM service URI from `adb logcat` for the app's pid.
    async fn android_vm_uri(
        &self,
        serial: &str,
        app: &str,
        launched: bool,
    ) -> std::result::Result<VmUri, (Mode, String)> {
        let pkg = app.split('/').next().unwrap_or(app);
        let start = std::time::Instant::now();
        let timeout = Duration::from_millis(if launched {
            self.cfg.flutter.discovery_timeout_ms
        } else {
            0
        });
        let poll = Duration::from_millis(250);
        let mut pid = None;
        let mut log = String::new();
        let mut engine_seen: Option<std::time::Instant> = None;
        let mut pid_seen = start;
        loop {
            if pid.is_none() {
                pid = self
                    .adb
                    .shell(serial, ["pidof", pkg])
                    .await
                    .ok()
                    .and_then(|o| discovery::parse_pid(&o.stdout));
                pid_seen = std::time::Instant::now();
            }
            if let Some(p) = pid {
                let cmd = Cmd::new(
                    self.cfg.android.adb.clone(),
                    [
                        "-s",
                        serial,
                        "logcat",
                        "-d",
                        "-v",
                        "threadtime",
                        "--pid",
                        &p.to_string(),
                    ],
                );
                if let Ok(o) = crate::runner::run_ok(self.runner.as_ref(), &cmd).await {
                    log = o.stdout;
                }
                if let Some(u) = discovery::find_last(&log, Some(p)) {
                    return Ok(u);
                }
                // The URI comes right after the engine loads: stop early for
                // a non-Flutter app (no engine 2 s after the process
                // appeared; a cold start can take a while to load it) or a
                // release build (engine up for 2 s, still no URI).
                if discovery::shows_flutter_engine(&log) {
                    let seen = *engine_seen.get_or_insert_with(std::time::Instant::now);
                    if seen.elapsed() >= Duration::from_millis(2000) {
                        break;
                    }
                } else if pid_seen.elapsed() >= Duration::from_millis(2000) {
                    break;
                }
            }
            if start.elapsed() >= timeout {
                break;
            }
            tokio::time::sleep(poll).await;
        }
        Err(match pid {
            None => (Mode::Unknown, format!("{pkg} is not running")),
            Some(_) if discovery::shows_flutter_engine(&log) => (
                Mode::Release,
                format!(
                    "{pkg} runs a Flutter engine but printed no Dart VM service URI: a release build \
                     (no VM service). Native semantics only; add Semantics(identifier: …) for stable ids"
                ),
            ),
            Some(_) if launched => (
                Mode::NotFlutter,
                format!("no Flutter engine in {pkg}'s log"),
            ),
            Some(_) => (
                Mode::Unknown,
                format!(
                    "no Dart VM service URI in the log for {pkg} (log rotated, release build or not \
                     Flutter); relaunch it with launch_app to detect it"
                ),
            ),
        })
    }

    /// VM service URI from the simulator log, or a syslog capture taken
    /// during the launch on a device.
    async fn ios_vm_uri(
        &self,
        udid: &str,
        app: &str,
        pid: Option<u32>,
        launched: bool,
        captured: Option<String>,
    ) -> std::result::Result<VmUri, (Mode, String)> {
        if !self.ios_is_simulator() {
            let Some(log) = captured else {
                return Err((
                    Mode::Unknown,
                    format!(
                        "an iOS device prints the VM service URI only when {app} launches; call launch_app \
                         (or start_session with app_id) to detect it"
                    ),
                ));
            };
            // The capture holds only lines from the launch window, but other
            // apps may print a URI too: with a known pid, only its line counts.
            let hit = match pid {
                Some(p) => discovery::find_last(&log, Some(p)),
                None => discovery::find_last(&log, None),
            };
            return hit.ok_or_else(|| {
                    (
                        Mode::Unknown,
                        format!(
                            "no Dart VM service URI in the device syslog while {app} launched: a release \
                             build or not a Flutter app (or flutter.ios_device_log_command is not available)"
                        ),
                    )
                });
        }
        // A simulator app's bundle is on this host: no Flutter.framework, no
        // need to search the log.
        let container = Cmd::new("xcrun", ["simctl", "get_app_container", udid, app]);
        if let Ok(o) = crate::runner::run_ok(self.runner.as_ref(), &container).await {
            let dir = std::path::Path::new(o.stdout.trim());
            if dir.is_dir() && !dir.join("Frameworks/Flutter.framework").exists() {
                return Err((
                    Mode::NotFlutter,
                    format!("{app} has no Flutter.framework (not a Flutter app)"),
                ));
            }
        }
        // The log spans every app on the simulator: without the app's pid
        // another Flutter app's URI could be taken, so look the pid up.
        let pid = match pid {
            Some(p) => p,
            None => {
                let list = Cmd::new("xcrun", ["simctl", "spawn", udid, "launchctl", "list"]);
                let found = crate::runner::run_ok(self.runner.as_ref(), &list)
                    .await
                    .ok()
                    .and_then(|o| discovery::parse_launchctl_pid(&o.stdout, app));
                match found {
                    Some(p) => p,
                    None => {
                        return Err((
                            Mode::Unknown,
                            format!(
                                "{app} is not running on the simulator (no pid), so its VM service URI \
                                 cannot be told apart from other apps'; launch it with launch_app"
                            ),
                        ));
                    }
                }
            }
        };
        let Some(cmd) = self.ios_log_cmd(&self.cfg.flutter.ios_simulator_log_command, udid) else {
            return Err((
                Mode::Unknown,
                "flutter.ios_simulator_log_command is empty".into(),
            ));
        };
        let start = std::time::Instant::now();
        let timeout = Duration::from_millis(if launched {
            self.cfg.flutter.discovery_timeout_ms
        } else {
            0
        });
        loop {
            if let Ok(o) = crate::runner::run_ok(self.runner.as_ref(), &cmd).await
                && let Some(u) = discovery::find_last(&o.stdout, Some(pid))
            {
                return Ok(u);
            }
            if start.elapsed() >= timeout {
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        Err((
            Mode::Unknown,
            format!(
                "no Dart VM service URI in the simulator log for {app}: a release build or not a Flutter app"
            ),
        ))
    }

    fn android_transport(&self) -> AndroidTransport {
        AndroidTransport {
            adb: self.adb.clone(),
            cfg: self.cfg.android.clone(),
            poll: self.poll,
            pins: self
                .cfg
                .devices
                .iter()
                .filter_map(|(id, d)| Some((id.clone(), d.pin.clone()?)))
                .collect(),
            unlock_step_delay: self.unlock_delay(self.cfg.android.unlock_step_delay_ms),
        }
    }

    fn ios_transport(&self) -> IosTransport {
        IosTransport {
            runner: self.runner.clone(),
            cfg: self.cfg.ios.clone(),
            poll: self.poll,
            forward_grace: self.forward_grace,
            provisioner: self.wda.clone(),
            locked_unlock: None,
        }
    }

    /// The ESP32 unlocker plus the configured PIN, used when XCTest reports
    /// the phone locked while launching WDA (no PIN configured = none).
    fn ios_launch_unlock(&self, udid: &str) -> Option<crate::transport::LaunchUnlock> {
        let pin = Pin::new(self.cfg.device(udid).pin?).ok()?;
        Some(crate::transport::LaunchUnlock {
            unlocker: Arc::new(self.ios_unlocker(udid, None)),
            pin,
        })
    }

    /// The persisted failed-unlock guard of a device (`crate::unlock::guard`).
    fn unlock_guard(&self, udid: &str) -> crate::unlock::guard::UnlockGuard {
        crate::unlock::guard::UnlockGuard::new(
            self.leases.reg.root(),
            udid,
            Duration::from_secs(self.cfg.ios.unlock_failure_cooldown_mins.saturating_mul(60)),
        )
    }

    pub async fn end_session(&self, device: Option<&str>, stop_helper: bool) -> Result<Value> {
        let s = self.session(device)?;
        self.sessions().remove(&s.device);
        let ended = self.close(&s, stop_helper).await;
        self.release_lease(&s.device);
        Ok(json!({
            "device": s.device,
            "helper_stopped": stop_helper,
            "session_delete": match ended { Ok(()) => json!("ok"), Err(e) => json!(e) },
        }))
    }

    /// Frees a device lease. This server's own lease ends its session (like
    /// `end_session`); another live process's lease needs `force`, which
    /// terminates that server process. Stale leases are always cleaned up.
    pub async fn release_device(&self, device: &str, force: bool) -> Result<Value> {
        if self.holds(device) {
            let ended = if self.sessions().contains_key(device) {
                Some(self.end_session(Some(device), false).await?)
            } else {
                self.release_lease(device);
                None
            };
            return Ok(
                json!({"device": device, "released": true, "was": "leased_by_me", "ended_session": ended}),
            );
        }
        self.leases.force_release(device, force).await
    }

    /// Deletes the helper session, tears down the forward and releases the
    /// host port. Returns the result of the helper session delete.
    async fn close(&self, s: &Session, stop_helper: bool) -> Result<()> {
        {
            // Waits for a detection in flight, so it cannot re-attach a
            // forward after this teardown.
            let _detecting = s.flutter.detect_guard().await;
            let f = s.flutter.take_forward().await;
            self.teardown_flutter_forward(s, f).await;
        }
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
                self.ios_transport().teardown(stop_helper, &mut procs).await;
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
        filter: Option<Filter>,
        source: UiSource,
    ) -> Result<Value> {
        let s = self.session(device)?;
        s.flutter.auto_wait().await;
        let mut fallback_note = None;
        if source == UiSource::Flutter {
            if raw || filter.is_some() {
                return Err(ToolError::invalid(
                    "raw and filter_by apply to the native tree; for Flutter use find_elements with \
                     flutter_key / flutter_type / flutter_text",
                ));
            }
            if s.flutter.connected().await {
                let mut out = s.flutter.tree().await?;
                out.push_str(&format!(
                    "\n(flutter widget tree; rects are global in {}; tap them through find_elements ids or x/y)",
                    match s.platform {
                        Platform::Android => "device pixels",
                        Platform::Ios => "points",
                    }
                ));
                return Ok(Value::String(out));
            }
            fallback_note = Some(format!(
                "\n(flutter source unavailable: {}. Showing the native semantics tree.)",
                s.flutter.note().await
            ));
        }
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
        if let Some(f) = filter {
            let hits = uitree::filter(&nodes, &f);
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
        if let Some(n) = fallback_note {
            out.push_str(&n);
        }
        Ok(Value::String(out))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn find_elements(
        &self,
        device: Option<&str>,
        by: Locator,
        value: &str,
        m: TextMatch,
        describe: bool,
        limit: usize,
    ) -> Result<Value> {
        if !m.is_exact()
            && !matches!(
                by,
                Locator::Text | Locator::AccessibilityId | Locator::FlutterText
            )
        {
            return Err(ToolError::invalid(
                "match / ignore_case apply to by: text and accessibility_id only",
            )
            .with_hint("Use by: text (text or label) or accessibility_id (label) with match: prefix / contains."));
        }
        let s = self.session(device)?;
        s.flutter.auto_wait().await;
        let mut fallback = None;
        let by = match by.flutter() {
            Some(_) if !m.is_exact() && s.flutter.connected().await => {
                return Err(ToolError::invalid(
                    "flutter_text matches the widget text exactly; match / ignore_case apply to the native tree",
                )
                .with_hint("Use by: text with match: prefix / contains (native semantics), or the exact flutter_text."));
            }
            Some(f) if s.flutter.connected().await => {
                return s.flutter.find(f, value, limit).await;
            }
            Some(_) => match by.native_fallback() {
                Some(native) => {
                    fallback = Some(
                        json!({"source": "native", "locator": native, "reason": s.flutter.note().await}),
                    );
                    native
                }
                None => {
                    let reason = s.flutter.reason().await;
                    return Err(ToolError::app(
                        code::UNSUPPORTED,
                        format!("flutter_type needs the Flutter VM service: {reason}"),
                    )
                    .with_hint("Use class / text / id against the native tree."));
                }
            },
            None => by,
        };
        let ids = s.driver.find_elements(by, value, m).await?;
        let relaxable = matches!(by, Locator::Text | Locator::AccessibilityId);
        // One page source serves every element description and the hint.
        let nodes = if (describe && !ids.is_empty()) || (ids.is_empty() && relaxable) {
            match s.driver.source().await {
                Ok(xml) => uitree::parse_all(&xml).ok(),
                Err(e) => {
                    tracing::debug!(error = %e, "page source for element details failed");
                    None
                }
            }
        } else {
            None
        };
        let mut elements = Vec::new();
        for id in ids.iter().take(limit) {
            if describe {
                let text = s.driver.element_text(id).await.ok();
                let rect = s.driver.element_rect(id).await.ok();
                let details = self
                    .element_details(
                        &s,
                        id,
                        rect.as_ref(),
                        text.as_deref(),
                        nodes.as_deref(),
                        Some((by, value, m)),
                    )
                    .await;
                let mut e = json!({"id": id, "text": text, "rect": rect});
                merge(&mut e, details);
                elements.push(e);
            } else {
                elements.push(json!({"id": id}));
            }
        }
        let mut v = json!({"count": ids.len(), "elements": elements});
        if ids.is_empty()
            && relaxable
            && let Some(nodes) = &nodes
            && let Some((suggestion, hint)) = relaxed_hint(nodes, s.platform, by, value, m)
        {
            v["hint"] = json!(hint);
            v["suggestion"] = suggestion;
        }
        if let Some(f) = fallback {
            v["fallback"] = f;
        }
        Ok(v)
    }

    /// Label, identifier, class and state flags of a native element: from
    /// the page source node at its rect when that is unambiguous, else read
    /// as attributes.
    async fn element_details(
        &self,
        s: &Session,
        id: &str,
        rect: Option<&Rect>,
        text: Option<&str>,
        nodes: Option<&[Node]>,
        locator: Option<(Locator, &str, TextMatch)>,
    ) -> Value {
        if let (Some(nodes), Some(r)) = (nodes, rect)
            && let Some(n) = uitree::lookup(nodes, rect_key(r), text, locator)
        {
            return n.summary();
        }
        self.element_attributes(s, id).await
    }

    /// [`element_details`](Self::element_details) read attribute by attribute.
    async fn element_attributes(&self, s: &Session, id: &str) -> Value {
        let (label, ident, class, flags): (&str, &str, &str, &[&str]) = match s.platform {
            Platform::Android => (
                "content-desc",
                "resource-id",
                "class",
                &["clickable", "checked", "selected", "focused"],
            ),
            Platform::Ios => ("label", "name", "type", &["selected"]),
        };
        let attr = |name: &'static str| {
            let d = s.driver.clone();
            let id = id.to_string();
            async move { d.element_attribute(&id, name).await.ok() }
        };
        let text = |v: Option<Value>| {
            v.and_then(|v| v.as_str().map(str::to_string))
                .filter(|v| !v.trim().is_empty())
        };
        let truthy = |v: &Option<Value>| {
            matches!(v, Some(Value::Bool(true)))
                || v.as_ref().and_then(Value::as_str) == Some("true")
        };
        let mut out = serde_json::Map::new();
        if let Some(c) = text(attr(class).await) {
            out.insert("class".into(), json!(c));
        }
        let label = text(attr(label).await);
        let ident = text(attr(ident).await).filter(|i| Some(i) != label.as_ref());
        if let Some(l) = label {
            out.insert("label".into(), json!(l));
        }
        if let Some(i) = ident {
            out.insert("identifier".into(), json!(i));
        }
        let mut set = Vec::new();
        for f in flags {
            if truthy(&attr(f).await) {
                set.push(*f);
            }
        }
        let enabled = attr("enabled").await;
        if enabled.is_some() && !truthy(&enabled) {
            set.push("disabled");
        }
        if !set.is_empty() {
            out.insert("flags".into(), json!(set));
        }
        Value::Object(out)
    }

    pub async fn get_element(
        &self,
        device: Option<&str>,
        id: &str,
        attributes: &[String],
    ) -> Result<Value> {
        let s = self.session(device)?;
        if fl::is_flutter_id(id) {
            let w = s.flutter.widget(id)?;
            return Ok(
                json!({"id": id, "type": w.node.widget_type, "key": w.node.key,
                "text": w.node.text, "rect": w.node.rect, "attributes": {}, "source": "flutter"}),
            );
        }
        s.flutter.auto_wait().await;
        let text = s.driver.element_text(id).await?;
        let rect = s.driver.element_rect(id).await?;
        let nodes = match s.driver.source().await {
            Ok(xml) => uitree::parse_all(&xml).ok(),
            Err(_) => None,
        };
        let details = self
            .element_details(&s, id, Some(&rect), Some(&text), nodes.as_deref(), None)
            .await;
        let mut attrs = serde_json::Map::new();
        for a in attributes {
            attrs.insert(a.clone(), s.driver.element_attribute(id, a).await?);
        }
        let mut v = json!({"id": id, "text": text, "rect": rect});
        merge(&mut v, details);
        v["attributes"] = Value::Object(attrs);
        Ok(v)
    }

    /// Resolves a `flutter:` element target to a coordinate (Tier 1 actions
    /// always go through the native driver).
    fn native_target(s: &Session, target: Target) -> Result<Target> {
        match target {
            Target::Element(id) if fl::is_flutter_id(&id) => {
                let (x, y) = s.flutter.widget(&id)?.center()?;
                Ok(Target::Point(x, y))
            }
            t => Ok(t),
        }
    }

    pub async fn tap(&self, device: Option<&str>, target: Target) -> Result<Value> {
        let s = self.session(device)?;
        if let Target::Element(id) = &target
            && fl::is_flutter_id(id)
            && let Some(f) = s.flutter.widget(id)?.finder
            && s.flutter.driver_tap(&f).await?
        {
            return Ok(json!("ok"));
        }
        match Self::native_target(&s, target)? {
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
        let s = self.session(device)?;
        match id {
            Some(fid) if fl::is_flutter_id(fid) => {
                // Focus the widget with a native tap, then type into the focus.
                let (x, y) = s.flutter.widget(fid)?.center()?;
                s.driver.tap(x, y).await?;
                s.driver.type_text(None, text).await?;
            }
            _ => s.driver.type_text(id, text).await?,
        }
        Ok(json!("ok"))
    }

    pub async fn clear(&self, device: Option<&str>, id: &str) -> Result<Value> {
        if fl::is_flutter_id(id) {
            return Err(ToolError::invalid(
                "clear needs a native element id; find the text field with id / text / class",
            ));
        }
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
        let s = self.session(device)?;
        let target = Self::native_target(&s, target)?;
        s.driver.long_press(target, ms).await?;
        Ok(json!("ok"))
    }

    pub async fn press_key(&self, device: Option<&str>, key: &str) -> Result<Value> {
        self.session(device)?.driver.press_key(key).await?;
        Ok(json!("ok"))
    }

    pub async fn launch_app(&self, device: Option<&str>, app: &str) -> Result<Value> {
        let s = self.session(device)?;
        let lock = self.lock_check(&s.device, &s.unlocker).await;
        let (launched, captured) =
            tokio::join!(s.driver.launch_app(app), self.launch_capture(&s, true));
        launched?;
        let mut v = json!({"launched": app});
        lock.merge_into(&mut v, &s.device, Some(app));
        if self.cfg.flutter.enabled {
            self.detect_flutter(&s, Some(app.to_string()), true, captured)
                .await;
            v["flutter"] = s.flutter.report().await;
        }
        Ok(v)
    }

    pub async fn terminate_app(&self, device: Option<&str>, app: &str) -> Result<Value> {
        let s = self.session(device)?;
        s.driver.terminate_app(app).await?;
        let _detecting = s.flutter.detect_guard().await;
        if s.flutter.app().await.as_deref() == Some(app) {
            let f = s
                .flutter
                .set_unavailable(
                    Some(app.to_string()),
                    Mode::Unknown,
                    format!("{app} was terminated"),
                )
                .await;
            self.teardown_flutter_forward(&s, f).await;
        }
        Ok(json!("ok"))
    }

    /// Foreground app plus `flutter: {available, mode, capabilities}`. A new
    /// foreground app or a lost VM service connection triggers re-detection.
    pub async fn get_active_app(&self, device: Option<&str>) -> Result<Value> {
        let s = self.session(device)?;
        let mut v = s.driver.active_app().await?;
        if !self.cfg.flutter.enabled {
            return Ok(v);
        }
        let fg = v["package"]
            .as_str()
            .or_else(|| v["bundleId"].as_str())
            .map(str::to_string);
        if let Some(fg) = fg
            && (s.flutter.app().await.as_deref() != Some(fg.as_str()) || s.flutter.lost().await)
        {
            self.detect_flutter(&s, Some(fg), false, None).await;
        }
        if v.is_object() {
            v["flutter"] = s.flutter.report().await;
        }
        Ok(v)
    }

    pub async fn screenshot(&self, device: Option<&str>) -> Result<String> {
        let s = self.session(device)?;
        s.flutter.auto_wait().await;
        s.driver.screenshot().await
    }

    /// Waits until the UI settles: no `Flutter.Frame` for `quiet` when the
    /// VM service is connected, else the native page source unchanged across
    /// `flutter.native_idle_samples` samples spanning at least
    /// `quiet` when given, else `max(flutter.idle_quiet_ms,
    /// flutter.native_idle_min_quiet_ms)` (see [`Settle`]).
    pub async fn wait_for_idle(
        &self,
        device: Option<&str>,
        quiet: Option<u64>,
        timeout: Option<u64>,
    ) -> Result<Value> {
        let s = self.session(device)?;
        let explicit_quiet = quiet.map(Duration::from_millis);
        let quiet = Duration::from_millis(quiet.unwrap_or(self.cfg.flutter.idle_quiet_ms));
        let timeout = Duration::from_millis(timeout.unwrap_or(self.cfg.flutter.idle_timeout_ms));
        if let Some(v) = s.flutter.wait_for_idle(quiet, timeout).await? {
            return Ok(v);
        }
        // An explicit quiet_ms is honoured as given (the agent chose its
        // latency); the minimum only raises the configured default.
        let window = explicit_quiet.unwrap_or_else(|| {
            quiet.max(Duration::from_millis(
                self.cfg.flutter.native_idle_min_quiet_ms,
            ))
        });
        let mut settle = Settle::new(self.cfg.flutter.native_idle_samples, window);
        let start = std::time::Instant::now();
        let mut samples = 0u64;
        loop {
            let xml = s.driver.source().await?;
            samples += 1;
            let empty = uitree::parse(&xml)
                .map(|n| uitree::looks_empty(&n))
                .unwrap_or(false);
            let at = start.elapsed();
            let idle = settle.push(xml, empty, at);
            if idle || at >= timeout {
                let mut v = json!({
                    "idle": idle,
                    "source": "native_tree_settle",
                    "samples": samples,
                    "stable_samples": settle.stable(),
                    "stable_ms": settle.stable_for(at).as_millis() as u64,
                    "waited_ms": at.as_millis() as u64,
                    // Re-reads after the first sample (the field before
                    // the multi-sample settle).
                    "polls": samples.saturating_sub(1),
                    "reason": s.flutter.note().await,
                });
                if settle.empty() {
                    v["note"] = json!(
                        "the tree is (nearly) empty: a launch / splash screen, or a screen without \
                         accessibility semantics (it must hold still 3x longer to count as idle)"
                    );
                }
                return Ok(v);
            }
            tokio::time::sleep(settle.interval().min(timeout - at)).await;
        }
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
        // On iOS the unlocker goes through the device's failed-attempt guard
        // (`crate::unlock::guard`), shared with the automatic launch unlock.
        let outcome = u.unlock(&pin).await?;
        if outcome.locked_after == Some(false) {
            self.auto_unlock_ok(&device);
        }
        Ok(json!({"device": device, "outcome": outcome}))
    }
}

/// Lock state found by `start_session` / `launch_app`.
#[derive(Debug, Default)]
struct LockState {
    /// `None`: could not be read.
    locked: Option<bool>,
    /// Unlocked through `auto_unlock_on_start`.
    auto_unlocked: bool,
    /// The automatic unlock failed.
    error: Option<ToolError>,
}

impl LockState {
    /// Adds `locked` (and a hint / warning when locked) to a response.
    /// `launched`: the app `launch_app` started.
    fn merge_into(&self, v: &mut Value, device: &str, launched: Option<&str>) {
        v["locked"] = json!(self.locked);
        if self.auto_unlocked {
            v["auto_unlocked"] = json!(true);
        }
        if let Some(e) = &self.error {
            v["auto_unlock_error"] = json!(e);
        }
        if self.locked != Some(true) {
            return;
        }
        let what = match launched {
            Some(app) => format!("{app} started behind the lock screen, so"),
            None => "the device is locked, so".into(),
        };
        let msg = format!(
            "{what} get_ui_tree / find_elements see the lock screen, not the app. Call unlock_device \
             (configured PIN, or pass pin){}. To unlock automatically, set auto_unlock_on_start = true \
             and pin under [devices.\"{device}\"] in the config.",
            if launched.is_some() {
                " and launch_app again"
            } else {
                ""
            }
        );
        v[if launched.is_some() {
            "warning"
        } else {
            "lock_hint"
        }] = json!(msg);
    }
}

/// `start_session`'s `flutter` block when no `app_id` was given: detection
/// ran on whatever app was in the foreground, so a fallback is reported
/// compactly and labelled, without hints meant for an app under test.
fn start_flutter_block(mut status: Value) -> Value {
    let scope = "foreground app at session start (no app_id given)";
    if status["available"] == json!(true) {
        status["scope"] = json!(scope);
        return status;
    }
    json!({
        "available": false,
        "scope": scope,
        "foreground_app": status["app"],
        "mode": status["mode"],
        "note": "Flutter is detected for the app under test when launch_app (or start_session with \
                 app_id) starts it.",
    })
}

/// Copies the fields of object `extra` into object `v`.
fn merge(v: &mut Value, extra: Value) {
    if let (Some(v), Value::Object(extra)) = (v.as_object_mut(), extra) {
        v.extend(extra);
    }
}

/// A helper rect as the `[x, y, w, h]` key of page source nodes.
fn rect_key(r: &Rect) -> [i64; 4] {
    [r.x, r.y, r.width, r.height].map(|f| f.round() as i64)
}

/// When `by`/`value` under `m` found nothing: the least relaxed match mode
/// that finds something in `nodes`, as `(suggestion, hint)`.
///
/// Mirrors the driver locators, so the suggested retry finds the same nodes:
/// on Android `accessibility_id` is content-desc only (the local
/// `get_ui_tree` filter also accepts the resource-id).
fn relaxed_hint(
    nodes: &[Node],
    platform: Platform,
    by: Locator,
    value: &str,
    m: TextMatch,
) -> Option<(Value, String)> {
    m.relaxations().into_iter().find_map(|r| {
        let mut hits = uitree::find(nodes, by, value, r);
        if platform == Platform::Android && by == Locator::AccessibilityId {
            hits.retain(|n| n.label.as_deref().is_some_and(|l| r.matches(l, value)));
        }
        let first = hits.first()?;
        let examples: Vec<&str> = hits.iter().filter_map(|n| n.display()).take(3).collect();
        let mode = serde_json::to_value(r.mode).unwrap_or_default();
        let mut args = format!("match: {}", mode.as_str().unwrap_or_default());
        if r.ignore_case {
            args.push_str(", ignore_case: true");
        }
        let hint = format!(
            "0 matches where the {} {} {value:?}; {} element{} {} it (e.g. {:?}): retry with {args}.",
            match by {
                Locator::AccessibilityId => "label",
                _ => "text / label",
            },
            m.describe(),
            hits.len(),
            if hits.len() == 1 { "" } else { "s" },
            r.describe(),
            first.display().unwrap_or_default(),
        );
        let suggestion = json!({
            "match": mode,
            "ignore_case": r.ignore_case,
            "count": hits.len(),
            "examples": examples,
        });
        Some((suggestion, hint))
    })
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

    fn test_cfg() -> Config {
        let mut cfg = Config::default();
        cfg.lease.state_dir = Some(crate::lease::tests::temp_dir());
        cfg.flutter.discovery_timeout_ms = 300;
        cfg.flutter.native_idle_min_quiet_ms = 0;
        // These tests cover the unprovisioned WDA paths (see crate::wda).
        cfg.ios.wda.provisioner = crate::config::WdaBackend::None;
        cfg.ios.wda.cache_dir = Some(crate::lease::tests::temp_dir());
        // Never download the UiA2 helper or touch the user's cache.
        cfg.android.helper_cache_dir = Some(crate::lease::tests::temp_dir());
        cfg.android.helper_release_url = "http://127.0.0.1:9/unused".into();
        cfg
    }

    /// `runner` on a device with the pinned UiA2 helper installed.
    fn pinned(runner: &FakeRunner) -> FakeRunner {
        runner.with_uia2_helper(&crate::transport::provision::HelperPin::builtin().version)
    }

    fn engine(runner: FakeRunner) -> Engine {
        let mut e = Engine::with_probe(test_cfg(), Arc::new(pinned(&runner)), Arc::new(|_| true));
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

    #[tokio::test]
    async fn ios_devices_list_their_os_version_and_xcode_support() {
        let runner = FakeRunner::new(|c| {
            Ok(
                match (c.program.as_str(), c.args.first().map(String::as_str)) {
                    ("idevice_id", _) => Output::ok("00008030-0000AAAABBBBCCCC\nOTHER-UDID\n"),
                    ("xcrun", Some("devicectl")) => {
                        std::fs::write(
                            c.args.last().unwrap(),
                            include_str!("wda/fixtures/devicectl_list_devices.json"),
                        )
                        .unwrap();
                        Output::ok("")
                    }
                    (_, Some("-showsdks")) => {
                        Output::ok(include_str!("wda/fixtures/xcodebuild_showsdks_26_3.json"))
                    }
                    _ => Output::ok(""),
                },
            )
        });
        let mut cfg = test_cfg();
        cfg.ios.wda.provisioner = crate::config::WdaBackend::Xcodebuild;
        let xcode = Engine::with_probe(cfg, Arc::new(runner.clone()), Arc::new(|_| true));
        let l = xcode.list_devices().await.unwrap();
        let ios = &l["ios"];
        assert_eq!(ios[0]["id"], "00008030-0000AAAABBBBCCCC");
        assert_eq!(ios[0]["os_version"], "27.2.1");
        assert_eq!(ios[0]["xcode_supported"], false);
        assert_eq!(ios[0]["lease"]["state"], "available");
        assert!(ios[1]["os_version"].is_null() && ios[1]["xcode_supported"].is_null());

        // Xcode does not launch WDA here (no provisioner): no verdict.
        let l = engine(runner).list_devices().await.unwrap();
        assert_eq!(l["ios"][0]["os_version"], "27.2.1");
        assert!(l["ios"][0]["xcode_supported"].is_null());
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
            .start_session(None, None, None, None, Some(port), true)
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
        let tree = e
            .get_ui_tree(None, false, None, UiSource::Native)
            .await
            .unwrap();
        let tree = tree.as_str().unwrap();
        assert!(tree.contains("View label=\"Hello\" id=title"), "{tree}");
        assert!(tree.contains("re-fetch"), "{tree}");

        let filtered = e
            .get_ui_tree(
                Some("emu-1"),
                false,
                Some(Filter::Locator(
                    Locator::Id,
                    "title".into(),
                    TextMatch::EXACT,
                )),
                UiSource::Native,
            )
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
        let err = e
            .get_ui_tree(None, false, None, UiSource::Native)
            .await
            .unwrap_err();
        assert_eq!(err.code, code::NO_SESSION);
    }

    #[tokio::test]
    async fn unlock_without_session_uses_adb_and_config_pin() {
        let runner = android_runner();
        let mut cfg = test_cfg();
        cfg.devices.insert(
            "emu-1".into(),
            crate::config::DeviceConfig {
                pin: Some("2580".into()),
                ..Default::default()
            },
        );
        let mut e = Engine::with_probe(cfg, Arc::new(pinned(&runner)), Arc::new(|_| true));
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
            .start_session(Some("emu-1".into()), None, None, None, Some(port), true)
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
        // The device lease is given back, so another server can take it.
        assert!(!e.holds("emu-1"));
        let other = Leases::new(
            e.cfg.lease.dir(),
            Arc::new(FakeRunner::default()),
            "adb",
            Duration::ZERO,
        );
        other
            .acquire_device("emu-1", Platform::Android, None, false)
            .await
            .unwrap();
        assert!(other.port_holder(port).is_none(), "port lease released");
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
            .start_session(
                None,
                None,
                None,
                Some("com.missing".into()),
                Some(port),
                true,
            )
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
        e.start_session(None, None, None, None, Some(pa), true)
            .await
            .unwrap();
        e.start_session(None, None, None, None, Some(pb), true)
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
        let mut cfg = test_cfg();
        cfg.ios.forward_command = Vec::new();
        cfg.ios.wda_device_port = server.address().port();
        let runner = FakeRunner::default();
        // The probe reports every port busy, as WDA's own port is.
        let mut e = Engine::with_probe(cfg, Arc::new(pinned(&runner)), Arc::new(|_| false));
        e.poll = Duration::from_millis(5);
        e.forward_grace = Duration::from_millis(50);
        let v = e
            .start_session(
                Some("SIM-1".into()),
                Some(Platform::Ios),
                None,
                None,
                None,
                true,
            )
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
            .start_session(Some("UDID-1".into()), None, None, None, Some(port), true)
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
            .start_session(Some("emu-1".into()), None, None, None, Some(port), false)
            .await
            .unwrap_err();
        assert!(err.is_transport());
        assert_eq!(e.android_ports.get("emu-1"), None);
    }

    /// adb for a Flutter app `dev.aat.sample` (pid 4242) whose logcat is `log`.
    fn flutter_runner(log: &'static str) -> FakeRunner {
        FakeRunner::new(move |c| {
            let has = |a: &str| c.args.iter().any(|x| x == a);
            Ok(if c.args.first().map(String::as_str) == Some("devices") {
                Output::ok("List of devices attached\nemu-1\tdevice model:Pixel\n")
            } else if has("pidof") {
                Output::ok("4242\n")
            } else if has("logcat") {
                Output::ok(log)
            } else if has("density") {
                Output::ok("Physical density: 320\n")
            } else if has("window") {
                Output::ok(
                    "  mCurrentFocus=Window{1 u0 dev.aat.sample/dev.aat.sample.MainActivity}\n",
                )
            } else {
                Output::ok("")
            })
        })
    }

    fn flutter_engine(runner: &FakeRunner, vm_port: u16) -> Engine {
        let mut cfg = test_cfg();
        cfg.flutter.port_range = [vm_port, vm_port];
        let mut e = Engine::with_probe(cfg, Arc::new(pinned(runner)), Arc::new(|_| true));
        e.poll = Duration::from_millis(5);
        e.tree_retry_delay = Duration::ZERO;
        e
    }

    const DEBUG_LOGCAT: &str = "\
12-17 21:59:32.942  4242  4250 D nativeloader: Load /data/app/x/base.apk!/lib/arm64-v8a/libflutter.so: ok
12-17 21:59:33.300  4242  4251 I flutter : The Dart VM service is listening on http://127.0.0.1:38415/Xy_9-AbC=/
";

    const RELEASE_LOGCAT: &str = "\
12-17 21:59:32.942  4242  4250 D nativeloader: Load /data/app/x/base.apk!/lib/arm64-v8a/libflutter.so: ok
12-17 21:59:33.887  4242  4242 I flutter : ble state powered
";

    #[tokio::test]
    async fn android_flutter_debug_app_end_to_end() {
        use crate::flutter::vm::mock::MockVm;
        let vm = MockVm::start(crate::flutter::tests::debug_app(&[])).await;
        let vm_port = vm.port;
        let server = helper().await;
        expect(&server, "DELETE", "/session/S", None, json!(null)).await;
        let runner = flutter_runner(DEBUG_LOGCAT);
        let e = flutter_engine(&runner, vm_port);
        let v = e
            .start_session(
                None,
                None,
                None,
                Some("dev.aat.sample".into()),
                Some(server.address().port()),
                true,
            )
            .await
            .unwrap();
        // Detected from logcat, forwarded through a leased host port.
        assert_eq!(v["flutter"]["available"], true, "{v}");
        assert_eq!(v["flutter"]["mode"], "debug");
        assert!(
            runner
                .lines()
                .contains(&format!("adb -s emu-1 forward tcp:{vm_port} tcp:38415")),
            "{:?}",
            runner.lines()
        );
        assert!(
            runner
                .lines()
                .iter()
                .any(|l| l.contains("logcat -d -v threadtime --pid 4242"))
        );
        assert!(e.leases.port_holder(vm_port).is_some(), "VM port is leased");
        // The VM service auth token is a secret: never reported back.
        assert!(!v.to_string().contains("Xy_9-AbC"), "{v}");

        // Widget tree, scaled by the density (320 dpi = 2x).
        let t = e
            .get_ui_tree(None, false, None, UiSource::Flutter)
            .await
            .unwrap();
        assert!(
            t.as_str()
                .unwrap()
                .contains("ElevatedButton key=increment [284,372 234x96]"),
            "{t}"
        );

        // Find by key, tap through the native driver at the rect's center.
        let f = e
            .find_elements(
                None,
                Locator::FlutterKey,
                "increment",
                TextMatch::EXACT,
                true,
                20,
            )
            .await
            .unwrap();
        let id = f["elements"][0]["id"].as_str().unwrap().to_string();
        Mock::given(method("POST"))
            .and(path("/session/S/actions"))
            .and(wiremock::matchers::body_string_contains("\"x\":401"))
            .and(wiremock::matchers::body_string_contains("\"y\":420"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"value": null})))
            .expect(1)
            .mount(&server)
            .await;
        e.tap(None, Target::Element(id.clone())).await.unwrap();
        let g = e.get_element(None, &id, &[]).await.unwrap();
        assert_eq!(g["key"], "increment");

        // get_active_app reports the same app and status without re-detecting.
        let a = e.get_active_app(None).await.unwrap();
        assert_eq!(a["package"], "dev.aat.sample");
        assert_eq!(a["flutter"]["available"], true);
        assert!(!a.to_string().contains("Xy_9-AbC"), "{a}");

        // Hot restart / app kill drops the VM service; get_active_app notices
        // and reconnects (fresh forward on the same leased port).
        vm.drop_connections();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(e.session(None).unwrap().flutter.lost().await);
        let forwards = |r: &FakeRunner| {
            r.lines()
                .iter()
                .filter(|l| l.ends_with(&format!("forward tcp:{vm_port} tcp:38415")))
                .count()
        };
        assert_eq!(forwards(&runner), 1);
        let a = e.get_active_app(None).await.unwrap();
        assert_eq!(a["flutter"]["available"], true, "{a}");
        assert_eq!(forwards(&runner), 2);

        e.end_session(None, false).await.unwrap();
        assert!(
            runner
                .lines()
                .contains(&format!("adb -s emu-1 forward --remove tcp:{vm_port}"))
        );
        assert!(
            e.leases.port_holder(vm_port).is_none(),
            "VM port lease released"
        );
    }

    #[tokio::test]
    async fn android_slow_cold_start_is_not_reported_as_not_flutter() {
        use crate::flutter::vm::mock::MockVm;
        let vm = MockVm::start(crate::flutter::tests::debug_app(&[])).await;
        let server = helper().await;
        expect(&server, "DELETE", "/session/S", None, json!(null)).await;
        // The process shows up after 1.1 s and loads the engine 0.4 s later.
        let t0 = std::time::Instant::now();
        let runner = FakeRunner::new(move |c| {
            let has = |a: &str| c.args.iter().any(|x| x == a);
            let t = t0.elapsed();
            Ok(if c.args.first().map(String::as_str) == Some("devices") {
                Output::ok("List of devices attached\nemu-1\tdevice model:Pixel\n")
            } else if has("pidof") {
                Output::ok(if t < Duration::from_millis(1100) {
                    ""
                } else {
                    "4242\n"
                })
            } else if has("logcat") {
                Output::ok(if t < Duration::from_millis(1500) {
                    ""
                } else {
                    DEBUG_LOGCAT
                })
            } else {
                Output::ok("")
            })
        });
        let mut cfg = test_cfg();
        cfg.flutter.port_range = [vm.port, vm.port];
        cfg.flutter.discovery_timeout_ms = 4000;
        let mut e = Engine::with_probe(cfg, Arc::new(pinned(&runner)), Arc::new(|_| true));
        e.poll = Duration::from_millis(5);
        let v = e
            .start_session(
                None,
                None,
                None,
                Some("dev.aat.sample".into()),
                Some(server.address().port()),
                true,
            )
            .await
            .unwrap();
        assert_eq!(v["flutter"]["mode"], "debug", "{v}");
        e.end_session(None, false).await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_detections_do_not_leak_forwards() {
        use crate::flutter::vm::mock::MockVm;
        let vm = MockVm::start(crate::flutter::tests::debug_app(&[])).await;
        let vm_port = vm.port;
        let server = helper().await;
        expect(&server, "DELETE", "/session/S", None, json!(null)).await;
        let runner = flutter_runner(DEBUG_LOGCAT);
        let e = flutter_engine(&runner, vm_port);
        e.start_session(
            None,
            None,
            None,
            Some("dev.aat.sample".into()),
            Some(server.address().port()),
            true,
        )
        .await
        .unwrap();
        let (a, b, c) = tokio::join!(
            e.launch_app(None, "dev.aat.sample"),
            e.launch_app(None, "dev.aat.sample"),
            e.launch_app(None, "dev.aat.sample"),
        );
        for r in [a, b, c] {
            assert_eq!(r.unwrap()["flutter"]["available"], true);
        }
        assert!(e.session(None).unwrap().flutter.connected().await);
        assert!(
            e.leases.port_holder(vm_port).is_some(),
            "the live forward keeps its port lease"
        );
        // The last forward set up is the live one (not removed afterwards).
        let lines = runner.lines();
        let last_fwd = lines
            .iter()
            .rposition(|l| l.ends_with("tcp:38415"))
            .unwrap();
        assert!(
            !lines[last_fwd..]
                .iter()
                .any(|l| l.contains("forward --remove")),
            "{lines:?}"
        );
        e.end_session(None, false).await.unwrap();
        // Every forward that was set up was torn down again, and the VM
        // service port lease is free.
        let count = |suffix: &str| {
            runner
                .lines()
                .iter()
                .filter(|l| l.ends_with(suffix))
                .count()
        };
        assert_eq!(
            count(&format!("forward tcp:{vm_port} tcp:38415")),
            count(&format!("forward --remove tcp:{vm_port}")),
            "{:?}",
            runner.lines()
        );
        assert_eq!(count(&format!("forward tcp:{vm_port} tcp:38415")), 4);
        assert!(e.leases.port_holder(vm_port).is_none());
    }

    #[tokio::test]
    async fn android_flutter_release_app_falls_back_to_native() {
        let server = helper().await;
        Mock::given(method("GET"))
            .and(path("/session/S/source"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"value":
                r#"<hierarchy><android.view.View class="android.view.View" resource-id="login" content-desc="Log in" text="" bounds="[0,0][10,10]"/></hierarchy>"#})))
            .mount(&server)
            .await;
        expect(
            &server,
            "POST",
            "/session/S/elements",
            None,
            json!([{"ELEMENT": "n1"}]),
        )
        .await;
        let runner = flutter_runner(RELEASE_LOGCAT);
        let e = flutter_engine(&runner, 9);
        let v = e
            .start_session(
                None,
                None,
                None,
                Some("dev.aat.sample".into()),
                Some(server.address().port()),
                true,
            )
            .await
            .unwrap();
        let fl = &v["flutter"];
        assert_eq!(fl["available"], false, "{v}");
        assert_eq!(fl["mode"], "release");
        assert_eq!(fl["capabilities"]["fallback"], "native_semantics");
        assert!(
            fl["capabilities"]["reason"]
                .as_str()
                .unwrap()
                .contains("release build")
        );
        assert!(!runner.lines().iter().any(|l| l.contains("forward tcp:9 ")));

        // No errors: the flutter source and finders fall back to native.
        let t = e
            .get_ui_tree(None, false, None, UiSource::Flutter)
            .await
            .unwrap();
        let t = t.as_str().unwrap();
        assert!(t.contains("View label=\"Log in\" id=login"), "{t}");
        assert!(t.contains("flutter source unavailable"), "{t}");
        // start_session gave the full reason; later responses are short.
        assert!(t.contains("unavailable (release)"), "{t}");
        assert!(!t.contains("printed no Dart VM service URI"), "{t}");
        let f = e
            .find_elements(
                None,
                Locator::FlutterKey,
                "login",
                TextMatch::EXACT,
                false,
                5,
            )
            .await
            .unwrap();
        assert_eq!(f["count"], 1);
        assert_eq!(f["fallback"]["source"], "native");
        assert_eq!(f["fallback"]["locator"], "id");
        assert_eq!(f["fallback"]["reason"], "unavailable (release)");
        let err = e
            .find_elements(
                None,
                Locator::FlutterType,
                "ElevatedButton",
                TextMatch::EXACT,
                false,
                5,
            )
            .await
            .unwrap_err();
        assert_eq!((err.is_transport(), err.code), (false, code::UNSUPPORTED));
        // wait_for_idle settles on the native tree.
        let w = e.wait_for_idle(None, Some(5), Some(2000)).await.unwrap();
        assert_eq!(
            (w["idle"].clone(), w["source"].clone()),
            (json!(true), json!("native_tree_settle"))
        );
        assert_eq!(w["reason"], "unavailable (release)");
        assert!(w["polls"].as_u64().unwrap() >= 2, "{w}");
        assert!(w["stable_samples"].as_u64().unwrap() >= 3, "{w}");
        let a = e.get_active_app(None).await.unwrap();
        // Still an object (clients read flutter.available), without the reason.
        assert_eq!(a["flutter"]["available"], false, "{a}");
        assert_eq!(a["flutter"]["mode"], "release", "{a}");
        assert_eq!(a["flutter"]["summary"], "unavailable (release)", "{a}");
        assert!(a["flutter"].get("capabilities").is_none(), "{a}");
    }

    #[tokio::test]
    async fn ios_device_reads_syslog_during_launch_and_forwards() {
        use crate::flutter::vm::mock::MockVm;
        let vm = MockVm::start(crate::flutter::tests::debug_app(&[])).await;
        let vm_port = vm.port;
        let server = helper().await;
        expect(&server, "DELETE", "/session/S", None, json!(null)).await;
        Mock::given(method("GET"))
            .and(path("/wda/activeAppInfo"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"value": {"bundleId": "dev.aat.sample", "pid": 812}})),
            )
            .mount(&server)
            .await;
        let runner = FakeRunner::new(|c| {
            Ok(if c.program == "idevicesyslog" {
                assert!(c.capture.is_some(), "syslog is streamed");
                Output::ok(
                    "Dec 17 21:56:25 Runner(Flutter)[812] <Notice>: flutter: The Dart VM service is listening on http://127.0.0.1:50123/tok3n=/\n",
                )
            } else {
                Output::ok("")
            })
        });
        let mut cfg = test_cfg();
        cfg.flutter.port_range = [vm_port, vm_port];
        let mut e = Engine::with_probe(cfg, Arc::new(pinned(&runner)), Arc::new(|_| true));
        e.poll = Duration::from_millis(5);
        e.forward_grace = Duration::from_millis(20);
        let v = e
            .start_session(
                Some("UDID-1".into()),
                Some(Platform::Ios),
                None,
                Some("dev.aat.sample".into()),
                Some(server.address().port()),
                true,
            )
            .await
            .unwrap();
        assert_eq!(v["flutter"]["available"], true, "{v}");
        assert!(
            runner.lines().contains(
                &"idevicesyslog -u UDID-1 -m Dart VM service is listening on".to_string()
            )
        );
        // The VM service port is forwarded with the configured forwarder.
        assert!(
            runner
                .spawn_lines()
                .contains(&format!("iproxy {vm_port}:50123 -u UDID-1")),
            "{:?}",
            runner.spawn_lines()
        );
        // Points on iOS: no scaling.
        let t = e
            .get_ui_tree(None, false, None, UiSource::Flutter)
            .await
            .unwrap();
        assert!(t.as_str().unwrap().contains("[142,186 117x48]"), "{t}");
        e.end_session(None, false).await.unwrap();
        // WDA forwarder and VM service forwarder both killed.
        assert_eq!(runner.killed.lock().unwrap().len(), 2);
        assert!(e.leases.port_holder(vm_port).is_none());
    }

    /// An iOS simulator engine whose foreground app (per WebDriverAgent) is
    /// `fg`, whose app containers are `container`, and whose log is `log`.
    async fn sim_engine(
        server: &MockServer,
        fg: Value,
        container: String,
        log: String,
    ) -> (Engine, FakeRunner) {
        Mock::given(method("GET"))
            .and(path("/wda/activeAppInfo"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"value": fg})))
            .mount(server)
            .await;
        let runner = FakeRunner::new(move |c| {
            let has = |a: &str| c.args.iter().any(|x| x == a);
            Ok(if has("get_app_container") {
                Output::ok(&container)
            } else if has("launchctl") {
                Output::ok(
                    "PID\tStatus\tLabel\n\
                     23113\t0\tUIKitApplication:dev.aat.other[aa][rb-legacy]\n\
                     23200\t0\tUIKitApplication:dev.aat.sample[bb][rb-legacy]\n",
                )
            } else if has("show") {
                Output::ok(&log)
            } else {
                Output::ok("")
            })
        });
        let mut cfg = test_cfg();
        cfg.ios.forward_command = Vec::new();
        cfg.ios.wda_device_port = server.address().port();
        let mut e = Engine::with_probe(cfg, Arc::new(pinned(&runner)), Arc::new(|_| false));
        e.poll = Duration::from_millis(5);
        e.forward_grace = Duration::from_millis(20);
        (e, runner)
    }

    #[tokio::test]
    async fn ios_simulator_picks_the_uri_of_the_app_under_test() {
        use crate::flutter::vm::mock::MockVm;
        let vm = MockVm::start(crate::flutter::tests::debug_app(&[])).await;
        let server = helper().await;
        expect(&server, "DELETE", "/session/S", None, json!(null)).await;
        let bundle = crate::lease::tests::temp_dir();
        std::fs::create_dir_all(bundle.join("Frameworks/Flutter.framework")).unwrap();
        // Another Flutter app printed its URI last; it must not be taken.
        let log = format!(
            "Timestamp               Ty Process[PID:TID]\n\
             2026-12-17 21:56:25.953 Df Runner[23200:8bcde1] (Flutter) flutter: The Dart VM service is listening on http://127.0.0.1:{}/tok=/\n\
             2026-12-17 21:56:30.001 Df Runner[23113:8bcde2] (Flutter) flutter: The Dart VM service is listening on http://127.0.0.1:1/other=/\n",
            vm.port
        );
        // WebDriverAgent still reports SpringBoard: the pid comes from launchctl.
        let (e, runner) = sim_engine(
            &server,
            json!({"bundleId": "com.apple.springboard", "pid": 50}),
            bundle.display().to_string(),
            log,
        )
        .await;
        let v = e
            .start_session(
                Some("SIM-1".into()),
                Some(Platform::Ios),
                None,
                Some("dev.aat.sample".into()),
                None,
                true,
            )
            .await
            .unwrap();
        assert_eq!(v["flutter"]["available"], true, "{v}");
        assert_eq!(v["flutter"]["app"], "dev.aat.sample");
        assert!(
            runner
                .lines()
                .iter()
                .any(|l| l.contains("simctl spawn SIM-1 launchctl list")),
            "{:?}",
            runner.lines()
        );
        assert!(
            runner.spawn_lines().is_empty(),
            "simulators need no forward"
        );
        e.end_session(None, false).await.unwrap();
    }

    #[tokio::test]
    async fn ios_simulator_skips_apps_without_flutter_framework() {
        let server = helper().await;
        expect(&server, "DELETE", "/session/S", None, json!(null)).await;
        let bundle = crate::lease::tests::temp_dir();
        let (e, runner) = sim_engine(
            &server,
            json!({"bundleId": "dev.aat.sample", "pid": 23200}),
            bundle.display().to_string(),
            String::new(),
        )
        .await;
        let v = e
            .start_session(
                Some("SIM-1".into()),
                Some(Platform::Ios),
                None,
                Some("dev.aat.sample".into()),
                None,
                true,
            )
            .await
            .unwrap();
        assert_eq!(v["flutter"]["mode"], "not_flutter", "{v}");
        assert!(!runner.lines().iter().any(|l| l.contains("log show")));
        e.end_session(None, false).await.unwrap();
    }

    #[tokio::test]
    async fn ios_simulator_without_a_pid_does_not_guess() {
        let server = helper().await;
        expect(&server, "DELETE", "/session/S", None, json!(null)).await;
        let bundle = crate::lease::tests::temp_dir();
        std::fs::create_dir_all(bundle.join("Frameworks/Flutter.framework")).unwrap();
        let log = "2026-12-17 21:56:30.001 Df Runner[23113:8bcde2] (Flutter) flutter: \
                   The Dart VM service is listening on http://127.0.0.1:1/other=/\n"
            .to_string();
        let (e, _) = sim_engine(
            &server,
            json!({"bundleId": "com.apple.springboard", "pid": 50}),
            bundle.display().to_string(),
            log,
        )
        .await;
        let v = e
            .start_session(
                Some("SIM-1".into()),
                Some(Platform::Ios),
                None,
                Some("dev.aat.unlaunched".into()),
                None,
                true,
            )
            .await
            .unwrap();
        let fl = &v["flutter"];
        assert_eq!(fl["available"], false, "{v}");
        assert!(
            fl["capabilities"]["reason"]
                .as_str()
                .unwrap()
                .contains("no pid"),
            "{fl}"
        );
        e.end_session(None, false).await.unwrap();
    }

    #[tokio::test]
    async fn ios_device_without_launch_explains_how_to_detect() {
        let server = helper().await;
        expect(&server, "DELETE", "/session/S", None, json!(null)).await;
        Mock::given(method("GET"))
            .and(path("/wda/activeAppInfo"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"value": {"bundleId": "ing.bettersign.BetterSign_Reference", "pid": 77}}),
            ))
            .mount(&server)
            .await;
        let runner = FakeRunner::default();
        let mut e = engine(runner.clone());
        e.forward_grace = Duration::from_millis(20);
        let v = e
            .start_session(
                Some("UDID-1".into()),
                Some(Platform::Ios),
                None,
                None,
                Some(server.address().port()),
                true,
            )
            .await
            .unwrap();
        // Without app_id the block only describes the foreground app at
        // session start, compactly and labelled as such.
        let fl = &v["flutter"];
        assert_eq!(fl["available"], false);
        assert_eq!(fl["foreground_app"], "ing.bettersign.BetterSign_Reference");
        assert!(
            fl["scope"].as_str().unwrap().contains("session start"),
            "{fl}"
        );
        assert!(fl["note"].as_str().unwrap().contains("launch_app"), "{fl}");
        assert!(fl.get("capabilities").is_none(), "{fl}");
        assert!(
            !runner
                .lines()
                .iter()
                .any(|l| l.starts_with("idevicesyslog"))
        );
        e.end_session(None, false).await.unwrap();
    }

    /// adb for `emu-1` whose lock screen shows until a PIN is entered (Enter
    /// after the PIN script); `pidof` finds nothing.
    fn lock_runner() -> FakeRunner {
        let unlocked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        FakeRunner::new(move |c| {
            use std::sync::atomic::Ordering;
            let has = |a: &str| c.args.iter().any(|x| x == a);
            Ok(if c.args.first().map(String::as_str) == Some("devices") {
                Output::ok("List of devices attached\nemu-1\tdevice model:Pixel\n")
            } else if has("dumpsys") {
                Output::ok(format!(
                    "  mCurrentFocus=Window{{1 u0 com.android.settings/.Settings}}\n  isKeyguardShowing={}\n",
                    !unlocked.load(Ordering::SeqCst)
                ))
            } else if has("KEYCODE_ENTER") {
                unlocked.store(true, Ordering::SeqCst);
                Output::ok("")
            } else {
                Output::ok("")
            })
        })
    }

    #[tokio::test]
    async fn locked_device_is_reported_by_start_session_and_launch_app() {
        let server = helper().await;
        expect(&server, "DELETE", "/session/S", None, json!(null)).await;
        let runner = lock_runner();
        let e = engine(runner.clone());
        let v = e
            .start_session(None, None, None, None, Some(server.address().port()), true)
            .await
            .unwrap();
        assert_eq!(v["locked"], true, "{v}");
        let hint = v["lock_hint"].as_str().unwrap();
        assert!(hint.contains("unlock_device"), "{hint}");
        assert!(hint.contains("auto_unlock_on_start"), "{hint}");
        assert!(v.get("auto_unlocked").is_none(), "{v}");
        // The flutter block describes Settings (the foreground app), labelled,
        // with no "relaunch it" hint meant for an app under test.
        let fl = &v["flutter"];
        assert_eq!(fl["foreground_app"], "com.android.settings", "{fl}");
        assert!(!fl.to_string().contains("relaunch"), "{fl}");

        let l = e.launch_app(None, "com.example.app").await.unwrap();
        assert_eq!(l["launched"], "com.example.app");
        assert_eq!(l["locked"], true, "{l}");
        assert!(
            l["warning"]
                .as_str()
                .unwrap()
                .contains("behind the lock screen"),
            "{l}"
        );
        // No PIN was typed: the unlock is opt-in.
        assert!(
            !runner
                .lines()
                .iter()
                .any(|l| l.contains("dismiss-keyguard"))
        );
        e.end_session(None, false).await.unwrap();
    }

    #[tokio::test]
    async fn auto_unlock_on_start_unlocks_with_the_configured_pin() {
        let server = helper().await;
        expect(&server, "DELETE", "/session/S", None, json!(null)).await;
        let runner = lock_runner();
        let mut cfg = test_cfg();
        cfg.devices.insert(
            "emu-1".into(),
            crate::config::DeviceConfig {
                pin: Some("2580".into()),
                auto_unlock_on_start: true,
                ..Default::default()
            },
        );
        let mut e = Engine::with_probe(cfg, Arc::new(pinned(&runner)), Arc::new(|_| true));
        e.poll = Duration::from_millis(5);
        e.unlock_delay_override = Some(Duration::ZERO);
        let v = e
            .start_session(
                None,
                None,
                None,
                Some("com.example.app".into()),
                Some(server.address().port()),
                true,
            )
            .await
            .unwrap();
        assert_eq!(v["locked"], false, "{v}");
        assert_eq!(v["auto_unlocked"], true, "{v}");
        assert!(v.get("lock_hint").is_none(), "{v}");
        // Unlocked before the app was launched; the PIN is in no argv.
        let lines = runner.lines();
        let unlock = lines
            .iter()
            .position(|l| l.contains("dismiss-keyguard"))
            .unwrap();
        let launch = lines.iter().position(|l| l.contains("monkey")).unwrap();
        assert!(unlock < launch, "{lines:?}");
        assert!(!lines.iter().any(|l| l.contains("2580")), "{lines:?}");
        let l = e.launch_app(None, "com.example.app").await.unwrap();
        assert_eq!(l["locked"], false, "{l}");
        assert!(l.get("warning").is_none(), "{l}");
        e.end_session(None, false).await.unwrap();
    }

    #[test]
    fn android_accessibility_id_hints_ignore_resource_ids() {
        let xml = r#"<hierarchy>
  <android.view.View text="" content-desc="" resource-id="messages_tab" clickable="true" bounds="[0,0][10,10]" />
  <android.view.View text="" content-desc="Inbox&#10;Tab 1 of 2" clickable="true" bounds="[0,10][10,20]" />
</hierarchy>"#;
        let nodes = uitree::parse_all(xml).unwrap();
        let m = TextMatch::EXACT;
        // The UiA2 helper's accessibility id is content-desc only: a match on
        // the resource-id would suggest a retry that still finds nothing.
        assert!(
            relaxed_hint(
                &nodes,
                Platform::Android,
                Locator::AccessibilityId,
                "messages",
                m
            )
            .is_none()
        );
        let (sug, hint) = relaxed_hint(
            &nodes,
            Platform::Android,
            Locator::AccessibilityId,
            "Inbox",
            m,
        )
        .unwrap();
        assert_eq!(sug["match"], "prefix", "{sug}");
        assert!(hint.contains("match: prefix"), "{hint}");
    }

    #[tokio::test]
    async fn native_wait_for_idle_honours_an_explicit_quiet_ms() {
        let (mut e, _server) = tabs_session().await;
        e.cfg.flutter.native_idle_min_quiet_ms = 60_000;
        let start = std::time::Instant::now();
        let w = e.wait_for_idle(None, Some(60), Some(5_000)).await.unwrap();
        assert_eq!(w["idle"], true, "{w}");
        assert!(w["samples"].as_u64().unwrap() >= 3, "{w}");
        assert!(start.elapsed() < Duration::from_secs(5), "{w}");
        // Without quiet_ms the configured minimum applies (here: times out).
        let w = e.wait_for_idle(None, None, Some(300)).await.unwrap();
        assert_eq!(w["idle"], false, "{w}");
    }

    /// Scripted unlocker: `locked` is the state `is_locked` reports; each
    /// `unlock` call is counted and returns `outcome`.
    struct FakeUnlocker {
        locked: std::sync::atomic::AtomicBool,
        unlocks: std::sync::atomic::AtomicUsize,
        outcome: std::result::Result<Option<bool>, ()>,
    }

    impl FakeUnlocker {
        fn new(locked: bool, outcome: std::result::Result<Option<bool>, ()>) -> Arc<Self> {
            Arc::new(Self {
                locked: locked.into(),
                unlocks: 0.into(),
                outcome,
            })
        }
        fn unlocks(&self) -> usize {
            self.unlocks.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl PinUnlocker for FakeUnlocker {
        async fn is_locked(&self) -> Result<bool> {
            Ok(self.locked.load(std::sync::atomic::Ordering::SeqCst))
        }
        async fn lock(&self) -> Result<()> {
            Ok(())
        }
        async fn unlock(&self, _: &Pin) -> Result<crate::unlock::UnlockOutcome> {
            self.unlocks
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match self.outcome {
                Ok(after) => Ok(crate::unlock::UnlockOutcome {
                    was_locked: true,
                    locked_after: after,
                    mechanism: "fake",
                }),
                Err(()) => Err(ToolError::app(code::UNLOCK_FAILED, "still locked")),
            }
        }
    }

    fn auto_unlock_engine(auto: bool, pin: Option<&str>) -> Engine {
        let mut cfg = test_cfg();
        cfg.devices.insert(
            "emu-1".into(),
            crate::config::DeviceConfig {
                pin: pin.map(str::to_string),
                auto_unlock_on_start: auto,
                ..Default::default()
            },
        );
        Engine::with_probe(
            cfg,
            Arc::new(FakeRunner::new(|_| Ok(Output::ok("")))),
            Arc::new(|_| true),
        )
    }

    #[tokio::test]
    async fn auto_unlock_never_types_into_an_unlocked_device_or_without_opt_in() {
        // Unlocked: nothing is typed, even with auto_unlock_on_start.
        let e = auto_unlock_engine(true, Some("2580"));
        let u = FakeUnlocker::new(false, Ok(Some(false)));
        let d: Arc<dyn PinUnlocker> = u.clone();
        let l = e.lock_check("emu-1", &d).await;
        assert_eq!(
            (l.locked, l.auto_unlocked, u.unlocks()),
            (Some(false), false, 0)
        );
        // Locked, but not opted in / no PIN: reported, nothing typed.
        for e in [
            auto_unlock_engine(false, Some("2580")),
            auto_unlock_engine(true, None),
        ] {
            let u = FakeUnlocker::new(true, Ok(Some(false)));
            let d: Arc<dyn PinUnlocker> = u.clone();
            let l = e.lock_check("emu-1", &d).await;
            assert_eq!((l.locked, u.unlocks()), (Some(true), 0));
        }
    }

    #[tokio::test]
    async fn failed_auto_unlock_is_not_retried_until_the_device_is_seen_unlocked() {
        let e = auto_unlock_engine(true, Some("2580"));
        let u = FakeUnlocker::new(true, Err(()));
        let d: Arc<dyn PinUnlocker> = u.clone();
        let l = e.lock_check("emu-1", &d).await;
        assert_eq!((l.locked, u.unlocks()), (Some(true), 1));
        assert_eq!(l.error.unwrap().code, code::UNLOCK_FAILED);
        // Every later start_session / launch_app: reported, the PIN is not
        // typed again.
        for _ in 0..3 {
            let l = e.lock_check("emu-1", &d).await;
            assert_eq!(l.locked, Some(true));
            assert!(l.error.unwrap().message.contains("paused"));
        }
        assert_eq!(u.unlocks(), 1);
        // Seen unlocked (e.g. the user unlocked it by hand): resumes.
        u.locked.store(false, std::sync::atomic::Ordering::SeqCst);
        e.lock_check("emu-1", &d).await;
        u.locked.store(true, std::sync::atomic::Ordering::SeqCst);
        e.lock_check("emu-1", &d).await;
        assert_eq!(u.unlocks(), 2);
    }

    #[tokio::test]
    async fn unknown_state_after_auto_unlock_is_not_reported_as_unlocked() {
        let e = auto_unlock_engine(true, Some("2580"));
        let u = FakeUnlocker::new(true, Ok(None));
        let d: Arc<dyn PinUnlocker> = u.clone();
        let l = e.lock_check("emu-1", &d).await;
        assert_eq!((l.locked, l.auto_unlocked), (None, false));
        let mut v = json!({});
        l.merge_into(&mut v, "emu-1", None);
        assert_eq!(v["locked"], Value::Null, "{v}");
        assert!(v.get("auto_unlocked").is_none(), "{v}");
    }

    /// A session whose page source is the Flutter tab bar fixture.
    async fn tabs_session() -> (Engine, MockServer) {
        let server = helper().await;
        Mock::given(method("GET"))
            .and(path("/session/S/source"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"value": crate::uitree::tests::FLUTTER_TABS})),
            )
            .mount(&server)
            .await;
        let e = engine(android_runner());
        e.start_session(None, None, None, None, Some(server.address().port()), true)
            .await
            .unwrap();
        (e, server)
    }

    async fn reply(server: &MockServer, verb: &str, p: &str, value: Value) {
        Mock::given(method(verb))
            .and(path(p.to_string()))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "value": value })))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn find_elements_match_modes_hints_and_labels() {
        use crate::driver::MatchMode;
        let (e, server) = tabs_session().await;
        // Exact: the helper finds nothing (the label is multi-line).
        Mock::given(method("POST"))
            .and(path("/session/S/elements"))
            .and(wiremock::matchers::body_string_contains(
                "@content-desc='Messages'",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"value": []})))
            .mount(&server)
            .await;
        // Prefix: the xpath uses starts-with.
        Mock::given(method("POST"))
            .and(path("/session/S/elements"))
            .and(wiremock::matchers::body_string_contains(
                "starts-with(@content-desc, 'Messages')",
            ))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"value": [{"ELEMENT": "m1"}]})),
            )
            .mount(&server)
            .await;
        reply(&server, "GET", "/session/S/element/m1/text", json!("")).await;
        reply(
            &server,
            "GET",
            "/session/S/element/m1/rect",
            json!({"x": 270, "y": 2200, "width": 270, "height": 200}),
        )
        .await;

        let none = e
            .find_elements(None, Locator::Text, "Messages", TextMatch::EXACT, true, 20)
            .await
            .unwrap();
        assert_eq!(none["count"], 0);
        let hint = none["hint"].as_str().unwrap();
        assert!(hint.contains("match: prefix"), "{hint}");
        assert!(hint.contains("1 element starts with"), "{hint}");
        assert_eq!(none["suggestion"]["match"], "prefix");
        assert_eq!(none["suggestion"]["count"], 1);
        assert_eq!(none["suggestion"]["examples"][0], "Messages\nTab 2 of 4");

        let prefix = TextMatch::new(MatchMode::Prefix, false);
        let found = e
            .find_elements(None, Locator::Text, "Messages", prefix, true, 20)
            .await
            .unwrap();
        assert_eq!(found["count"], 1, "{found}");
        let el = &found["elements"][0];
        assert_eq!(el["id"], "m1");
        assert_eq!(el["label"], "Messages\nTab 2 of 4", "{el}");
        assert_eq!(el["identifier"], "tab_messages", "{el}");
        assert_eq!(el["class"], "android.view.View", "{el}");
        assert_eq!(el["flags"], json!(["clickable"]), "{el}");
        assert!(found.get("hint").is_none());

        // Lower case needs ignore_case: the hint says so.
        Mock::given(method("POST"))
            .and(path("/session/S/elements"))
            .and(wiremock::matchers::body_string_contains("'messages'"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"value": []})))
            .mount(&server)
            .await;
        let none = e
            .find_elements(
                None,
                Locator::AccessibilityId,
                "messages",
                prefix,
                false,
                20,
            )
            .await
            .unwrap();
        assert_eq!(none["suggestion"]["ignore_case"], true, "{none}");
        assert!(none["hint"].as_str().unwrap().contains("ignore_case: true"));

        // ignore_case runs on the page source (full Unicode folding) and the
        // helper is asked for the exact matched label.
        Mock::given(method("POST"))
            .and(path("/session/S/elements"))
            .and(wiremock::matchers::body_string_contains(
                r#"//*[@content-desc='Messages\nTab 2 of 4']"#,
            ))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"value": [{"ELEMENT": "m1"}]})),
            )
            .mount(&server)
            .await;
        let ci = e
            .find_elements(
                None,
                Locator::AccessibilityId,
                "MESSAGES",
                TextMatch::new(MatchMode::Prefix, true),
                false,
                20,
            )
            .await
            .unwrap();
        assert_eq!(ci["count"], 1, "{ci}");
        // Nothing matches: no helper round-trip with an empty selector.
        let ci = e
            .find_elements(
                None,
                Locator::Text,
                "ΑΘΗΝΑ",
                TextMatch::new(MatchMode::Contains, true),
                false,
                20,
            )
            .await
            .unwrap();
        assert_eq!(ci["count"], 0, "{ci}");

        // Match modes only apply to text / accessibility_id.
        let err = e
            .find_elements(None, Locator::Class, "View", prefix, true, 20)
            .await
            .unwrap_err();
        assert_eq!(err.code, code::INVALID_ARGUMENT);
    }

    #[tokio::test]
    async fn get_element_reports_label_identifier_class_and_flags() {
        let (e, server) = tabs_session().await;
        // On the selected Home tab: found in the page source by its rect.
        reply(&server, "GET", "/session/S/element/h1/text", json!("")).await;
        reply(
            &server,
            "GET",
            "/session/S/element/h1/rect",
            json!({"x": 0, "y": 2200, "width": 270, "height": 200}),
        )
        .await;
        let el = e.get_element(None, "h1", &[]).await.unwrap();
        assert_eq!(el["label"], "Home\nTab 1 of 4", "{el}");
        assert_eq!(el["flags"], json!(["clickable", "selected"]), "{el}");
        assert_eq!(el["attributes"], json!({}));

        // Not in the source (rect differs): read as attributes instead.
        reply(&server, "GET", "/session/S/element/x1/text", json!("OK")).await;
        reply(
            &server,
            "GET",
            "/session/S/element/x1/rect",
            json!({"x": 1, "y": 2, "width": 3, "height": 4}),
        )
        .await;
        for (a, v) in [
            ("content-desc", json!("Confirm")),
            ("resource-id", json!("")),
            ("class", json!("android.widget.Button")),
            ("clickable", json!("true")),
            ("checked", json!("false")),
            ("enabled", json!("false")),
        ] {
            reply(
                &server,
                "GET",
                &format!("/session/S/element/x1/attribute/{a}"),
                v,
            )
            .await;
        }
        let el = e.get_element(None, "x1", &[]).await.unwrap();
        assert_eq!(el["text"], "OK");
        assert_eq!(el["label"], "Confirm", "{el}");
        assert!(el.get("identifier").is_none(), "{el}");
        assert_eq!(el["class"], "android.widget.Button", "{el}");
        assert_eq!(el["flags"], json!(["clickable", "disabled"]), "{el}");
    }

    #[tokio::test]
    async fn get_ui_tree_filters_by_state_flag() {
        let (e, _server) = tabs_session().await;
        let f =
            crate::uitree::Filter::new(crate::uitree::FilterBy::Selected, None, TextMatch::EXACT)
                .unwrap();
        let v = e
            .get_ui_tree(None, false, Some(f), UiSource::Native)
            .await
            .unwrap();
        assert_eq!(v["matches"], 1, "{v}");
        assert_eq!(v["nodes"][0]["label"], "Home\nTab 1 of 4");
    }

    #[tokio::test]
    async fn native_wait_for_idle_waits_out_the_launch_screen() {
        let server = helper().await;
        // Launch window (empty), splash (changes), then the settled home tree.
        for (i, tree) in [
            "<hierarchy/>",
            "<hierarchy/>",
            r#"<hierarchy><android.view.View class="android.view.View" content-desc="Logo" bounds="[0,0][10,10]"/></hierarchy>"#,
        ]
        .into_iter()
        .enumerate()
        {
            Mock::given(method("GET"))
                .and(path("/session/S/source"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"value": tree})))
                .up_to_n_times(1)
                .with_priority(i as u8 + 1)
                .mount(&server)
                .await;
        }
        Mock::given(method("GET"))
            .and(path("/session/S/source"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"value": crate::uitree::tests::FLUTTER_TABS})),
            )
            .with_priority(10)
            .mount(&server)
            .await;
        let mut cfg = test_cfg();
        cfg.flutter.native_idle_min_quiet_ms = 200;
        // The default quiet window (no quiet_ms) is raised to the minimum.
        cfg.flutter.idle_quiet_ms = 10;
        let runner = android_runner();
        let mut e = Engine::with_probe(cfg, Arc::new(pinned(&runner)), Arc::new(|_| true));
        e.poll = Duration::from_millis(5);
        e.start_session(None, None, None, None, Some(server.address().port()), true)
            .await
            .unwrap();
        let w = e.wait_for_idle(None, None, Some(5000)).await.unwrap();
        assert_eq!(w["idle"], true, "{w}");
        assert_eq!(w["source"], "native_tree_settle");
        // 3 launch/splash samples, then 3 identical home samples over >= 200 ms.
        assert!(w["samples"].as_u64().unwrap() >= 6, "{w}");
        assert_eq!(w["stable_samples"], 3, "{w}");
        assert!(w["stable_ms"].as_u64().unwrap() >= 200, "{w}");
        assert!(w["waited_ms"].as_u64().unwrap() >= 200, "{w}");
        assert!(w.get("note").is_none(), "{w}");
        assert!(w["reason"].is_string(), "{w}");

        // A timeout shorter than the quiet window reports idle=false.
        let w = e.wait_for_idle(None, None, Some(100)).await.unwrap();
        assert_eq!(w["idle"], false, "{w}");
        assert!(w["waited_ms"].as_u64().unwrap() >= 100, "{w}");
    }

    fn two_device_runner() -> FakeRunner {
        FakeRunner::new(|c| {
            Ok(if c.args.first().map(String::as_str) == Some("devices") {
                Output::ok(
                    "List of devices attached\nemu-1\tdevice model:Pixel_7\nemu-2\tdevice model:Galaxy_S23\n",
                )
            } else {
                Output::ok("")
            })
        })
    }

    #[tokio::test]
    async fn two_servers_never_share_a_device() {
        let (a_srv, b_srv) = (helper().await, helper().await);
        expect(&a_srv, "DELETE", "/session/S", None, json!(null)).await;
        expect(&b_srv, "DELETE", "/session/S", None, json!(null)).await;
        let (pa, pb) = (a_srv.address().port(), b_srv.address().port());
        let cfg = test_cfg();
        let runner = two_device_runner();
        // Two engines on one state dir behave like two server processes
        // (flock locks are per open file).
        let mk = || {
            let mut e =
                Engine::with_probe(cfg.clone(), Arc::new(pinned(&runner)), Arc::new(|_| true));
            e.poll = Duration::from_millis(5);
            e
        };
        let (a, b) = (mk(), mk());
        a.set_client(Some("agent-a 1.0".into()));
        a.start_session(Some("emu-1".into()), None, None, None, Some(pa), true)
            .await
            .unwrap();

        let err = b
            .start_session(Some("emu-1".into()), None, None, None, Some(pb), true)
            .await
            .unwrap_err();
        assert_eq!(err.code, code::DEVICE_BUSY);
        assert!(err.message.contains("session S"), "{}", err.message);
        assert!(err.message.contains("agent-a 1.0"), "{}", err.message);
        // The busy attempt left no forward behind.
        assert!(
            !runner
                .lines()
                .contains(&format!("adb -s emu-1 forward tcp:{pb} tcp:6790"))
        );

        // Same port, other device: the port lease is taken too.
        let err = b
            .start_session(Some("emu-2".into()), None, None, None, Some(pa), true)
            .await
            .unwrap_err();
        assert_eq!(err.code, code::PORT_UNAVAILABLE);

        // A model filter that only matches the busy device.
        let err = b
            .start_session(None, None, Some("pixel".into()), None, Some(pb), true)
            .await
            .unwrap_err();
        assert_eq!(err.code, code::DEVICE_BUSY);

        // No device given: the first free one is leased.
        let v = b
            .start_session(None, Some(Platform::Android), None, None, Some(pb), true)
            .await
            .unwrap();
        assert_eq!(v["device"], "emu-2");

        let l = b.list_devices().await.unwrap();
        assert_eq!(l["android"][0]["lease"]["state"], "leased_by_other");
        assert_eq!(l["android"][0]["lease"]["session_id"], "S");
        assert_eq!(l["android"][1]["lease"]["state"], "leased_by_me");
        // Installed vs pinned UiA2 helper, per Android device.
        let pinned_version = crate::transport::provision::HelperPin::builtin().version;
        let h = &l["android"][1]["helper"];
        assert_eq!(h["installed"], pinned_version.as_str(), "{h}");
        assert_eq!(h["pinned"], pinned_version.as_str(), "{h}");
        assert_eq!(h["test_installed"], true, "{h}");
        assert_eq!(h["up_to_date"], true, "{h}");

        a.end_session(Some("emu-1"), false).await.unwrap();
        let l = b.list_devices().await.unwrap();
        assert_eq!(l["android"][0]["lease"]["state"], "available");

        // release_device on our own lease ends the session.
        let r = b.release_device("emu-2", false).await.unwrap();
        assert_eq!(r["was"], "leased_by_me");
        assert!(b.session(Some("emu-2")).is_err());
        assert!(
            runner
                .lines()
                .contains(&format!("adb -s emu-2 forward --remove tcp:{pb}"))
        );
        assert!(!runner.lines().iter().any(|l| l.contains("--remove-all")));
    }
}
