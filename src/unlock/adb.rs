//! Android unlock through native adb input events.

use std::time::Duration;

use async_trait::async_trait;

use super::{Pin, PinUnlocker, UnlockOutcome};
use crate::error::{Result, ToolError, code, redact};
use crate::transport::adb::Adb;

pub struct AdbPinUnlocker {
    pub adb: Adb,
    pub serial: String,
    /// Pause between steps; typing too fast can drop digits.
    pub step_delay: Duration,
}

/// Lock state from `dumpsys window` (key names vary by Android version).
pub fn parse_keyguard(dumpsys: &str) -> Option<bool> {
    for key in [
        "isKeyguardShowing=",
        "mShowingLockscreen=",
        "mDreamingLockscreen=",
        "KeyguardShowing=",
    ] {
        if let Some(rest) = dumpsys.split(key).nth(1) {
            let v = rest.trim_start();
            if v.starts_with("true") {
                return Some(true);
            }
            if v.starts_with("false") && key != "mDreamingLockscreen=" {
                return Some(false);
            }
        }
    }
    None
}

impl AdbPinUnlocker {
    async fn pause(&self) {
        if !self.step_delay.is_zero() {
            tokio::time::sleep(self.step_delay).await;
        }
    }

    async fn keyevent(&self, key: &str) -> Result<()> {
        self.adb
            .shell(&self.serial, ["input", "keyevent", key])
            .await
            .map(drop)
    }
}

#[async_trait]
impl PinUnlocker for AdbPinUnlocker {
    async fn is_locked(&self) -> Result<bool> {
        let out = self.adb.shell(&self.serial, ["dumpsys", "window"]).await?;
        parse_keyguard(&out.stdout).ok_or_else(|| {
            ToolError::transport(
                code::COMMAND_FAILED,
                "could not read keyguard state from dumpsys window",
            )
        })
    }

    async fn lock(&self) -> Result<()> {
        self.keyevent("KEYCODE_SLEEP").await
    }

    async fn unlock(&self, pin: &Pin) -> Result<UnlockOutcome> {
        let was_locked = self.is_locked().await?;
        self.keyevent("KEYCODE_WAKEUP").await?;
        if !was_locked {
            return Ok(UnlockOutcome {
                was_locked,
                locked_after: Some(false),
                mechanism: "adb",
            });
        }
        if !pin.expose().chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err(ToolError::invalid(
                "Android unlock supports letters and digits only (adb `input text` would mangle symbols)",
            ));
        }
        self.pause().await;
        self.adb
            .shell(&self.serial, ["wm", "dismiss-keyguard"])
            .await?;
        self.pause().await;
        self.adb
            .shell_sensitive(&self.serial, ["input", "text", pin.expose()])
            .await
            .map_err(|mut e| {
                e.message = redact(&e.message, pin.expose());
                e
            })?;
        self.pause().await;
        self.keyevent("KEYCODE_ENTER").await?;
        self.pause().await;
        let locked_after = self.is_locked().await?;
        if locked_after {
            return Err(ToolError::app(code::UNLOCK_FAILED, "device is still locked after entering the PIN")
                .with_hint("The PIN may be wrong, or the device enforces a lockout delay. Check the screen (screenshot) before retrying; repeated wrong PINs can wipe some devices."));
        }
        Ok(UnlockOutcome {
            was_locked,
            locked_after: Some(false),
            mechanism: "adb",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::Output;
    use crate::runner::fake::FakeRunner;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Fake whose `dumpsys window` reports locked for the first `n` calls.
    fn runner(locked_calls: usize) -> FakeRunner {
        let seen = Arc::new(AtomicUsize::new(0));
        FakeRunner::new(move |c| {
            Ok(if c.args.iter().any(|a| a == "dumpsys") {
                let i = seen.fetch_add(1, Ordering::SeqCst);
                Output::ok(format!("    isKeyguardShowing={}\n", i < locked_calls))
            } else {
                Output::ok("")
            })
        })
    }

    fn unlocker(r: &FakeRunner) -> AdbPinUnlocker {
        AdbPinUnlocker {
            adb: Adb::new(Arc::new(r.clone()), "adb"),
            serial: "emu-1".into(),
            step_delay: Duration::ZERO,
        }
    }

    #[tokio::test]
    async fn unlock_sends_the_expected_adb_sequence() {
        let r = runner(1);
        let out = unlocker(&r)
            .unlock(&Pin::new("4321").unwrap())
            .await
            .unwrap();
        assert!(out.was_locked);
        assert_eq!(out.locked_after, Some(false));
        assert_eq!(
            r.lines(),
            [
                "adb -s emu-1 shell dumpsys window",
                "adb -s emu-1 shell input keyevent KEYCODE_WAKEUP",
                "adb -s emu-1 shell wm dismiss-keyguard",
                "adb -s emu-1 shell input text 4321",
                "adb -s emu-1 shell input keyevent KEYCODE_ENTER",
                "adb -s emu-1 shell dumpsys window",
            ]
        );
        // The PIN-carrying command is marked sensitive (redacted in logs).
        let runs = r.runs.lock().unwrap();
        assert!(runs[3].sensitive);
        assert!(!format!("{:?}", runs[3]).contains("4321"));
    }

    #[tokio::test]
    async fn already_unlocked_only_wakes() {
        let r = runner(0);
        let out = unlocker(&r)
            .unlock(&Pin::new("1111").unwrap())
            .await
            .unwrap();
        assert!(!out.was_locked);
        assert_eq!(
            r.lines(),
            [
                "adb -s emu-1 shell dumpsys window",
                "adb -s emu-1 shell input keyevent KEYCODE_WAKEUP"
            ]
        );
    }

    #[tokio::test]
    async fn still_locked_is_app_error_without_pin() {
        let r = runner(usize::MAX);
        let e = unlocker(&r)
            .unlock(&Pin::new("9999").unwrap())
            .await
            .unwrap_err();
        assert_eq!(e.code, code::UNLOCK_FAILED);
        assert!(!e.is_transport());
        assert!(!e.message.contains("9999"));
    }

    #[tokio::test]
    async fn failing_input_command_does_not_leak_pin() {
        let r = FakeRunner::new(|c| {
            Ok(if c.args.iter().any(|a| a == "dumpsys") {
                Output::ok("isKeyguardShowing=true")
            } else if c.args.iter().any(|a| a == "text") {
                Output::fail(1, "error typing 5555")
            } else {
                Output::ok("")
            })
        });
        let e = unlocker(&r)
            .unlock(&Pin::new("5555").unwrap())
            .await
            .unwrap_err();
        assert!(e.is_transport());
        assert!(!e.message.contains("5555"), "{}", e.message);
    }

    #[tokio::test]
    async fn lock_and_is_locked() {
        let r = runner(1);
        let u = unlocker(&r);
        assert!(u.is_locked().await.unwrap());
        u.lock().await.unwrap();
        assert_eq!(
            r.lines()[1],
            "adb -s emu-1 shell input keyevent KEYCODE_SLEEP"
        );
    }

    #[test]
    fn keyguard_parsing() {
        assert_eq!(
            parse_keyguard("  mShowingLockscreen=true mShowingDream=false"),
            Some(true)
        );
        assert_eq!(parse_keyguard("isKeyguardShowing=false"), Some(false));
        assert_eq!(parse_keyguard("nothing here"), None);
    }
}
