//! Cross-process device and host-port leases.
//!
//! Every agent session starts its own stdio server process, so per-process
//! state cannot stop two processes from driving the same device or forwarding
//! the same host port. Leases are OS advisory locks (`flock` on Unix, via
//! [`File::try_lock`]) on files under the state directory:
//!
//! ```text
//! <state_dir>/devices/<id>.lock   held while a session owns the device
//! <state_dir>/devices/<id>.json   holder record (pid, session, port, client, helper pid)
//! <state_dir>/ports/<port>.lock   held while a forward on that host port is ours
//! <state_dir>/ports/<port>.json   holder record (pid, device, forwarder pid)
//! ```
//!
//! The kernel drops a lock when its holder dies, even on SIGKILL. A record
//! whose lock is free therefore belongs to a dead process: it is *stale*, and
//! whoever next takes the lock cleans up after it (removes that one adb
//! forward, kills the recorded iproxy / helper launcher if it is still the
//! same process). A record is written only while its lock is held and is
//! deleted before the lock is released.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::OnceCell;

use crate::driver::Platform;
use crate::error::{Result, ToolError, code};
use crate::runner::{Cmd, CommandRunner};

/// A process identified by pid plus `ps` start time and command line, so a
/// recycled pid is never mistaken for the recorded process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcId {
    pub pid: u32,
    pub ident: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceRecord {
    pub pid: u32,
    /// `ps` identity of the holder process (see [`ProcId`]).
    #[serde(default)]
    pub ident: String,
    pub device: String,
    pub platform: Platform,
    pub session_id: Option<String>,
    pub host_port: Option<u16>,
    /// Unix seconds.
    pub started_at: u64,
    /// MCP client name/version of the holder.
    pub client: Option<String>,
    /// Helper launcher process (UiA2 instrumentation / WDA launch) owned by the holder.
    pub helper: Option<ProcId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortRecord {
    pub pid: u32,
    pub port: u16,
    pub device: String,
    pub platform: Platform,
    /// Forwarder process (iproxy) owned by the holder. Android forwards live
    /// in the adb server and are removed with `adb forward --remove`.
    pub forwarder: Option<ProcId>,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn io_err(what: &str, path: &Path, e: std::io::Error) -> ToolError {
    ToolError::transport(code::LEASE_ERROR, format!("{what} {}: {e}", path.display())).with_hint(
        "Check that the lease state directory (lease.state_dir / $AAT_STATE_DIR) is writable.",
    )
}

/// Turns a device id into a safe file name. The encoding is injective (every
/// byte outside `[A-Za-z0-9.-]` becomes `%XX`), so two distinct ids never
/// share a lock file.
pub(crate) fn file_name(id: &str) -> String {
    let mut out = String::with_capacity(id.len());
    for b in id.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// A held advisory lock. Dropping it deletes the record, then unlocks.
pub struct Held {
    _file: File,
    record: PathBuf,
}

impl Held {
    pub fn record<T: DeserializeOwned>(&self) -> Option<T> {
        read_json(&self.record)
    }

    /// Whether a record file exists (it may still be unreadable).
    pub fn exists(&self) -> bool {
        self.record.exists()
    }

    /// Writes the record atomically (temp file + rename), so readers never
    /// see a partial record.
    pub fn write<T: Serialize>(&self, rec: &T) -> Result<()> {
        let tmp = self
            .record
            .with_extension(format!("json.tmp.{}", std::process::id()));
        let body = serde_json::to_vec_pretty(rec).expect("record serializes");
        fs::write(&tmp, body).map_err(|e| io_err("writing", &tmp, e))?;
        fs::rename(&tmp, &self.record).map_err(|e| io_err("writing", &self.record, e))
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.record);
        // `_file` is closed after this, which releases the lock.
    }
}

/// Reads a record. Records drive cleanup (adb forwards are removed, recorded
/// processes are signalled), so one written by another user is ignored.
pub(crate) fn read_json<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let file = File::open(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if file.metadata().ok()?.uid() != current_uid() {
            tracing::warn!(path = %path.display(), "ignoring lease record owned by another user");
            return None;
        }
    }
    serde_json::from_reader(std::io::BufReader::new(file)).ok()
}

#[cfg(unix)]
fn current_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// Creates `dir` (and missing parents) private to this user, and refuses a
/// directory another user owns or can write to: records in it are trusted
/// to name processes to signal.
fn ensure_private_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| io_err("creating", dir, e))?;
        let meta = fs::metadata(dir).map_err(|e| io_err("checking", dir, e))?;
        if meta.uid() != current_uid() || meta.mode() & 0o022 != 0 {
            return Err(ToolError::transport(
                code::LEASE_ERROR,
                format!(
                    "lease directory {} is owned by another user or writable by others",
                    dir.display()
                ),
            )
            .with_hint(
                "Use a lease.state_dir / $AAT_STATE_DIR that only you own and can write \
                 (e.g. chmod 700 it).",
            ));
        }
    }
    #[cfg(not(unix))]
    fs::create_dir_all(dir).map_err(|e| io_err("creating", dir, e))?;
    Ok(())
}

/// The lock-file layer (synchronous, no subprocesses).
pub struct Registry {
    root: PathBuf,
}

impl Registry {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Creates (or checks) the private root and `kind` directories.
    pub fn ensure(&self, kind: &str) -> Result<PathBuf> {
        ensure_private_dir(&self.root)?;
        let dir = self.root.join(kind);
        ensure_private_dir(&dir)?;
        Ok(dir)
    }

    fn paths(&self, kind: &str, name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let dir = self.root.join(kind);
        let lock = dir.join(format!("{name}.lock"));
        let rec = dir.join(format!("{name}.json"));
        (dir, lock, rec)
    }

    /// Takes the lock without blocking; `None` if another holder has it
    /// (including another handle in this process).
    pub fn try_lock(&self, kind: &str, name: &str) -> Result<Option<Held>> {
        let (_, lock, record) = self.paths(kind, name);
        self.ensure(kind)?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock)
            .map_err(|e| io_err("opening", &lock, e))?;
        // A lock this process just released can stay held for a few
        // microseconds by a child forked concurrently (it shares the open file
        // until it execs), so re-check briefly before calling it busy.
        for attempt in 0..=3 {
            match file.try_lock() {
                Ok(()) => {
                    return Ok(Some(Held {
                        _file: file,
                        record,
                    }));
                }
                Err(TryLockError::WouldBlock) if attempt < 3 => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(TryLockError::WouldBlock) => break,
                Err(TryLockError::Error(e)) => return Err(io_err("locking", &lock, e)),
            }
        }
        Ok(None)
    }

    pub fn read<T: DeserializeOwned>(&self, kind: &str, name: &str) -> Option<T> {
        read_json(&self.paths(kind, name).2)
    }

    /// Names (file stems) of every record of `kind`.
    pub fn records(&self, kind: &str) -> Vec<String> {
        let Ok(rd) = fs::read_dir(self.root.join(kind)) else {
            return Vec::new();
        };
        rd.filter_map(|e| {
            let name = e.ok()?.file_name().into_string().ok()?;
            name.strip_suffix(".json").map(str::to_string)
        })
        .collect()
    }
}

pub const DEVICES: &str = "devices";
pub const PORTS: &str = "ports";

/// A device lease held by this process.
pub struct DeviceLease {
    held: Held,
    pub rec: DeviceRecord,
}

impl DeviceLease {
    pub fn update(&mut self, f: impl FnOnce(&mut DeviceRecord)) -> Result<()> {
        f(&mut self.rec);
        self.held.write(&self.rec)
    }
}

/// A host-port lease held by this process.
pub struct PortLease {
    held: Held,
    pub rec: PortRecord,
}

impl PortLease {
    pub fn port(&self) -> u16 {
        self.rec.port
    }

    pub fn set_forwarder(&mut self, p: Option<ProcId>) -> Result<()> {
        self.rec.forwarder = p;
        self.held.write(&self.rec)
    }
}

/// Lease operations plus stale-state cleanup (which runs adb / ps / kill
/// through the [`CommandRunner`]).
pub struct Leases {
    pub reg: Registry,
    runner: Arc<dyn CommandRunner>,
    adb: String,
    /// How long `start_session` waits for a busy device (`lease.timeout_secs`).
    pub wait: Duration,
    pub poll: Duration,
    /// How long a forced release waits for the holder after each signal.
    pub kill_grace: Duration,
    me: OnceCell<String>,
}

/// Even with `timeout_secs = 0`, a busy device is re-checked for this long,
/// so a lock held only briefly (a stale-lease sweep) is not reported as busy.
const MIN_WAIT: Duration = Duration::from_millis(300);

impl Leases {
    pub fn new(
        root: impl Into<PathBuf>,
        runner: Arc<dyn CommandRunner>,
        adb: impl Into<String>,
        wait: Duration,
    ) -> Self {
        Self {
            reg: Registry::new(root),
            runner,
            adb: adb.into(),
            wait,
            poll: Duration::from_millis(100),
            kill_grace: Duration::from_secs(3),
            me: OnceCell::new(),
        }
    }

    /// `ps` start time + command of `pid`, or None if it is not running.
    pub async fn proc_ident(&self, pid: u32) -> Option<String> {
        let cmd = Cmd::new(
            "ps",
            ["-p", &pid.to_string(), "-o", "lstart=", "-o", "command="],
        );
        let out = self.runner.run(&cmd).await.ok()?;
        let s = out.stdout.trim();
        (out.success() && !s.is_empty()).then(|| s.to_string())
    }

    pub async fn identify(&self, pid: Option<u32>) -> Option<ProcId> {
        let pid = pid?;
        let ident = self.proc_ident(pid).await?;
        Some(ProcId { pid, ident })
    }

    async fn my_ident(&self) -> String {
        self.me
            .get_or_init(|| async {
                self.proc_ident(std::process::id())
                    .await
                    .unwrap_or_default()
            })
            .await
            .clone()
    }

    /// Whether `p` is still the very process that was recorded.
    async fn is_same(&self, p: &ProcId) -> bool {
        !p.ident.is_empty()
            && p.pid != std::process::id()
            && self.proc_ident(p.pid).await.as_deref() == Some(p.ident.as_str())
    }

    async fn signal(&self, pid: u32, sig: &str) {
        let cmd = Cmd::new("kill", [format!("-{sig}"), pid.to_string()]);
        if let Err(e) = self.runner.run(&cmd).await {
            tracing::warn!(pid, error = %e, "kill failed");
        }
    }

    /// Kills `p` only if it is still the recorded process.
    async fn kill_if_same(&self, p: &ProcId, what: &str) {
        if self.is_same(p).await {
            tracing::info!(pid = p.pid, what, "stopping orphaned process");
            self.signal(p.pid, "TERM").await;
        }
    }

    async fn reap_device(&self, r: &DeviceRecord) {
        tracing::info!(device = %r.device, pid = r.pid, "reaping stale device lease");
        if let Some(h) = &r.helper {
            self.kill_if_same(h, "helper").await;
        }
    }

    async fn reap_port(&self, r: &PortRecord) {
        tracing::info!(port = r.port, device = %r.device, pid = r.pid, "reaping stale port lease");
        match r.platform {
            Platform::Android => {
                // Only this one forward; never `--remove-all`.
                let cmd = Cmd::new(
                    self.adb.clone(),
                    [
                        "-s".to_string(),
                        r.device.clone(),
                        "forward".into(),
                        "--remove".into(),
                        format!("tcp:{}", r.port),
                    ],
                );
                let _ = self.runner.run(&cmd).await;
            }
            Platform::Ios => {}
        }
        if let Some(f) = &r.forwarder {
            self.kill_if_same(f, "forwarder").await;
        }
    }

    /// Cleans up every stale record (lock free, record present). Returns
    /// what was reaped, as `devices/<id>` / `ports/<port>`.
    pub async fn sweep(&self) -> Vec<String> {
        let mut reaped = Vec::new();
        for kind in [DEVICES, PORTS] {
            for name in self.reg.records(kind) {
                if self.reap_if_stale(kind, &name).await {
                    reaped.push(format!("{kind}/{name}"));
                }
            }
        }
        reaped
    }

    /// Reaps one record if it is stale. A record can vanish between listing
    /// and locking (its holder released it cleanly): that is not stale.
    async fn reap_if_stale(&self, kind: &str, name: &str) -> bool {
        let Ok(Some(held)) = self.reg.try_lock(kind, name) else {
            return false;
        };
        if !held.exists() {
            return false;
        }
        if kind == DEVICES {
            if let Some(r) = held.record::<DeviceRecord>() {
                self.reap_device(&r).await;
            }
        } else if let Some(r) = held.record::<PortRecord>() {
            self.reap_port(&r).await;
        }
        true
    }

    /// Cleans up `port`'s lease if it is stale (lock free, record present).
    async fn reap_stale_port(&self, port: u16) {
        if let Ok(Some(held)) = self.reg.try_lock(PORTS, &port.to_string())
            && let Some(r) = held.record::<PortRecord>()
        {
            self.reap_port(&r).await;
        }
    }

    fn busy(&self, device: &str) -> ToolError {
        let msg = match self.reg.read::<DeviceRecord>(DEVICES, &file_name(device)) {
            Some(r) => format!(
                "device {device} is leased by pid {} (session {}, client {}, for {}s)",
                r.pid,
                r.session_id.as_deref().unwrap_or("starting"),
                r.client.as_deref().unwrap_or("unknown"),
                now_secs().saturating_sub(r.started_at),
            ),
            None => format!("device {device} is leased by another process"),
        };
        ToolError::app(code::DEVICE_BUSY, msg).with_hint(
            "Another agent's server is using this device. Pick another device, retry later, or call \
             release_device with force=true if the holder is stuck.",
        )
    }

    /// Takes the device lease. `wait` polls for up to `self.wait` (at least
    /// a short grace period) before failing with `device_busy`.
    pub async fn acquire_device(
        &self,
        device: &str,
        platform: Platform,
        client: Option<String>,
        wait: bool,
    ) -> Result<DeviceLease> {
        let name = file_name(device);
        let deadline = Instant::now() + self.wait.max(MIN_WAIT);
        loop {
            if let Some(held) = self.reg.try_lock(DEVICES, &name)? {
                let stale = held.record::<DeviceRecord>();
                let rec = DeviceRecord {
                    pid: std::process::id(),
                    ident: self.my_ident().await,
                    device: device.to_string(),
                    platform,
                    session_id: None,
                    host_port: None,
                    started_at: now_secs(),
                    client,
                    helper: None,
                };
                // Claim the record first, so it never names a dead pid while
                // we hold the lock; then clean up after the dead holder.
                held.write(&rec)?;
                if let Some(old) = stale {
                    self.reap_device(&old).await;
                    // The dead holder's forward goes too, not only at the
                    // next sweep or when that port is leased again.
                    if let Some(port) = old.host_port {
                        self.reap_stale_port(port).await;
                    }
                }
                return Ok(DeviceLease { held, rec });
            }
            if !wait || Instant::now() >= deadline {
                return Err(self.busy(device));
            }
            tokio::time::sleep(self.poll).await;
        }
    }

    /// Takes the lease on host `port`, cleaning up a stale holder's forward
    /// first. `None` if another process (or device) holds it.
    pub async fn lease_port(
        &self,
        port: u16,
        device: &str,
        platform: Platform,
    ) -> Result<Option<PortLease>> {
        let Some(held) = self.reg.try_lock(PORTS, &port.to_string())? else {
            return Ok(None);
        };
        let stale = held.record::<PortRecord>();
        let rec = PortRecord {
            pid: std::process::id(),
            port,
            device: device.to_string(),
            platform,
            forwarder: None,
        };
        if let Some(old) = stale {
            self.reap_port(&old).await;
        }
        held.write(&rec)?;
        Ok(Some(PortLease { held, rec }))
    }

    pub fn port_holder(&self, port: u16) -> Option<PortRecord> {
        self.reg.read(PORTS, &port.to_string())
    }

    /// Lease status of a device not leased by this process: `available`
    /// (reaping a stale record on the way) or `leased_by_other`.
    pub async fn status(&self, device: &str) -> Value {
        let name = file_name(device);
        match self.reg.try_lock(DEVICES, &name) {
            Ok(Some(held)) => {
                if let Some(r) = held.record::<DeviceRecord>() {
                    self.reap_device(&r).await;
                }
                json!({"state": "available"})
            }
            Ok(None) => match self.reg.read::<DeviceRecord>(DEVICES, &name) {
                Some(r) => json!({
                    "state": "leased_by_other",
                    "pid": r.pid,
                    "session_id": r.session_id,
                    "client": r.client,
                    "host_port": r.host_port,
                    "age_secs": now_secs().saturating_sub(r.started_at),
                }),
                None => json!({"state": "leased_by_other"}),
            },
            Err(e) => json!({"state": "unknown", "error": e}),
        }
    }

    /// Frees a device leased by another process. Without `force` this only
    /// cleans up a stale lease. With `force`, the holding server process is
    /// terminated (SIGTERM, then SIGKILL): an advisory lock can only be freed
    /// by its holder.
    pub async fn force_release(&self, device: &str, force: bool) -> Result<Value> {
        let name = file_name(device);
        if let Some(held) = self.reg.try_lock(DEVICES, &name)? {
            let stale = held.record::<DeviceRecord>();
            if let Some(r) = &stale {
                self.reap_device(r).await;
            }
            drop(held);
            self.sweep().await;
            return Ok(json!({
                "device": device,
                "released": stale.is_some(),
                "was": if stale.is_some() { "stale" } else { "available" },
            }));
        }
        if !force {
            return Err(self.busy(device));
        }
        let Some(rec) = self.reg.read::<DeviceRecord>(DEVICES, &name) else {
            return Err(ToolError::app(
                code::DEVICE_BUSY,
                format!("device {device} is leased but its holder record is missing"),
            )
            .with_hint("The holder is probably just starting; retry in a moment."));
        };
        let holder = ProcId {
            pid: rec.pid,
            ident: rec.ident.clone(),
        };
        if !self.is_same(&holder).await {
            return Err(ToolError::app(
                code::DEVICE_BUSY,
                format!(
                    "refusing to kill pid {}: it cannot be verified as the lease holder",
                    rec.pid
                ),
            )
            .with_hint("Retry in a moment; if it persists, stop the holder by hand."));
        }
        for sig in ["TERM", "KILL"] {
            tracing::warn!(device, pid = rec.pid, sig, "force-releasing device lease");
            self.signal(rec.pid, sig).await;
            let deadline = Instant::now() + self.kill_grace;
            while Instant::now() < deadline {
                if let Some(held) = self.reg.try_lock(DEVICES, &name)? {
                    if let Some(r) = held.record::<DeviceRecord>() {
                        self.reap_device(&r).await;
                    }
                    drop(held);
                    // The holder's port leases are stale now too.
                    self.sweep().await;
                    return Ok(json!({
                        "device": device,
                        "released": true,
                        "killed_pid": rec.pid,
                        "signal": sig,
                    }));
                }
                tokio::time::sleep(self.poll).await;
            }
        }
        Err(ToolError::transport(
            code::DEVICE_BUSY,
            format!("pid {} still holds device {device} after SIGKILL", rec.pid),
        ))
    }
}

fn per_user(app: &str) -> String {
    #[cfg(unix)]
    return format!("{app}-{}", current_uid());
    #[cfg(not(unix))]
    app.to_string()
}

/// Default lease directory: `$XDG_STATE_HOME/agentic-app-tester`, else
/// `~/Library/Application Support/agentic-app-tester` on macOS and
/// `~/.local/state/agentic-app-tester` elsewhere.
pub fn default_state_dir() -> PathBuf {
    let app = "agentic-app-tester";
    if let Some(x) = std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(x).join(app);
    }
    match std::env::var_os("HOME") {
        Some(h) if cfg!(target_os = "macos") => PathBuf::from(h)
            .join("Library")
            .join("Application Support")
            .join(app),
        Some(h) => PathBuf::from(h).join(".local").join("state").join(app),
        // The temp dir is shared between users: keep a per-user directory.
        None => std::env::temp_dir().join(per_user(app)),
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::runner::Output;
    use crate::runner::fake::FakeRunner;
    use std::process::{Command, Stdio};

    pub fn temp_dir() -> PathBuf {
        tempfile::tempdir().unwrap().keep()
    }

    /// A fake runner whose `ps` / `kill` really run (so pid identity and
    /// killing orphans is exercised for real); everything else succeeds.
    pub fn real_ps_runner() -> FakeRunner {
        FakeRunner::new(|c| {
            if c.program == "ps" || c.program == "kill" {
                let out = Command::new(&c.program).args(&c.args).output().unwrap();
                Ok(Output {
                    status: out.status.code().unwrap_or(-1),
                    stdout: String::from_utf8_lossy(&out.stdout).into(),
                    stderr: String::from_utf8_lossy(&out.stderr).into(),
                })
            } else {
                Ok(Output::ok(""))
            }
        })
    }

    fn leases(dir: &Path, runner: FakeRunner) -> Leases {
        let mut l = Leases::new(dir, Arc::new(runner), "adb", Duration::ZERO);
        l.poll = Duration::from_millis(10);
        l.kill_grace = Duration::from_millis(500);
        l
    }

    #[tokio::test]
    async fn device_lease_acquire_busy_release() {
        let dir = temp_dir();
        let l = leases(&dir, FakeRunner::default());
        let mut a = l
            .acquire_device(
                "emu-1",
                Platform::Android,
                Some("claude-code 1".into()),
                true,
            )
            .await
            .unwrap();
        a.update(|r| r.session_id = Some("S1".into())).unwrap();
        // flock is per open file, so a second handle in-process conflicts
        // exactly like another process would.
        let e = l
            .acquire_device("emu-1", Platform::Android, None, true)
            .await
            .err()
            .unwrap();
        assert_eq!(e.code, code::DEVICE_BUSY);
        assert!(
            e.message.contains(&format!("pid {}", std::process::id())),
            "{}",
            e.message
        );
        assert!(e.message.contains("session S1"), "{}", e.message);
        assert!(e.message.contains("claude-code 1"), "{}", e.message);
        assert_eq!(l.status("emu-1").await["state"], "leased_by_other");
        drop(a);
        assert!(!dir.join("devices/emu-1.json").exists(), "record removed");
        assert_eq!(l.status("emu-1").await["state"], "available");
        l.acquire_device("emu-1", Platform::Android, None, false)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn waits_for_a_busy_device_up_to_the_timeout() {
        let dir = temp_dir();
        let mut l = leases(&dir, FakeRunner::default());
        l.wait = Duration::from_secs(5);
        let a = l
            .acquire_device("d", Platform::Ios, None, true)
            .await
            .unwrap();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(a);
        });
        l.acquire_device("d", Platform::Ios, None, true)
            .await
            .unwrap();
        t.join().unwrap();
    }

    #[tokio::test]
    async fn stale_records_are_reaped_without_remove_all() {
        let dir = temp_dir();
        let reg = Registry::new(&dir);
        // Records left by a dead process: lock free, record present.
        let dead = DeviceRecord {
            pid: 999_999,
            ident: "x".into(),
            device: "emu-1".into(),
            platform: Platform::Android,
            session_id: Some("S".into()),
            host_port: Some(8200),
            started_at: 0,
            client: None,
            helper: Some(ProcId {
                pid: 999_998,
                ident: "Thu Jan  1 00:00:00 1970 adb shell am instrument".into(),
            }),
        };
        reg.ensure(DEVICES).unwrap();
        reg.ensure(PORTS).unwrap();
        fs::write(
            dir.join("devices/emu-1.json"),
            serde_json::to_vec(&dead).unwrap(),
        )
        .unwrap();
        let port = PortRecord {
            pid: 999_999,
            port: 8200,
            device: "emu-1".into(),
            platform: Platform::Android,
            forwarder: None,
        };
        fs::write(
            dir.join("ports/8200.json"),
            serde_json::to_vec(&port).unwrap(),
        )
        .unwrap();
        let ios = PortRecord {
            pid: 999_999,
            port: 8100,
            device: "U".into(),
            platform: Platform::Ios,
            forwarder: Some(ProcId {
                pid: 4242,
                ident: "Mon iproxy 8100:8100 -u U".into(),
            }),
        };
        fs::write(
            dir.join("ports/8100.json"),
            serde_json::to_vec(&ios).unwrap(),
        )
        .unwrap();

        // pid 4242 is still the recorded iproxy; 999_998 is gone.
        let runner = FakeRunner::new(|c| {
            Ok(if c.program == "ps" && c.args[1] == "4242" {
                Output::ok("Mon iproxy 8100:8100 -u U\n")
            } else if c.program == "ps" {
                Output::fail(1, "")
            } else {
                Output::ok("")
            })
        });
        let l = leases(&dir, runner.clone());
        let mut reaped = l.sweep().await;
        reaped.sort();
        assert_eq!(reaped, ["devices/emu-1", "ports/8100", "ports/8200"]);
        let lines = runner.lines();
        assert!(lines.contains(&"adb -s emu-1 forward --remove tcp:8200".to_string()));
        assert!(lines.contains(&"kill -TERM 4242".to_string()), "{lines:?}");
        assert!(
            !lines
                .iter()
                .any(|l| l.contains("999998") && l.starts_with("kill"))
        );
        assert!(!lines.iter().any(|l| l.contains("--remove-all")));
        assert!(reg.records(DEVICES).is_empty() && reg.records(PORTS).is_empty());
        // A second sweep has nothing to do.
        assert!(l.sweep().await.is_empty());
    }

    #[tokio::test]
    async fn taking_a_stale_device_lease_removes_the_dead_holders_forward() {
        let dir = temp_dir();
        let dead = DeviceRecord {
            pid: 999_999,
            ident: "x".into(),
            device: "emu-1".into(),
            platform: Platform::Android,
            session_id: Some("S".into()),
            host_port: Some(8207),
            started_at: 0,
            client: None,
            helper: None,
        };
        let port = PortRecord {
            pid: 999_999,
            port: 8207,
            device: "emu-1".into(),
            platform: Platform::Android,
            forwarder: None,
        };
        let reg = Registry::new(&dir);
        reg.ensure(DEVICES).unwrap();
        reg.ensure(PORTS).unwrap();
        fs::write(
            dir.join("devices/emu-1.json"),
            serde_json::to_vec(&dead).unwrap(),
        )
        .unwrap();
        fs::write(
            dir.join("ports/8207.json"),
            serde_json::to_vec(&port).unwrap(),
        )
        .unwrap();
        let runner = FakeRunner::default();
        let l = leases(&dir, runner.clone());
        l.acquire_device("emu-1", Platform::Android, None, false)
            .await
            .unwrap();
        assert!(
            runner
                .lines()
                .contains(&"adb -s emu-1 forward --remove tcp:8207".to_string())
        );
        assert!(!dir.join("ports/8207.json").exists());
    }

    #[tokio::test]
    async fn sweep_does_not_report_cleanly_released_leases() {
        let dir = temp_dir();
        let l = leases(&dir, FakeRunner::default());
        // Listed by a sweep, then released cleanly before it is locked.
        drop(l.lease_port(8209, "d", Platform::Android).await.unwrap());
        assert!(!l.reap_if_stale(PORTS, "8209").await);
        // A held lease is never stale either.
        let _held = l.lease_port(8211, "d", Platform::Android).await.unwrap();
        assert!(!l.reap_if_stale(PORTS, "8211").await);
        assert!(l.sweep().await.is_empty());
    }

    #[tokio::test]
    async fn a_recycled_pid_is_not_killed() {
        let dir = temp_dir();
        let runner = FakeRunner::new(|c| {
            Ok(if c.program == "ps" {
                Output::ok("Tue some-other-process\n")
            } else {
                Output::ok("")
            })
        });
        let l = leases(&dir, runner.clone());
        let mut p = l
            .lease_port(8101, "U", Platform::Ios)
            .await
            .unwrap()
            .unwrap();
        p.set_forwarder(Some(ProcId {
            pid: 4242,
            ident: "Mon iproxy 8101:8100 -u U".into(),
        }))
        .unwrap();
        // While the lease is held nothing is stale.
        assert!(l.sweep().await.is_empty());
        // Simulate the holder dying: keep the record, drop only the lock.
        let rec = fs::read(dir.join("ports/8101.json")).unwrap();
        drop(p);
        fs::write(dir.join("ports/8101.json"), rec).unwrap();
        assert_eq!(l.sweep().await, ["ports/8101"]);
        // pid 4242 now belongs to some other process: left alone.
        assert!(!runner.lines().iter().any(|l| l.starts_with("kill")));
    }

    #[tokio::test]
    async fn port_lease_blocks_other_holders() {
        let dir = temp_dir();
        let l = leases(&dir, FakeRunner::default());
        let a = l.lease_port(8200, "a", Platform::Android).await.unwrap();
        assert!(a.is_some());
        assert!(
            l.lease_port(8200, "b", Platform::Android)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(l.port_holder(8200).unwrap().device, "a");
        drop(a);
        assert!(l.port_holder(8200).is_none());
        assert!(
            l.lease_port(8200, "b", Platform::Android)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn force_release_kills_the_verified_holder_only() {
        let dir = temp_dir();
        let holder: Arc<std::sync::Mutex<Option<DeviceLease>>> = Default::default();
        let h2 = holder.clone();
        // ps identifies pid 777 as the holder; `kill` makes it "die".
        let runner = FakeRunner::new(move |c| {
            Ok(match c.program.as_str() {
                "ps" if c.args[1] == "777" => Output::ok("Wed agentic-app-tester\n"),
                "kill" => {
                    h2.lock().unwrap().take();
                    Output::ok("")
                }
                _ => Output::ok(""),
            })
        });
        let l = leases(&dir, runner.clone());
        let mut lease = l
            .acquire_device("emu-1", Platform::Android, None, false)
            .await
            .unwrap();
        lease
            .update(|r| {
                r.pid = 777;
                r.ident = "Wed agentic-app-tester".into();
            })
            .unwrap();
        *holder.lock().unwrap() = Some(lease);

        let e = l.force_release("emu-1", false).await.unwrap_err();
        assert_eq!(e.code, code::DEVICE_BUSY);
        let v = l.force_release("emu-1", true).await.unwrap();
        assert_eq!(v["released"], true);
        assert_eq!(v["killed_pid"], 777);
        assert!(runner.lines().contains(&"kill -TERM 777".to_string()));
        assert_eq!(l.status("emu-1").await["state"], "available");

        // A holder whose pid no longer matches its identity is not killed.
        let mut lease = l
            .acquire_device("emu-1", Platform::Android, None, false)
            .await
            .unwrap();
        lease.update(|r| r.pid = 778).unwrap();
        let e = l.force_release("emu-1", true).await.unwrap_err();
        assert!(e.message.contains("refusing"), "{}", e.message);
        assert!(
            !runner
                .lines()
                .iter()
                .any(|l| l.contains("778") && l.starts_with("kill"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn state_dirs_are_private_and_shared_ones_are_refused() {
        use std::os::unix::fs::PermissionsExt;
        let root = temp_dir().join("state");
        let reg = Registry::new(&root);
        assert!(reg.try_lock(DEVICES, "d").unwrap().is_some());
        for d in [root.clone(), root.join(DEVICES)] {
            let mode = fs::metadata(&d).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", d.display());
        }
        // A world-writable (e.g. shared /tmp) directory is not trusted.
        fs::set_permissions(&root, fs::Permissions::from_mode(0o777)).unwrap();
        let e = reg.try_lock(DEVICES, "d").err().unwrap();
        assert_eq!(e.code, code::LEASE_ERROR);
        assert!(e.message.contains("writable by others"), "{}", e.message);
    }

    #[cfg(unix)]
    #[test]
    fn temp_fallback_is_per_user() {
        assert_eq!(
            per_user("agentic-app-tester"),
            format!("agentic-app-tester-{}", current_uid())
        );
    }

    #[tokio::test]
    async fn similar_device_ids_do_not_share_a_lease() {
        let l = leases(&temp_dir(), FakeRunner::default());
        let _a = l
            .acquire_device("10.0.0.5:5555", Platform::Android, None, false)
            .await
            .unwrap();
        l.acquire_device("10.0.0.5_5555", Platform::Android, None, false)
            .await
            .unwrap();
        assert_eq!(l.status("10.0.0.5_5555").await["state"], "available");
    }

    #[test]
    fn device_ids_become_safe_file_names() {
        assert_eq!(file_name("192.168.1.5:5555"), "192.168.1.5%3A5555");
        assert_eq!(file_name("../x"), "..%2Fx");
        assert_eq!(file_name("00008030-001A"), "00008030-001A");
        // Distinct ids never share a lock file.
        assert_ne!(file_name("10.0.0.5:5555"), file_name("10.0.0.5_5555"));
        assert_ne!(file_name("a%3A"), file_name("a:"));
    }

    // ---- multi-process tests: the test binary re-executes itself ----

    const CHILD_DIR: &str = "AAT_LEASE_TEST_CHILD_DIR";
    const CHILD_MODE: &str = "AAT_LEASE_TEST_CHILD_MODE";

    fn spawn_child(test: &str, dir: &Path, mode: &str) -> std::process::Child {
        Command::new(std::env::current_exe().unwrap())
            .args([test, "--exact", "--nocapture", "--test-threads=1"])
            .env(CHILD_DIR, dir)
            .env(CHILD_MODE, mode)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    /// Child -> parent report: `<dir>/report-<pid>` holds `value`.
    fn report(dir: &Path, value: impl std::fmt::Display) {
        let pid = std::process::id();
        let tmp = dir.join(format!("tmp-{pid}"));
        fs::write(&tmp, value.to_string()).unwrap();
        fs::rename(tmp, dir.join(format!("report-{pid}"))).unwrap();
    }

    /// Waits (up to 60 s) for the child's report.
    fn read_report(dir: &Path, child: &mut std::process::Child) -> String {
        let path = dir.join(format!("report-{}", child.id()));
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Ok(v) = fs::read_to_string(&path) {
                return v;
            }
            if let Some(status) = child.try_wait().unwrap() {
                panic!("child exited ({status}) without reporting");
            }
            assert!(Instant::now() < deadline, "child did not report in time");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Child half of the multi-process tests (a no-op in a normal run).
    #[tokio::test]
    async fn lease_child_process() {
        let (Some(dir), Ok(mode)) = (std::env::var_os(CHILD_DIR), std::env::var(CHILD_MODE)) else {
            return;
        };
        let dir = PathBuf::from(dir);
        let l = Leases::new(&dir, Arc::new(real_ps_runner()), "adb", Duration::ZERO);
        if mode == "ports" {
            let alloc = crate::transport::ports::PortAllocator::new(
                [8200, 8299],
                Arc::new(|_| true),
                Platform::Android,
                Arc::new(l),
            );
            let port = alloc.allocate("dev", None).await.unwrap();
            report(&dir, port);
            // Hold the lease until the parent has seen every child's port.
            let give_up = Instant::now() + Duration::from_secs(120);
            while !dir.join("release").exists() && Instant::now() < give_up {
                std::thread::sleep(Duration::from_millis(20));
            }
            return;
        }
        // mode == "holder": lease a device + port with an orphan-to-be helper.
        // Deliberately never waited on: it must outlive this process.
        #[allow(clippy::zombie_processes)]
        let helper = Command::new("sleep").arg("60").spawn().unwrap();
        let mut d = l
            .acquire_device("emu-9", Platform::Android, Some("child".into()), false)
            .await
            .unwrap();
        let helper = l.identify(Some(helper.id())).await;
        d.update(|r| {
            r.session_id = Some("CHILD".into());
            r.helper = helper.clone();
        })
        .unwrap();
        let p = l
            .lease_port(8250, "emu-9", Platform::Android)
            .await
            .unwrap()
            .unwrap();
        report(&dir, helper.unwrap().pid);
        let _keep = (d, p);
        // Held until the parent SIGKILLs us (bounded, in case it never does).
        std::thread::sleep(Duration::from_secs(120));
    }

    #[test]
    fn concurrent_processes_never_share_a_port() {
        if std::env::var_os(CHILD_DIR).is_some() {
            return;
        }
        let dir = temp_dir();
        let mut kids: Vec<_> = (0..8)
            .map(|_| spawn_child("lease::tests::lease_child_process", &dir, "ports"))
            .collect();
        let mut ports: Vec<u16> = kids
            .iter_mut()
            .map(|k| read_report(&dir, k).parse().unwrap())
            .collect();
        fs::write(dir.join("release"), "").unwrap();
        for k in &mut kids {
            assert!(k.wait().unwrap().success());
        }
        ports.sort();
        let n = ports.len();
        ports.dedup();
        assert_eq!(ports.len(), n, "duplicate ports handed out: {ports:?}");
        assert!(ports.iter().all(|p| (8200..=8299).contains(p)));
    }

    #[tokio::test]
    async fn sigkilled_holder_frees_its_leases_and_is_cleaned_up() {
        if std::env::var_os(CHILD_DIR).is_some() {
            return;
        }
        let dir = temp_dir();
        let mut child = spawn_child("lease::tests::lease_child_process", &dir, "holder");
        let helper_pid: u32 = read_report(&dir, &mut child).parse().unwrap();

        let runner = real_ps_runner();
        let l = leases(&dir, runner.clone());
        let e = l
            .acquire_device("emu-9", Platform::Android, None, true)
            .await
            .err()
            .unwrap();
        assert_eq!(e.code, code::DEVICE_BUSY);
        assert!(
            e.message.contains(&format!("pid {}", child.id())),
            "{}",
            e.message
        );
        assert!(e.message.contains("session CHILD"), "{}", e.message);
        assert!(
            l.lease_port(8250, "x", Platform::Android)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(l.status("emu-9").await["state"], "leased_by_other");

        child.kill().unwrap(); // SIGKILL
        child.wait().unwrap();

        let mut reaped = l.sweep().await;
        reaped.sort();
        assert_eq!(reaped, ["devices/emu-9", "ports/8250"]);
        assert!(
            runner
                .lines()
                .contains(&"adb -s emu-9 forward --remove tcp:8250".to_string())
        );
        assert!(runner.lines().contains(&format!("kill -TERM {helper_pid}")));
        // The orphaned helper is gone (reaped by init once killed).
        let gone = (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            !Command::new("kill")
                .args(["-0", &helper_pid.to_string()])
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success()
        });
        assert!(gone, "orphaned helper {helper_pid} still running");
        l.acquire_device("emu-9", Platform::Android, None, false)
            .await
            .unwrap();
        assert!(
            l.lease_port(8250, "x", Platform::Android)
                .await
                .unwrap()
                .is_some()
        );
    }
}
