//! iOS unlock through the ESP32 Bluetooth HID keyboard and its `bt-kbd` host
//! driver (https://github.com/GTC6244/ESP32-BT-Keyboard). XCUITest cannot type
//! on the passcode screen, but a paired hardware keyboard can.
//!
//! Invocations (the PIN goes over stdin via `type -`, never in argv):
//!
//! ```text
//! bt-kbd [--port P] status                 -> "connected" | "advertising"
//! bt-kbd [--port P] key esc                wake the screen (ios.unlock_wake_key)
//!   (settle_delay)
//! bt-kbd [--port P] key a                  bring up the passcode entry (ios.unlock_prompt_key)
//!   (settle_delay)
//! bt-kbd [--port P] key backspace          alphanumeric passcodes only: once per letter key sent
//! bt-kbd [--port P] --timeout T type -     once per character, stdin = that character,
//!   (key_delay between characters)        so no keystroke is dropped
//! bt-kbd [--port P] key enter              only when the passcode does not submit itself
//! bt-kbd [--port P] shortcut home          only if the phone is still locked afterwards
//! ```
//!
//! Which keys are safe on the lock screen was learned on a real iPhone SE
//! (iOS 27): a key on the dark screen wakes it, and a digit on the awake lock
//! screen brings up the passcode entry without being entered (typing the PIN
//! straight after a wake left 5 of 6 dots). Space pressed on the awake lock
//! screen, followed by backspaces, opened the lock-screen Camera instead.
//! So the sequence sends no space, arrow, Tab, Return or backspace before
//! the passcode entry is up: Escape wakes (it only dismisses), and a letter
//! brings up the entry; a numeric passcode field ignores letters, so nothing
//! has to be cleared. Only Escape and lowercase letters are accepted for
//! wake / prompt: a digit would be entered as part of the passcode if the
//! entry were already up, and a 4- or 6-digit field would then submit a
//! wrong code.
//!
//! Every passcode entry goes through the device's [`UnlockGuard`]: one at a
//! time per device (keystrokes of two unlocks would interleave), counted
//! before the first digit, and refused after a recent failure.
//!
//! A 4- or 6-digit numeric passcode submits itself on the last digit, so no
//! Return is pressed (once the phone is unlocked a Return would go to the
//! foreground app). Alphanumeric passcodes (`alphanumeric = true`) and
//! numeric codes of any other length need Return.
//!
//! If the phone is still locked afterwards (wrong PIN, lost keystroke, or a
//! lock-screen app such as Camera opened), Cmd+H returns to the lock screen.
//!
//! With `ios.wake = "wda_unlock"` WebDriverAgent's `/wda/unlock` wakes the
//! screen and brings up the passcode entry instead of the two keys.
//!
//! Lock state and locking go through WebDriverAgent (`/wda/locked`,
//! `/wda/lock`); before WDA runs, the caller checks with devicectl.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;

use super::guard::{Attempt, UnlockGuard};
use super::{Pin, PinUnlocker, UnlockOutcome};
use crate::config::IosWake;
use crate::error::{Result, ToolError, code};
use crate::helper::HelperClient;
use crate::runner::{Cmd, CommandRunner};

/// Default `ios.unlock_wake_key`.
pub const DEFAULT_WAKE_KEY: &str = "esc";
/// Default `ios.unlock_prompt_key`.
pub const DEFAULT_PROMPT_KEY: &str = "a";
/// Pause between lock-state checks while verifying an unlock.
pub const VERIFY_POLL: Duration = Duration::from_millis(500);

pub struct Esp32PinUnlocker {
    pub runner: Arc<dyn CommandRunner>,
    pub bt_kbd: String,
    pub serial_port: Option<String>,
    pub type_timeout_secs: u64,
    pub alphanumeric: bool,
    /// Pause after typing, before the lock state is checked.
    pub step_delay: Duration,
    /// Pause after waking the screen / bringing up the passcode entry, so
    /// the first digit is not swallowed by an animation.
    pub settle_delay: Duration,
    /// Pause between keystrokes.
    pub key_delay: Duration,
    /// How long to keep checking the lock state after typing.
    pub verify_timeout: Duration,
    /// Key that wakes the screen (see [`lock_screen_safe`]).
    pub wake_key: String,
    /// Key that brings up the passcode entry; empty = none.
    pub prompt_key: String,
    pub wake: IosWake,
    /// WebDriverAgent, for lock state. `None` if no session is running.
    pub wda: Option<HelperClient>,
    /// The device's persisted failed-attempt guard.
    pub guard: UnlockGuard,
}

/// Whether the passcode needs Return to submit: everything except 4- and
/// 6-digit numeric codes, which iOS submits on the last digit.
pub fn needs_return(pin: &Pin, alphanumeric: bool) -> bool {
    alphanumeric || !(pin.is_numeric() && matches!(pin.expose().len(), 4 | 6))
}

/// Keys allowed before the passcode entry is up: Escape or a lowercase
/// letter. Space, arrows, Tab, Return and backspace can trigger lock-screen
/// actions (space + backspace opened Camera on a real iPhone), and a digit
/// would become part of the passcode if the entry were already up.
pub fn lock_screen_safe(key: &str) -> bool {
    key == "esc" || (key.len() == 1 && key.chars().all(|c| c.is_ascii_lowercase()))
}

impl Esp32PinUnlocker {
    fn cmd(&self, args: &[&str]) -> Cmd {
        let mut all: Vec<String> = Vec::new();
        if let Some(p) = &self.serial_port {
            all.push("--port".into());
            all.push(p.clone());
        }
        all.extend(args.iter().map(|s| s.to_string()));
        Cmd::new(self.bt_kbd.clone(), all)
    }

    /// Runs bt-kbd. With `secret` (what was typed), stderr that contains it
    /// is withheld from the error: a single passcode character cannot be
    /// redacted without mangling the rest.
    async fn bt_kbd(&self, cmd: Cmd, secret: Option<&str>) -> Result<String> {
        let out = self.runner.run(&cmd).await?;
        if out.success() {
            return Ok(out.stdout.trim().to_string());
        }
        let stderr = match secret {
            Some(s) if !s.is_empty() && out.stderr.contains(s) => {
                "(stderr withheld: it may contain part of the passcode)"
            }
            _ => out.stderr.trim(),
        };
        let what = match out.status {
            1 => "the keyboard board reported an error",
            2 => "bad arguments or the serial port could not be opened",
            3 => "the keyboard board did not answer in time",
            _ => "bt-kbd failed",
        };
        Err(ToolError::transport(
            code::COMMAND_FAILED,
            format!("{what} (`{}` exit {}): {stderr}", cmd.display(), out.status),
        )
        .with_hint("Check the ESP32 is plugged in, the serial port is right (ios.bt_kbd_port / per-device bt_kbd_port), and `bt-kbd status` says connected."))
    }

    async fn key(&self, name: &str) -> Result<()> {
        self.bt_kbd(self.cmd(&["key", name]), None).await.map(drop)
    }

    async fn sleep(d: Duration) {
        if !d.is_zero() {
            tokio::time::sleep(d).await;
        }
    }

    fn wda(&self) -> Result<&HelperClient> {
        self.wda.as_ref().ok_or_else(|| {
            ToolError::app(code::NO_SESSION, "lock state on iOS needs WebDriverAgent")
                .with_hint("Call start_session for this device first.")
        })
    }

    /// Checks before anything is typed: the wake / prompt keys are safe and
    /// the board is connected to the phone.
    async fn preflight(&self) -> Result<()> {
        for k in [&self.wake_key, &self.prompt_key] {
            if !k.is_empty() && !lock_screen_safe(k) {
                return Err(ToolError::invalid(format!(
                    "ios.unlock_wake_key / unlock_prompt_key `{k}` is not safe on the lock screen"
                ))
                .with_hint("Use \"esc\" or a lowercase letter (space, arrows, Tab, Return and backspace can open lock-screen Camera; a digit can end up in the passcode)."));
            }
        }
        if self.wake_key.is_empty() {
            return Err(ToolError::invalid("ios.unlock_wake_key is empty")
                .with_hint("Use \"esc\" (the default)."));
        }
        let status = self.bt_kbd(self.cmd(&["status"]), None).await?;
        if status != "connected" {
            return Err(ToolError::transport(
                code::KEYBOARD_NOT_CONNECTED,
                format!("ESP32 keyboard is not connected to the iPhone (status: {status})"),
            )
            .with_hint("Pair the iPhone with the ESP32 keyboard in Settings > Bluetooth, and keep it in range."));
        }
        Ok(())
    }

    /// Starts a guarded passcode entry (see [`UnlockGuard::begin`]).
    fn begin(&self) -> Result<Attempt> {
        self.guard.begin().map_err(|why| {
            ToolError::app(code::UNLOCK_FAILED, why).with_hint(
                "Nothing was typed. Unlock the phone yourself (or fix the PIN and delete the record named above), then try again.",
            )
        })
    }

    /// Keyboard part of an unlock, after [`Self::preflight`]: unless WDA
    /// already did, wake the screen and bring up the passcode entry; clear
    /// letters an alphanumeric field took; type the passcode one character
    /// at a time (each over stdin); press Return if the passcode does not
    /// submit itself.
    async fn type_passcode(&self, pin: &Pin, wake: bool) -> Result<()> {
        if wake {
            self.key(&self.wake_key).await?;
            if !self.prompt_key.is_empty() {
                Self::sleep(self.settle_delay).await;
                self.key(&self.prompt_key).await?;
            }
        }
        Self::sleep(self.settle_delay).await;
        // An alphanumeric passcode field may have taken the letter keys as
        // characters (the wake key too, if the entry was already up).
        if wake && self.alphanumeric {
            let letters = [&self.wake_key, &self.prompt_key]
                .iter()
                .filter(|k| k.len() == 1)
                .count();
            for _ in 0..letters {
                self.key("backspace").await?;
                Self::sleep(self.key_delay).await;
            }
        }

        let timeout = self.type_timeout_secs.max(1).to_string();
        for (i, ch) in pin.expose().chars().enumerate() {
            if i > 0 {
                Self::sleep(self.key_delay).await;
            }
            let cmd = self
                .cmd(&["--timeout", &timeout, "type", "-"])
                .stdin(ch.to_string())
                .sensitive();
            self.bt_kbd(cmd, Some(&ch.to_string()))
                .await
                .map_err(|mut e| {
                    e.message = format!(
                        "typing passcode character {} of {} failed: {}",
                        i + 1,
                        pin.expose().len(),
                        e.message
                    );
                    e
                })?;
        }
        if needs_return(pin, self.alphanumeric) {
            Self::sleep(self.key_delay).await;
            self.key("enter").await?;
        }
        Self::sleep(self.step_delay).await;
        Ok(())
    }

    /// Unlocks a phone before WDA runs (so there is no `/wda/locked` to
    /// ask). XCTest's "Unlock ... to Continue" alone does not prove the lock
    /// screen has focus (iOS prints it for the "Enable UI Automation" sheet
    /// too), so the caller must first confirm the phone is locked with
    /// `devicectl` (`IosTransport::unlock_for_launch`), and check again after.
    ///
    /// Returns the guarded attempt; the caller reports the outcome on it once
    /// it has checked the lock state. A typing error is recorded here.
    pub async fn unlock_reported_locked(&self, pin: &Pin) -> Result<Attempt> {
        self.preflight().await?;
        let attempt = self.begin()?;
        match self.type_passcode(pin, true).await {
            Ok(()) => Ok(attempt),
            Err(e) => {
                attempt.failed(&e.message);
                Err(e)
            }
        }
    }

    /// After an unlock that left the phone locked: Cmd+H, which leaves a
    /// lock-screen app such as Camera and returns to the lock screen. Best
    /// effort; returns a note for the error message.
    pub async fn back_to_lock_screen(&self) -> String {
        match self
            .bt_kbd(self.cmd(&["shortcut", "home"]), None)
            .await
        {
            Ok(_) => "pressed Cmd+H to return to the lock screen (in case Camera or another lock-screen app opened)".into(),
            Err(e) => format!("Cmd+H to return to the lock screen failed: {}", e.message),
        }
    }

    /// Polls `/wda/locked` until it reports unlocked or `verify_timeout`
    /// passes. Returns the last state.
    async fn locked_after(&self) -> Result<bool> {
        let deadline = tokio::time::Instant::now() + self.verify_timeout;
        loop {
            let locked = self.is_locked().await?;
            if !locked || tokio::time::Instant::now() >= deadline {
                return Ok(locked);
            }
            Self::sleep(VERIFY_POLL).await;
        }
    }
}

#[async_trait]
impl PinUnlocker for Esp32PinUnlocker {
    async fn is_locked(&self) -> Result<bool> {
        let v = self.wda()?.get("/wda/locked").await?;
        v.as_bool().ok_or_else(|| {
            ToolError::transport(
                code::HELPER_PROTOCOL,
                format!("unexpected /wda/locked reply: {v}"),
            )
        })
    }

    async fn lock(&self) -> Result<()> {
        self.wda()?.post("/wda/lock", json!({})).await.map(drop)
    }

    async fn unlock(&self, pin: &Pin) -> Result<UnlockOutcome> {
        // Without WDA the lock state is unknown. Typing blind would put the
        // passcode into whatever text field has focus if the phone is
        // already unlocked, so refuse instead.
        if self.wda.is_none() {
            return Err(ToolError::app(
                code::NO_SESSION,
                "iOS unlock needs WebDriverAgent to check the lock state first",
            )
            .with_hint(
                "Call start_session for this device first (WDA runs fine on a locked phone), then unlock_device.",
            ));
        }
        if !self.is_locked().await? {
            // Seen unlocked: typing may happen again.
            self.guard.reset();
            return Ok(UnlockOutcome {
                was_locked: false,
                locked_after: Some(false),
                mechanism: "esp32-bt-keyboard",
            });
        }

        self.preflight().await?;
        let attempt = self.begin()?;
        let woke_by_wda = match (self.wake, &self.wda) {
            (IosWake::WdaUnlock, Some(wda)) => wda.post("/wda/unlock", json!({})).await.is_ok(),
            _ => false,
        };
        if let Err(e) = self.type_passcode(pin, !woke_by_wda).await {
            attempt.failed(&e.message);
            return Err(e);
        }

        let locked = match self.locked_after().await {
            Ok(l) => l,
            Err(e) => {
                attempt.failed(&format!("lock state unknown after typing: {}", e.message));
                return Err(e);
            }
        };
        if locked {
            let note = self.back_to_lock_screen().await;
            let msg = format!("device is still locked after typing the passcode; {note}");
            attempt.failed(&msg);
            return Err(ToolError::app(code::UNLOCK_FAILED, msg)
                .with_hint("The passcode may be wrong (set alphanumeric=true for alphanumeric passcodes), or the lock screen was not ready. Further attempts on this device are refused for ios.unlock_failure_cooldown_mins or until it is seen unlocked. Take a screenshot before retrying."));
        }
        attempt.succeeded();
        Ok(UnlockOutcome {
            was_locked: true,
            locked_after: Some(false),
            mechanism: "esp32-bt-keyboard",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::Output;
    use crate::runner::fake::FakeRunner;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn board(status: &'static str) -> FakeRunner {
        FakeRunner::new(move |c| {
            Ok(if c.args.iter().any(|a| a == "status") {
                Output::ok(format!("{status}\n"))
            } else {
                Output::ok("ok")
            })
        })
    }

    fn unlocker(r: &FakeRunner, wda: Option<HelperClient>, alphanumeric: bool) -> Esp32PinUnlocker {
        Esp32PinUnlocker {
            runner: Arc::new(r.clone()),
            bt_kbd: "/usr/local/bin/bt-kbd".into(),
            serial_port: Some("/dev/cu.usbserial-0001".into()),
            type_timeout_secs: 10,
            alphanumeric,
            step_delay: Duration::ZERO,
            settle_delay: Duration::ZERO,
            key_delay: Duration::ZERO,
            verify_timeout: Duration::ZERO,
            wake_key: DEFAULT_WAKE_KEY.into(),
            prompt_key: DEFAULT_PROMPT_KEY.into(),
            wake: IosWake::KeySpace,
            wda,
            guard: UnlockGuard::new(
                &crate::lease::tests::temp_dir(),
                "00008030-0001",
                Duration::ZERO,
            ),
        }
    }

    /// The keyboard commands of one unlock, with `port` as the port prefix.
    fn keyboard(port: &str, pin_len: usize, alphanumeric: bool) -> Vec<String> {
        let b = |rest: &str| format!("/usr/local/bin/bt-kbd {port}{rest}");
        let mut v = vec![b("status"), b("key esc"), b("key a")];
        if alphanumeric {
            // One per letter key sent (only the prompt key "a" by default).
            v.push(b("key backspace"));
        }
        v.extend((0..pin_len).map(|_| b("--timeout 10 type -")));
        if alphanumeric {
            v.push(b("key enter"));
        }
        v
    }

    /// What was typed over stdin, in order.
    fn typed(r: &FakeRunner) -> Vec<String> {
        r.runs
            .lock()
            .unwrap()
            .iter()
            .filter_map(|c| c.stdin.clone())
            .collect()
    }

    async fn wda_locked_sequence(states: &[bool]) -> MockServer {
        let s = MockServer::start().await;
        for (i, st) in states.iter().enumerate() {
            Mock::given(method("GET"))
                .and(path("/wda/locked"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"value": st})))
                .up_to_n_times(1)
                .with_priority((i + 1) as u8)
                .mount(&s)
                .await;
        }
        s
    }

    #[tokio::test]
    async fn invokes_bt_kbd_with_pin_on_stdin() {
        let r = board("connected");
        let wda = wda_locked_sequence(&[true, false]).await;
        let out = unlocker(&r, Some(HelperClient::new(wda.uri())), false)
            .unlock(&Pin::new("123456").unwrap())
            .await
            .unwrap();
        assert_eq!(out.locked_after, Some(false));
        assert!(out.was_locked);
        assert_eq!(
            r.lines(),
            keyboard("--port /dev/cu.usbserial-0001 ", 6, false)
        );
        assert_eq!(typed(&r), ["1", "2", "3", "4", "5", "6"]);
        let runs = r.runs.lock().unwrap();
        assert!(
            runs.iter()
                .filter(|c| c.stdin.is_some())
                .all(|c| c.sensitive)
        );
        // PIN never appears in argv.
        assert!(
            runs.iter()
                .all(|c| !c.args.iter().any(|a| a.contains("123456")))
        );
    }

    #[tokio::test]
    async fn alphanumeric_passcode_presses_enter_and_no_port_uses_default() {
        let r = board("connected");
        let wda = wda_locked_sequence(&[true, false]).await;
        let mut u = unlocker(&r, Some(HelperClient::new(wda.uri())), true);
        u.serial_port = None;
        let out = u.unlock(&Pin::new("s3cret").unwrap()).await.unwrap();
        assert_eq!(out.locked_after, Some(false));
        assert_eq!(r.lines(), keyboard("", 6, true));
        assert_eq!(typed(&r).concat(), "s3cret");
    }

    #[tokio::test(start_paused = true)]
    async fn wakes_settles_prompts_then_types_each_digit_with_a_pause() {
        let start = tokio::time::Instant::now();
        let log = Arc::new(std::sync::Mutex::new(Vec::<(u128, String)>::new()));
        let l = log.clone();
        let r = FakeRunner::new(move |c| {
            let what = match c.stdin.as_deref() {
                Some(_) => "type".to_string(),
                None => c.args[c.args.len() - 1].clone(),
            };
            l.lock().unwrap().push((start.elapsed().as_millis(), what));
            Ok(if c.args.iter().any(|a| a == "status") {
                Output::ok("connected")
            } else {
                Output::ok("")
            })
        });
        let mut u = unlocker(&r, None, false);
        u.settle_delay = Duration::from_millis(1500);
        u.key_delay = Duration::from_millis(200);
        u.step_delay = Duration::from_millis(300);
        u.unlock_reported_locked(&Pin::new("123456").unwrap())
            .await
            .unwrap();
        // Typing is done after the last step delay.
        assert_eq!(start.elapsed().as_millis(), 4000 + 300);

        let mut want: Vec<(u128, String)> = vec![
            (0, "status".into()),
            (0, "esc".into()),  // wake
            (1500, "a".into()), // passcode entry (ignored by a numeric field)
        ];
        // Then one keystroke per digit, 200 ms apart; no Return for 6 digits,
        // and nothing that could open a lock-screen app.
        want.extend((0..6).map(|i| (3000 + 200 * i, "type".into())));
        assert_eq!(*log.lock().unwrap(), want);
        assert_eq!(typed(&r), ["1", "2", "3", "4", "5", "6"]);
    }

    #[tokio::test]
    async fn still_locked_presses_cmd_h_to_leave_lock_screen_apps() {
        let r = board("connected");
        let wda = wda_locked_sequence(&[true, true]).await;
        let e = unlocker(&r, Some(HelperClient::new(wda.uri())), false)
            .unlock(&Pin::new("123456").unwrap())
            .await
            .unwrap_err();
        assert_eq!(e.code, code::UNLOCK_FAILED);
        assert!(e.message.contains("Cmd+H"), "{}", e.message);
        let lines = r.lines();
        assert_eq!(
            lines.last().unwrap(),
            "/usr/local/bin/bt-kbd --port /dev/cu.usbserial-0001 shortcut home"
        );
        // Nothing that can open Camera from the lock screen.
        for bad in [
            "space",
            "backspace",
            "up",
            "down",
            "left",
            "right",
            "tab",
            "enter",
        ] {
            assert!(
                !lines.iter().any(|l| l.ends_with(&format!("key {bad}"))),
                "{bad}: {lines:?}"
            );
        }
    }

    #[tokio::test]
    async fn unsafe_wake_or_prompt_keys_are_refused_before_typing() {
        assert!(lock_screen_safe("esc") && lock_screen_safe("a"));
        // A digit would be entered if the passcode entry were already up.
        for bad in [
            "space",
            "backspace",
            "left",
            "enter",
            "tab",
            "f1",
            "A",
            "0",
            "7",
        ] {
            assert!(!lock_screen_safe(bad), "{bad}");
        }
        let r = board("connected");
        let mut u = unlocker(&r, None, false);
        u.prompt_key = "space".into();
        let e = u
            .unlock_reported_locked(&Pin::new("1234").unwrap())
            .await
            .unwrap_err();
        assert!(e.message.contains("not safe"), "{}", e.message);
        assert!(r.lines().is_empty(), "nothing sent: {:?}", r.lines());
        assert!(u.guard.record().is_none(), "nothing typed, nothing counted");
    }

    #[test]
    fn only_self_submitting_passcodes_skip_return() {
        let p = |s: &str| Pin::new(s).unwrap();
        assert!(!needs_return(&p("1234"), false));
        assert!(!needs_return(&p("123456"), false));
        assert!(needs_return(&p("12345"), false), "custom numeric code");
        assert!(needs_return(&p("12345678"), false));
        assert!(needs_return(&p("abcd"), false));
        assert!(needs_return(&p("123456"), true), "alphanumeric = true");
    }

    #[tokio::test]
    async fn wda_wake_skips_the_space_keys() {
        let r = board("connected");
        let wda = wda_locked_sequence(&[true, false]).await;
        Mock::given(method("POST"))
            .and(path("/wda/unlock"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"value": null})))
            .expect(1)
            .mount(&wda)
            .await;
        let mut u = unlocker(&r, Some(HelperClient::new(wda.uri())), false);
        u.wake = IosWake::WdaUnlock;
        u.unlock(&Pin::new("1234").unwrap()).await.unwrap();
        let mut want = keyboard("--port /dev/cu.usbserial-0001 ", 4, false);
        want.retain(|l| !l.ends_with("key esc") && !l.ends_with("key a"));
        assert_eq!(r.lines(), want);
    }

    #[tokio::test]
    async fn verification_polls_until_the_phone_reports_unlocked() {
        let r = board("connected");
        // Locked before, then still locked for two checks while iOS animates.
        let wda = wda_locked_sequence(&[true, true, true, false]).await;
        let mut u = unlocker(&r, Some(HelperClient::new(wda.uri())), false);
        u.verify_timeout = Duration::from_secs(5);
        let out = u.unlock(&Pin::new("1234").unwrap()).await.unwrap();
        assert_eq!(out.locked_after, Some(false));
    }

    #[tokio::test]
    async fn keyboard_not_connected_is_transport_error() {
        let r = board("advertising");
        let wda = wda_locked_sequence(&[true]).await;
        let e = unlocker(&r, Some(HelperClient::new(wda.uri())), false)
            .unlock(&Pin::new("1234").unwrap())
            .await
            .unwrap_err();
        assert_eq!(e.code, code::KEYBOARD_NOT_CONNECTED);
        assert!(e.is_transport());
        assert_eq!(r.lines().len(), 1, "nothing typed");
    }

    #[tokio::test]
    async fn bt_kbd_failure_redacts_pin() {
        let r = FakeRunner::new(|c| {
            Ok(if c.args.iter().any(|a| a == "status") {
                Output::ok("connected")
            } else if c.args.iter().any(|a| a == "type") {
                // bt-kbd echoing the one character it failed to type.
                Output::fail(3, format!("timed out typing {}", c.stdin.clone().unwrap()))
            } else {
                Output::ok("")
            })
        });
        let wda = wda_locked_sequence(&[true]).await;
        let u = unlocker(&r, Some(HelperClient::new(wda.uri())), false);
        let e = u.unlock(&Pin::new("2468").unwrap()).await.unwrap_err();
        assert!(e.is_transport());
        assert!(!e.message.contains("typing 2"), "{}", e.message);
        assert!(e.message.contains("withheld"), "{}", e.message);
        // The keyboard may have typed something: counted, reason without PIN.
        let rec = u.guard.record().unwrap();
        assert_eq!(rec.failures, 1);
        assert!(!rec.reason.contains("typing 2"), "{}", rec.reason);
    }

    #[tokio::test]
    async fn unlock_device_goes_through_the_guard() {
        // A wrong passcode is counted...
        let r = board("connected");
        let wda = wda_locked_sequence(&[true, true]).await;
        let u = unlocker(&r, Some(HelperClient::new(wda.uri())), false);
        u.unlock(&Pin::new("0000").unwrap()).await.unwrap_err();
        assert_eq!(u.guard.record().unwrap().failures, 1);

        // ...so the next unlock_device types nothing, even with another PIN.
        let r2 = board("connected");
        let wda2 = wda_locked_sequence(&[true]).await;
        let mut u2 = unlocker(&r2, Some(HelperClient::new(wda2.uri())), false);
        u2.guard = u.guard.clone();
        let e = u2.unlock(&Pin::new("1234").unwrap()).await.unwrap_err();
        assert_eq!(e.code, code::UNLOCK_FAILED);
        assert!(e.message.contains("already failed"), "{}", e.message);
        assert!(typed(&r2).is_empty());
        assert!(
            !r2.lines().iter().any(|l| l.contains(" key ")),
            "{:?}",
            r2.lines()
        );

        // Seen unlocked: the record is cleared.
        let wda3 = wda_locked_sequence(&[false]).await;
        let mut u3 = unlocker(&r2, Some(HelperClient::new(wda3.uri())), false);
        u3.guard = u.guard.clone();
        u3.unlock(&Pin::new("1234").unwrap()).await.unwrap();
        assert!(u.guard.record().is_none());
    }

    #[tokio::test]
    async fn alphanumeric_clears_every_letter_key() {
        let r = board("connected");
        let wda = wda_locked_sequence(&[true, false]).await;
        let mut u = unlocker(&r, Some(HelperClient::new(wda.uri())), true);
        u.wake_key = "z".into();
        u.unlock(&Pin::new("s3cret").unwrap()).await.unwrap();
        let backspaces = r
            .lines()
            .iter()
            .filter(|l| l.ends_with("key backspace"))
            .count();
        assert_eq!(backspaces, 2, "{:?}", r.lines());
    }

    #[tokio::test]
    async fn still_locked_after_typing_is_app_error() {
        let r = board("connected");
        let wda = wda_locked_sequence(&[true, true]).await;
        let e = unlocker(&r, Some(HelperClient::new(wda.uri())), false)
            .unlock(&Pin::new("0000").unwrap())
            .await
            .unwrap_err();
        assert_eq!(e.code, code::UNLOCK_FAILED);
        assert!(!e.is_transport());
    }

    #[tokio::test]
    async fn without_wda_refuses_and_types_nothing() {
        let r = board("connected");
        let e = unlocker(&r, None, false)
            .unlock(&Pin::new("1357").unwrap())
            .await
            .unwrap_err();
        assert_eq!(e.code, code::NO_SESSION);
        assert!(!e.message.contains("1357"));
        assert!(r.lines().is_empty(), "{:?}", r.lines());
    }

    #[tokio::test]
    async fn already_unlocked_skips_keyboard() {
        let r = board("connected");
        let wda = wda_locked_sequence(&[false]).await;
        let out = unlocker(&r, Some(HelperClient::new(wda.uri())), false)
            .unlock(&Pin::new("0000").unwrap())
            .await
            .unwrap();
        assert!(!out.was_locked);
        assert!(r.lines().is_empty());
    }

    #[tokio::test]
    async fn lock_and_is_locked_use_wda() {
        let s = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/wda/lock"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"value": null})))
            .expect(1)
            .mount(&s)
            .await;
        let s2 = wda_locked_sequence(&[true]).await;
        let r = FakeRunner::default();
        unlocker(&r, Some(HelperClient::new(s.uri())), false)
            .lock()
            .await
            .unwrap();
        assert!(
            unlocker(&r, Some(HelperClient::new(s2.uri())), false)
                .is_locked()
                .await
                .unwrap()
        );
        let e = unlocker(&r, None, false).is_locked().await.unwrap_err();
        assert_eq!(e.code, code::NO_SESSION);
    }
}
