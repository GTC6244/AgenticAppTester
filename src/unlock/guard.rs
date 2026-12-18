//! Persisted guard against passcode lockouts. A failed automatic unlock is
//! recorded per device in the lease state directory
//! (`<state_dir>/unlock/<device>.json`), so no server process types the
//! passcode on that device again until the phone is seen unlocked (or a
//! successful unlock clears the record) or the cooldown has passed. iOS
//! disables the phone after a handful of wrong passcodes, and a restarted
//! server must not start counting from zero.
//!
//! The record never holds the PIN, only the count, the time and the reason.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::lease::{Registry, file_name, read_json};

/// Directory under the lease state dir holding the records.
pub const UNLOCK: &str = "unlock";

/// Failed automatic attempts after which typing stops (until a reset or the
/// cooldown).
pub const MAX_FAILURES: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FailureRecord {
    pub failures: u32,
    /// Seconds since the Unix epoch of the last failure.
    pub last_failure_unix: u64,
    /// Why it failed (never contains the PIN).
    pub reason: String,
}

pub struct UnlockGuard {
    root: PathBuf,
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

impl UnlockGuard {
    pub fn new(state_dir: &Path, device: &str, cooldown: Duration) -> Self {
        Self {
            root: state_dir.to_path_buf(),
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

    /// `Err(why)` if automatic typing is not allowed now: too many recent
    /// failures, or the guard cannot be persisted (fail closed).
    pub fn check(&self) -> std::result::Result<(), String> {
        if let Err(e) = Registry::new(&self.root).ensure(UNLOCK) {
            return Err(format!(
                "the failed-unlock guard cannot be stored ({}), so no passcode is typed",
                e.message
            ));
        }
        let Some(rec) = self.record() else {
            return Ok(());
        };
        if rec.failures < MAX_FAILURES {
            return Ok(());
        }
        let age = now_unix().saturating_sub(rec.last_failure_unix);
        let until = if self.cooldown.is_zero() {
            "until the phone is unlocked (or the record is deleted)".to_string()
        } else if age < self.cooldown.as_secs() {
            format!(
                "for another {}s (ios.unlock_failure_cooldown_mins), or until the phone is unlocked",
                self.cooldown.as_secs() - age
            )
        } else {
            return Ok(());
        };
        Err(format!(
            "{} automatic unlock attempt(s) already failed on this device ({}s ago: {}); not typing the \
             passcode again {until}, to avoid a passcode lockout. Check the PIN, unlock the phone \
             yourself (or delete {}), then call start_session again",
            rec.failures,
            age,
            rec.reason,
            self.path.display()
        ))
    }

    /// Records a failed attempt. Logged, never fails: the caller already
    /// has an error to report.
    pub fn record_failure(&self, reason: &str) {
        let prev = self.record().map_or(0, |r| r.failures);
        let rec = FailureRecord {
            failures: prev.saturating_add(1),
            last_failure_unix: now_unix(),
            reason: reason.to_string(),
        };
        let write = || -> std::io::Result<()> {
            let tmp = self
                .path
                .with_extension(format!("json.tmp.{}", std::process::id()));
            std::fs::write(&tmp, serde_json::to_vec_pretty(&rec).expect("serializes"))?;
            std::fs::rename(&tmp, &self.path)
        };
        let ensured = Registry::new(&self.root).ensure(UNLOCK).map(drop);
        if let Err(e) = ensured
            .map_err(|e| e.message)
            .and_then(|()| write().map_err(|e| e.to_string()))
        {
            tracing::warn!(path = %self.path.display(), error = %e, "could not persist the failed-unlock record");
        }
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

    #[test]
    fn a_failure_blocks_other_processes_until_reset() {
        let dir = crate::lease::tests::temp_dir();
        let g = UnlockGuard::new(&dir, "00008030-0001", Duration::ZERO);
        assert!(g.check().is_ok());
        g.record_failure("still locked after typing the passcode");

        // A second guard (as another server process would build) sees it.
        let other = UnlockGuard::new(&dir, "00008030-0001", Duration::ZERO);
        let why = other.check().unwrap_err();
        assert!(why.contains("already failed"), "{why}");
        assert!(why.contains("still locked after typing"), "{why}");
        assert_eq!(other.record().unwrap().failures, 1);
        assert!(other.path().starts_with(dir.join(UNLOCK)));

        // Other devices are not affected.
        assert!(
            UnlockGuard::new(&dir, "other", Duration::ZERO)
                .check()
                .is_ok()
        );

        other.reset();
        assert!(g.check().is_ok());
        assert!(g.record().is_none());
        g.reset(); // idempotent
    }

    #[test]
    fn the_cooldown_expires() {
        let dir = crate::lease::tests::temp_dir();
        let g = UnlockGuard::new(&dir, "U", Duration::from_secs(600));
        g.record_failure("x");
        let why = g.check().unwrap_err();
        assert!(why.contains("for another"), "{why}");

        // Backdate the failure past the cooldown.
        let mut rec = g.record().unwrap();
        rec.last_failure_unix -= 601;
        std::fs::write(g.path(), serde_json::to_vec(&rec).unwrap()).unwrap();
        assert!(g.check().is_ok());
        // A new failure after the cooldown blocks again.
        g.record_failure("y");
        assert_eq!(g.record().unwrap().failures, 2);
        assert!(g.check().is_err());
    }

    #[test]
    fn device_ids_cannot_escape_the_directory() {
        let dir = crate::lease::tests::temp_dir();
        let g = UnlockGuard::new(&dir, "../../evil", Duration::ZERO);
        assert_eq!(g.path().parent().unwrap(), dir.join(UNLOCK));
    }
}
