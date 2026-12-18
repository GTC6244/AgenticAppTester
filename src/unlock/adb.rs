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

/// Device-shell script that types `pin`; it is piped to `adb shell` over
/// stdin so the PIN is never in the host's process arguments.
///
/// Numeric PINs are sent as one `input keyevent KEYCODE_<d>` per digit, so the
/// PIN is not in any device-side command line either (each `input` process
/// sees only one digit). Other PINs fall back to `input text <pin>`, whose
/// device-side argv does contain the PIN. Commands are chained with `&&` so
/// the first failure becomes the script's (and adb's) exit status.
///
/// The PIN is single-quoted for the shell, so the script is safe whatever
/// printable characters [`Pin`] holds; it does not rely on the caller having
/// rejected shell metacharacters.
pub fn pin_entry_script(pin: &Pin) -> String {
    let body = if pin.is_numeric() {
        pin.expose()
            .chars()
            .map(|d| format!("input keyevent KEYCODE_{d}"))
            .collect::<Vec<_>>()
            .join(" && ")
    } else {
        format!("input text {}", sh_quote(pin.expose()))
    };
    format!("{body}\nexit\n")
}

/// Quotes `s` as one POSIX shell word: wrapped in `'...'`, with each embedded
/// `'` written as `'\''`.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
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
            .shell_stdin_sensitive(&self.serial, pin_entry_script(pin))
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

    /// Asserts the PIN is in no host argv and returns the stdin of the single
    /// command that carried it.
    fn pin_stdin(r: &FakeRunner, pin: &str) -> String {
        let runs = r.runs.lock().unwrap();
        for c in runs.iter() {
            assert!(
                !c.args.iter().any(|a| a.contains(pin)),
                "PIN in argv: {:?}",
                c.args
            );
        }
        let carriers: Vec<_> = runs
            .iter()
            .filter(|c| c.stdin.as_deref().is_some_and(|s| s.contains("input")))
            .collect();
        assert_eq!(carriers.len(), 1);
        let c = carriers[0];
        assert_eq!(c.args, ["-s", "emu-1", "shell"]);
        assert!(c.sensitive);
        assert!(!format!("{c:?}").contains(pin));
        c.stdin.clone().unwrap()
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
                "adb -s emu-1 shell",
                "adb -s emu-1 shell input keyevent KEYCODE_ENTER",
                "adb -s emu-1 shell dumpsys window",
            ]
        );
        assert!(r.runs.lock().unwrap()[3].stdin.is_some());
    }

    #[tokio::test]
    async fn numeric_pin_goes_over_stdin_as_one_keyevent_per_digit() {
        let r = runner(1);
        unlocker(&r)
            .unlock(&Pin::new("4321").unwrap())
            .await
            .unwrap();
        let stdin = pin_stdin(&r, "4321");
        assert_eq!(
            stdin,
            "input keyevent KEYCODE_4 && input keyevent KEYCODE_3 && \
             input keyevent KEYCODE_2 && input keyevent KEYCODE_1\nexit\n"
        );
        // No device-side command line carries the PIN either.
        assert!(!stdin.contains("4321"));
        assert!(!stdin.contains("input text"));
    }

    #[tokio::test]
    async fn alphanumeric_pin_goes_over_stdin_as_input_text() {
        let r = runner(1);
        unlocker(&r)
            .unlock(&Pin::new("ab12C").unwrap())
            .await
            .unwrap();
        assert_eq!(pin_stdin(&r, "ab12C"), "input text 'ab12C'\nexit\n");
    }

    #[test]
    fn pin_entry_script_quotes_shell_metacharacters() {
        let pin = Pin::new("1;reboot$(id)`x`|&'q").unwrap();
        assert_eq!(
            pin_entry_script(&pin),
            "input text '1;reboot$(id)`x`|&'\\''q'\nexit\n"
        );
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
            } else if c.stdin.is_some() {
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
