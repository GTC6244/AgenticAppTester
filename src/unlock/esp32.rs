//! iOS unlock through the ESP32 Bluetooth HID keyboard and its `bt-kbd` host
//! driver (https://github.com/GTC6244/ESP32-BT-Keyboard). XCUITest cannot type
//! on the passcode screen, but a paired hardware keyboard can.
//!
//! Invocations (the PIN goes over stdin via `type -`, never in argv):
//!
//! ```text
//! bt-kbd [--port P] status              -> "connected" | "advertising"
//! bt-kbd [--port P] key space           (wake)
//! bt-kbd [--port P] --timeout T type -  (stdin: PIN, plus "\n" if alphanumeric)
//! ```
//!
//! Lock state and locking go through WebDriverAgent (`/wda/locked`, `/wda/lock`).

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;

use super::{Pin, PinUnlocker, UnlockOutcome};
use crate::config::IosWake;
use crate::error::{Result, ToolError, code, redact};
use crate::helper::HelperClient;
use crate::runner::{Cmd, CommandRunner};

pub struct Esp32PinUnlocker {
    pub runner: Arc<dyn CommandRunner>,
    pub bt_kbd: String,
    pub serial_port: Option<String>,
    pub type_timeout_secs: u64,
    pub alphanumeric: bool,
    pub step_delay: Duration,
    pub wake: IosWake,
    /// WebDriverAgent, for lock state. `None` if no session is running.
    pub wda: Option<HelperClient>,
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

    async fn bt_kbd(&self, cmd: Cmd, secret: Option<&str>) -> Result<String> {
        let out = self.runner.run(&cmd).await?;
        if out.success() {
            return Ok(out.stdout.trim().to_string());
        }
        let stderr = redact(out.stderr.trim(), secret.unwrap_or(""));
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

    async fn pause(&self) {
        if !self.step_delay.is_zero() {
            tokio::time::sleep(self.step_delay).await;
        }
    }

    fn wda(&self) -> Result<&HelperClient> {
        self.wda.as_ref().ok_or_else(|| {
            ToolError::app(code::NO_SESSION, "lock state on iOS needs WebDriverAgent")
                .with_hint("Call start_session for this device first.")
        })
    }

    /// Keyboard part of an unlock: check the board, optionally wake the
    /// screen with a key press, then type the passcode (over stdin).
    async fn type_passcode(&self, pin: &Pin, wake: bool) -> Result<()> {
        let status = self.bt_kbd(self.cmd(&["status"]), None).await?;
        if status != "connected" {
            return Err(ToolError::transport(
                code::KEYBOARD_NOT_CONNECTED,
                format!("ESP32 keyboard is not connected to the iPhone (status: {status})"),
            )
            .with_hint("Pair the iPhone with the ESP32 keyboard in Settings > Bluetooth, and keep it in range."));
        }

        if wake {
            self.bt_kbd(self.cmd(&["key", "space"]), None).await?;
        }
        self.pause().await;

        let timeout = self.type_timeout_secs.max(1).to_string();
        let mut input = pin.expose().to_string();
        if self.alphanumeric {
            input.push('\n');
        }
        let cmd = self
            .cmd(&["--timeout", &timeout, "type", "-"])
            .stdin(input)
            .sensitive();
        self.bt_kbd(cmd, Some(pin.expose())).await?;
        self.pause().await;
        Ok(())
    }

    /// Unlocks a phone before WDA runs (so there is no `/wda/locked` to
    /// ask). XCTest's "Unlock ... to Continue" alone does not prove the lock
    /// screen has focus (iOS prints it for the "Enable UI Automation" sheet
    /// too), so the caller must first confirm the phone is locked with
    /// `devicectl` (`IosTransport::unlock_for_launch`), and check again after.
    pub async fn unlock_reported_locked(&self, pin: &Pin) -> Result<()> {
        self.type_passcode(pin, true).await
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
            return Ok(UnlockOutcome {
                was_locked: false,
                locked_after: Some(false),
                mechanism: "esp32-bt-keyboard",
            });
        }

        let woke_by_wda = match (self.wake, &self.wda) {
            (IosWake::WdaUnlock, Some(wda)) => wda.post("/wda/unlock", json!({})).await.is_ok(),
            _ => false,
        };
        self.type_passcode(pin, !woke_by_wda).await?;

        if self.is_locked().await? {
            return Err(ToolError::app(code::UNLOCK_FAILED, "device is still locked after typing the passcode")
                .with_hint("The passcode may be wrong (set alphanumeric=true for alphanumeric passcodes), or the lock screen was not ready. Take a screenshot before retrying."));
        }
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
            wake: IosWake::KeySpace,
            wda,
        }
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
            [
                "/usr/local/bin/bt-kbd --port /dev/cu.usbserial-0001 status",
                "/usr/local/bin/bt-kbd --port /dev/cu.usbserial-0001 key space",
                "/usr/local/bin/bt-kbd --port /dev/cu.usbserial-0001 --timeout 10 type -",
            ]
        );
        let runs = r.runs.lock().unwrap();
        assert_eq!(runs[2].stdin.as_deref(), Some("123456"));
        assert!(runs[2].sensitive);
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
        assert_eq!(
            r.lines(),
            [
                "/usr/local/bin/bt-kbd status",
                "/usr/local/bin/bt-kbd key space",
                "/usr/local/bin/bt-kbd --timeout 10 type -",
            ]
        );
        assert_eq!(r.runs.lock().unwrap()[2].stdin.as_deref(), Some("s3cret\n"));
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
                Output::fail(3, "timed out typing 2468")
            } else {
                Output::ok("")
            })
        });
        let wda = wda_locked_sequence(&[true]).await;
        let e = unlocker(&r, Some(HelperClient::new(wda.uri())), false)
            .unlock(&Pin::new("2468").unwrap())
            .await
            .unwrap_err();
        assert!(e.is_transport());
        assert!(!e.message.contains("2468"), "{}", e.message);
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
