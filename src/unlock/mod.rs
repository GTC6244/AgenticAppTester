//! Lock-screen handling behind one interface. The agent calls
//! `unlock_device`; whether that is adb (Android) or the ESP32 Bluetooth
//! keyboard (iOS) is an implementation detail.

pub mod adb;
pub mod esp32;
pub mod guard;

use std::fmt;

use async_trait::async_trait;
use serde::Serialize;

use crate::error::{Result, ToolError};

/// A lock-screen PIN/passcode. Never printed: `Debug` shows `***` and there is
/// no `Display`.
#[derive(Clone, PartialEq, Eq)]
pub struct Pin(String);

impl Pin {
    /// Accepts printable ASCII without spaces (what both mechanisms can type).
    pub fn new(pin: impl Into<String>) -> Result<Self> {
        let pin = pin.into();
        if pin.is_empty() || pin.len() > 64 {
            return Err(ToolError::invalid("PIN must be 1-64 characters"));
        }
        if !pin.chars().all(|c| c.is_ascii_graphic()) {
            return Err(ToolError::invalid(
                "PIN may only contain printable ASCII characters without spaces",
            ));
        }
        Ok(Self(pin))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_numeric(&self) -> bool {
        self.0.chars().all(|c| c.is_ascii_digit())
    }
}

impl fmt::Debug for Pin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Pin(***)")
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct UnlockOutcome {
    /// Whether the device was locked before the call.
    pub was_locked: bool,
    /// Lock state after the call, if it could be checked.
    pub locked_after: Option<bool>,
    /// Which mechanism was used (informational).
    pub mechanism: &'static str,
}

#[async_trait]
pub trait PinUnlocker: Send + Sync {
    async fn is_locked(&self) -> Result<bool>;
    async fn lock(&self) -> Result<()>;
    async fn unlock(&self, pin: &Pin) -> Result<UnlockOutcome>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_validation_and_redaction() {
        let p = Pin::new("1234").unwrap();
        assert!(p.is_numeric());
        assert_eq!(format!("{p:?}"), "Pin(***)");
        assert!(!Pin::new("abc!").unwrap().is_numeric());
        assert!(Pin::new("").is_err());
        assert!(Pin::new("12 34").is_err());
        assert!(Pin::new("café").is_err());
        // Error messages never echo the PIN.
        assert!(!Pin::new("12 34").unwrap_err().message.contains("12 34"));
    }
}
