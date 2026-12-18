//! Persisted guard against passcode lockouts. Every automatic or tool-driven
//! iOS passcode entry is an [`Attempt`]: it takes an exclusive per-device
//! lock (so two unlocks never interleave keystrokes, across processes too),
//! records the attempt *before* the first digit is typed, and clears the
//! record only once the phone is seen unlocked. So a failure, a write error
//! or a server killed mid-typing all leave the device blocked.
//!
//! Records live in `<state_dir>/unlock/<device>.json` (private to the user,
//! like the leases). After [`MAX_FAILURES`] failure, no server process types
//! the passcode on that device until the phone is seen unlocked, the record
//! is deleted, or the cooldown has passed. The cooldown lets at most
//! [`MAX_TOTAL_FAILURES`] attempts through in total: iOS disables the phone
//! (or erases it) after a handful of wrong passcodes, so an unattended
//! server must not keep trying once an hour. A failure time in the future
//! (the clock moved back) blocks too.
//!
//! The record never holds the PIN, only the count, the time and the reason.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::lease::{Held, Registry, file_name, read_json};

/// Directory under the lease state dir holding the records.
pub const UNLOCK: &str = "unlock";

/// Failed attempts after which typing stops (until a reset or the cooldown).
pub const MAX_FAILURES: u32 = 1;

/// Failed attempts without a seen unlock after which only a reset (or
/// deleting the record) allows typing again; the cooldown no longer does.
pub const MAX_TOTAL_FAILURES: u32 = 3;

/// Reason stored while an attempt runs; it stays if the server stops before
/// the outcome is known.
const IN_PROGRESS: &str = "an unlock attempt did not finish (the server stopped while typing?)";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FailureRecord {
    pub failures: u32,
    /// Seconds since the Unix epoch of the last failure.
    pub last_failure_unix: u64,
    /// Why it failed (never contains the PIN).
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct UnlockGuard {
    root: PathBuf,
    device: String,
    path: PathBuf,
    /// How long a failure blocks automatic typing. Zero: until a reset.
    cooldown: Duration,
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

/// A passcode entry in progress: holds the device's unlock lock, and has
/// already counted itself as a failure on disk. Call [`Attempt::succeeded`]
/// or [`Attempt::failed`]; dropping it leaves the failure recorded.
pub struct Attempt {
    guard: UnlockGuard,
    record: FailureRecord,
    _lock: Held,
}

impl std::fmt::Debug for Attempt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Attempt")
            .field("path", &self.guard.path)
            .field("failures", &self.record.failures)
            .finish()
    }
}

impl Attempt {
    /// The phone was seen unlocked: clears the record.
    pub fn succeeded(self) {
        self.guard.reset();
    }

    /// Records why the attempt failed (the count is already on disk).
    pub fn failed(mut self, reason: &str) {
        tracing::warn!(device = %self.guard.device, reason, "passcode attempt failed");
        self.record.reason = reason.to_string();
        if let Err(e) = self.guard.write(&self.record) {
            // The in-progress record (same count) is still there.
            tracing::warn!(path = %self.guard.path.display(), error = %e, "could not store the failure reason");
        }
    }
}

impl UnlockGuard {
    pub fn new(state_dir: &Path, device: &str, cooldown: Duration) -> Self {
        Self {
            root: state_dir.to_path_buf(),
            device: device.to_string(),
            path: state_dir
                .join(UNLOCK)
                .join(format!("{}.json", file_name(device))),
            cooldown,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn record(&self) -> Option<FailureRecord> {
        read_json(&self.path)
    }

    /// The record: `Ok(None)` if there is none, `Err` if one exists but
    /// cannot be read (corrupt, or another user's), which blocks.
    fn state(&self) -> std::result::Result<Option<FailureRecord>, String> {
        match std::fs::symlink_metadata(&self.path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!(
                "the failed-unlock record {} cannot be checked ({e})",
                self.path.display()
            )),
            Ok(_) => self.record().map(Some).ok_or_else(|| {
                format!(
                    "the failed-unlock record {} cannot be read (corrupt, or not owned by this user)",
                    self.path.display()
                )
            }),
        }
    }

    /// `Err(why)` if a record blocks typing now.
    fn blocked(&self, rec: &FailureRecord) -> std::result::Result<(), String> {
        if rec.failures < MAX_FAILURES {
            return Ok(());
        }
        let now = now_unix();
        let until = if rec.failures >= MAX_TOTAL_FAILURES {
            format!(
                "until the phone is seen unlocked ({MAX_TOTAL_FAILURES} failures without an unlock; the cooldown \
                 no longer applies)"
            )
        } else if rec.last_failure_unix > now {
            "until the phone is seen unlocked (the failure is dated in the future: the clock moved back)"
                .to_string()
        } else if self.cooldown.is_zero() {
            "until the phone is seen unlocked".to_string()
        } else if now - rec.last_failure_unix < self.cooldown.as_secs() {
            format!(
                "for another {}s (ios.unlock_failure_cooldown_mins), or until the phone is seen unlocked",
                self.cooldown.as_secs() - (now - rec.last_failure_unix)
            )
        } else {
            return Ok(());
        };
        Err(format!(
            "{} passcode attempt(s) already failed on this device ({}s ago: {}); not typing the passcode \
             again {until}, to avoid a passcode lockout. Check the PIN, unlock the phone yourself (or delete \
             {}), then try again",
            rec.failures,
            now.saturating_sub(rec.last_failure_unix),
            rec.reason,
            self.path.display()
        ))
    }

    /// Starts a passcode entry, or `Err(why)` if typing is not allowed now:
    /// another unlock of this device is running, too many recent failures,
    /// or the guard cannot be read or written (fail closed).
    pub fn begin(&self) -> std::result::Result<Attempt, String> {
        let reg = Registry::new(&self.root);
        let cannot = |e: String| {
            format!("the failed-unlock guard cannot be used ({e}), so no passcode is typed")
        };
        let lock = match reg.try_lock(UNLOCK, &format!("{}.attempt", file_name(&self.device))) {
            Ok(Some(held)) => held,
            Ok(None) => {
                return Err(
                    "another unlock of this device is in progress; not typing the passcode at the same time"
                        .into(),
                );
            }
            Err(e) => return Err(cannot(e.message)),
        };
        let prev = self.state().map_err(|e| {
            format!("{e}; not typing the passcode. Delete it once the phone is unlocked")
        })?;
        if let Some(rec) = &prev {
            self.blocked(rec)?;
        }
        let record = FailureRecord {
            failures: prev.map_or(0, |r| r.failures).saturating_add(1),
            last_failure_unix: now_unix(),
            reason: IN_PROGRESS.into(),
        };
        self.write(&record).map_err(cannot)?;
        Ok(Attempt {
            guard: self.clone(),
            record,
            _lock: lock,
        })
    }

    fn write(&self, rec: &FailureRecord) -> std::result::Result<(), String> {
        Registry::new(&self.root)
            .ensure(UNLOCK)
            .map_err(|e| e.message)?;
        let tmp = self
            .path
            .with_extension(format!("json.tmp.{}", std::process::id()));
        let body = serde_json::to_vec_pretty(rec).map_err(|e| e.to_string())?;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let res = (|| -> std::io::Result<()> {
            use std::io::Write;
            let mut f = opts.open(&tmp)?;
            f.write_all(&body)?;
            f.sync_all()?;
            std::fs::rename(&tmp, &self.path)
        })();
        if res.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        res.map_err(|e| format!("writing {}: {e}", self.path.display()))
    }

    /// Clears the record (the phone was seen unlocked).
    pub fn reset(&self) {
        match std::fs::remove_file(&self.path) {
            Ok(()) => {
                tracing::info!(path = %self.path.display(), "failed-unlock record cleared")
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::warn!(path = %self.path.display(), error = %e, "could not clear the failed-unlock record")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backdate(g: &UnlockGuard, secs: i64) {
        let mut rec = g.record().unwrap();
        rec.last_failure_unix = rec.last_failure_unix.saturating_add_signed(-secs);
        std::fs::write(g.path(), serde_json::to_vec(&rec).unwrap()).unwrap();
    }

    #[test]
    fn a_failure_blocks_other_processes_until_reset() {
        let dir = crate::lease::tests::temp_dir();
        let g = UnlockGuard::new(&dir, "00008030-0001", Duration::ZERO);
        g.begin()
            .unwrap()
            .failed("still locked after typing the passcode");

        // A second guard (as another server process would build) sees it.
        let other = UnlockGuard::new(&dir, "00008030-0001", Duration::ZERO);
        let why = other.begin().err().unwrap();
        assert!(why.contains("already failed"), "{why}");
        assert!(why.contains("still locked after typing"), "{why}");
        assert_eq!(other.record().unwrap().failures, 1);
        assert!(other.path().starts_with(dir.join(UNLOCK)));

        // Other devices are not affected.
        UnlockGuard::new(&dir, "other", Duration::ZERO)
            .begin()
            .unwrap()
            .succeeded();

        other.reset();
        assert!(g.record().is_none());
        g.begin().unwrap().succeeded();
        assert!(g.record().is_none(), "success clears the record");
        g.reset(); // idempotent
    }

    #[test]
    fn the_attempt_is_counted_before_typing() {
        let dir = crate::lease::tests::temp_dir();
        let g = UnlockGuard::new(&dir, "U", Duration::from_secs(600));
        let a = g.begin().unwrap();
        // While typing, the failure is already on disk, so a crash here
        // leaves the device blocked.
        assert_eq!(g.record().unwrap().failures, 1);
        assert_eq!(g.record().unwrap().reason, IN_PROGRESS);
        drop(a);
        let why = g.begin().err().unwrap();
        assert!(why.contains("did not finish"), "{why}");
    }

    #[test]
    fn concurrent_attempts_on_one_device_are_refused() {
        let dir = crate::lease::tests::temp_dir();
        let g = UnlockGuard::new(&dir, "U", Duration::ZERO);
        let a = g.begin().unwrap();
        let why = UnlockGuard::new(&dir, "U", Duration::ZERO)
            .begin()
            .err()
            .unwrap();
        assert!(why.contains("in progress"), "{why}");
        // Another device is independent.
        UnlockGuard::new(&dir, "V", Duration::ZERO)
            .begin()
            .unwrap()
            .succeeded();
        a.succeeded();
        g.begin().unwrap().succeeded();
    }

    #[test]
    fn the_cooldown_expires_but_only_up_to_the_cap() {
        let dir = crate::lease::tests::temp_dir();
        let g = UnlockGuard::new(&dir, "U", Duration::from_secs(600));
        g.begin().unwrap().failed("x");
        let why = g.begin().err().unwrap();
        assert!(why.contains("for another"), "{why}");

        // Past the cooldown, one more attempt is allowed each time...
        for n in 2..=MAX_TOTAL_FAILURES {
            backdate(&g, 601);
            g.begin().unwrap().failed("y");
            assert_eq!(g.record().unwrap().failures, n);
            assert!(g.begin().is_err());
        }
        // ...until the cap, after which the cooldown no longer helps.
        backdate(&g, 100_000);
        let why = g.begin().err().unwrap();
        assert!(why.contains("no longer applies"), "{why}");
        g.reset();
        g.begin().unwrap().succeeded();
    }

    #[test]
    fn a_failure_dated_in_the_future_blocks() {
        let dir = crate::lease::tests::temp_dir();
        let g = UnlockGuard::new(&dir, "U", Duration::from_secs(600));
        g.begin().unwrap().failed("x");
        backdate(&g, -86_400);
        let why = g.begin().err().unwrap();
        assert!(why.contains("clock moved back"), "{why}");
    }

    #[test]
    fn an_unreadable_record_blocks() {
        let dir = crate::lease::tests::temp_dir();
        let g = UnlockGuard::new(&dir, "U", Duration::ZERO);
        g.begin().unwrap().failed("x");
        std::fs::write(g.path(), b"{not json").unwrap();
        let why = g.begin().err().unwrap();
        assert!(why.contains("cannot be read"), "{why}");
    }

    #[cfg(unix)]
    #[test]
    fn records_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::lease::tests::temp_dir();
        let g = UnlockGuard::new(&dir, "U", Duration::ZERO);
        g.begin().unwrap().failed("x");
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(g.path()), 0o600);
        assert_eq!(mode(&dir.join(UNLOCK)), 0o700);
    }

    #[test]
    fn device_ids_cannot_escape_the_directory() {
        let dir = crate::lease::tests::temp_dir();
        let g = UnlockGuard::new(&dir, "../../evil", Duration::ZERO);
        assert_eq!(g.path().parent().unwrap(), dir.join(UNLOCK));
    }
}
