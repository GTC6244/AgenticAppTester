//! Maps xcodebuild / go-ios output to specific `transport` error codes with
//! remediation text, so the agent (and its user) know what to fix.

use crate::error::{ToolError, code};

/// How many output lines a provisioning error carries.
pub const TAIL_LINES: usize = 30;

struct Rule {
    code: &'static str,
    what: &'static str,
    hint: &'static str,
    /// Matches one lowercased output line.
    matches: fn(&str) -> bool,
}

/// Checked in order; the first rule matching any line wins.
const RULES: &[Rule] = &[
    Rule {
        code: code::DEVICE_LOCKED,
        what: "the device is locked, so XCTest cannot launch WebDriverAgent",
        hint: "Set devices.\"<udid>\".pin and pair the ESP32 keyboard (ios.bt_kbd_port) so start_session unlocks the \
               phone itself and relaunches WDA; otherwise unlock it with `bt-kbd key space` plus the passcode, then call \
               start_session again.",
        matches: |l| {
            (l.contains("unlock ") && l.contains("to continue"))
                || l.contains("because the device is locked")
                || l.contains("device is locked")
                || l.contains("devicelocked")
                || l.contains("device was locked")
        },
    },
    Rule {
        code: code::TUNNEL_MISSING,
        what: "iOS 17+ needs a RemoteXPC tunnel to start XCTest, and none is running",
        hint: "One-time setup: run the go-ios tunnel agent as a launchd/systemd service (`sudo ios tunnel start`, \
               see the README), or switch to ios.wda.provisioner = \"xcodebuild\" on macOS, which needs no tunnel. This \
               server never runs sudo itself.",
        matches: |l| {
            l.contains("missing tunnel address")
                || l.contains("failed to get tunnel info")
                || l.contains("to start the tunnel, run")
        },
    },
    Rule {
        code: code::KEYCHAIN_LOCKED,
        what: "codesign could not use the signing key because the keychain is locked",
        hint: "Unlock the login keychain (`security unlock-keychain`), or set ios.wda.keychain_path and put its \
               password in $AAT_KEYCHAIN_PASSWORD so it is unlocked before each build.",
        matches: |l| {
            l.contains("errsecinternalcomponent") || l.contains("user interaction is not allowed")
        },
    },
    Rule {
        code: code::PROFILE_EXPIRED,
        what: "the provisioning profile for WebDriverAgent has expired",
        hint: "Free Apple accounts get 7-day profiles. Rebuild with ios.wda.allow_provisioning_updates = true (Xcode \
               renews it), or download a fresh profile in Xcode > Settings > Accounts, then delete the WDA build cache \
               (ios.wda.cache_dir) and call start_session again.",
        matches: |l| l.contains("profile") && l.contains("expired"),
    },
    Rule {
        code: code::DEVELOPER_CERT_NOT_TRUSTED,
        what: "the device does not trust the developer certificate WebDriverAgent is signed with",
        hint: "One-time setup on the iPhone: Settings > General > VPN & Device Management, tap your developer app \
               certificate and choose Trust. It stays trusted for later builds signed by the same team.",
        matches: |l| {
            l.contains("not been explicitly trusted")
                || l.contains("certificate is not trusted")
                || l.contains("untrusted developer")
        },
    },
    Rule {
        code: code::SIGNING_IDENTITY_MISSING,
        what: "no usable code signing identity for the configured team",
        hint: "Check ios.wda.team_id is the team ID (the OU of the certificate, see `security find-certificate -c \
               \"Apple Development\" -p | openssl x509 -noout -subject`, not the ID in the certificate name), that the \
               Apple ID is signed in under Xcode > Settings > Accounts, and that `security find-identity -v -p \
               codesigning` lists a valid Apple Development identity.",
        matches: |l| {
            l.contains("no signing certificate")
                || l.contains("no account for team")
                || l.contains("no certificate for team")
                || l.contains("no identity found")
                || l.contains("pkcs12")
        },
    },
    Rule {
        code: code::PROFILE_MISSING,
        what: "no provisioning profile matches the WebDriverAgent bundle id and this device",
        hint: "Set ios.wda.allow_provisioning_updates = true so Xcode creates the profile and registers the device, or \
               install a matching .mobileprovision by hand (see the README provisioning guide).",
        matches: |l| {
            l.contains("no profiles for")
                || l.contains("doesn't include the currently selected device")
                || l.contains("valid provisioning profile for this executable was not found")
                || l.contains("no matching provisioning profiles")
        },
    },
];

/// The last `n` lines of `text`.
pub fn tail(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

/// Classifies provisioning output. Returns `None` when nothing is recognised.
pub fn classify(output: &str) -> Option<ToolError> {
    let lines: Vec<(String, &str)> = output
        .lines()
        .map(|l| (l.to_ascii_lowercase(), l.trim()))
        .collect();
    RULES.iter().find_map(|r| {
        let (_, line) = lines.iter().find(|(lower, _)| (r.matches)(lower))?;
        Some(
            ToolError::transport(
                r.code,
                format!(
                    "{}: {line}\n--- last output ---\n{}",
                    r.what,
                    tail(output, TAIL_LINES)
                ),
            )
            .with_hint(r.hint),
        )
    })
}

/// A provisioning step failed: a specific error when the output is
/// recognised, else `fallback` with the output tail.
pub fn failure(
    output: &str,
    fallback: &'static str,
    what: &str,
    hint: impl Into<String>,
) -> ToolError {
    classify(output).unwrap_or_else(|| {
        let mut errors: Vec<&str> = Vec::new();
        for l in output.lines().map(str::trim) {
            if l.contains("error:") && !errors.contains(&l) && errors.len() < 20 {
                errors.push(l);
            }
        }
        let errors = if errors.is_empty() {
            String::new()
        } else {
            format!("\n--- errors ---\n{}", errors.join("\n"))
        };
        ToolError::transport(
            fallback,
            format!(
                "{what}{errors}\n--- last output ---\n{}",
                tail(output, TAIL_LINES)
            ),
        )
        .with_hint(hint)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code_of(fixture: &str) -> Option<&'static str> {
        classify(fixture).map(|e| {
            assert!(e.is_transport());
            assert!(e.hint.is_some());
            e.code
        })
    }

    // Captured from xcodebuild 26.3 / go-ios 1.3.2 against an iOS 27 iPhone
    // (paths, device names and UDIDs anonymised).
    #[test]
    fn captured_xcodebuild_and_go_ios_output() {
        let cases = [
            (
                include_str!("fixtures/xcodebuild_no_signing_certificate.txt"),
                code::SIGNING_IDENTITY_MISSING,
            ),
            (
                include_str!("fixtures/xcodebuild_no_account.txt"),
                code::SIGNING_IDENTITY_MISSING,
            ),
            (
                include_str!("fixtures/xcodebuild_no_profiles.txt"),
                code::PROFILE_MISSING,
            ),
            (
                include_str!("fixtures/xcodebuild_device_locked.txt"),
                code::DEVICE_LOCKED,
            ),
            (
                include_str!("fixtures/goios_tunnel_ls_no_agent.txt"),
                code::TUNNEL_MISSING,
            ),
            (
                include_str!("fixtures/goios_runwda_no_tunnel.txt"),
                code::TUNNEL_MISSING,
            ),
        ];
        for (text, want) in cases {
            assert_eq!(code_of(text), Some(want), "{text}");
        }
    }

    // Reconstructed from the messages Xcode / CoreDevice / go-ios print for
    // these failures (not reproducible on demand).
    #[test]
    fn known_trust_expiry_and_keychain_messages() {
        let cases = [
            (
                include_str!("fixtures/xcodebuild_untrusted_developer.txt"),
                code::DEVELOPER_CERT_NOT_TRUSTED,
            ),
            (
                include_str!("fixtures/goios_untrusted_developer.txt"),
                code::DEVELOPER_CERT_NOT_TRUSTED,
            ),
            (
                include_str!("fixtures/xcodebuild_profile_expired.txt"),
                code::PROFILE_EXPIRED,
            ),
            (
                include_str!("fixtures/xcodebuild_keychain_locked.txt"),
                code::KEYCHAIN_LOCKED,
            ),
        ];
        for (text, want) in cases {
            assert_eq!(code_of(text), Some(want), "{text}");
        }
    }

    #[test]
    fn tunnel_error_names_the_command_and_carries_output() {
        let e = classify(include_str!("fixtures/goios_runwda_no_tunnel.txt")).unwrap();
        assert!(e.hint.unwrap().contains("sudo ios tunnel start"));
        assert!(e.message.contains("testmanagerd"), "{}", e.message);
    }

    #[test]
    fn go_ios_agent_warning_alone_is_not_a_failure() {
        let warn = r#"{"level":"WARN","msg":"go-ios agent is not running. You might need to start it with 'ios tunnel start' for ios17+."}"#;
        assert!(classify(warn).is_none());
        assert!(classify("** TEST BUILD SUCCEEDED **").is_none());
    }

    #[test]
    fn unknown_failures_fall_back_with_the_tail() {
        let mut out = vec!["error: lstat(lib_TestingInterop.dylib): No such file".to_string()];
        out.extend((0..50).map(|i| format!("line {i}")));
        let e = failure(&out.join("\n"), code::WDA_BUILD_FAILED, "build failed", "h");
        assert_eq!(e.code, code::WDA_BUILD_FAILED);
        assert!(e.message.contains("line 49") && !e.message.contains("line 5\n"));
        // `error:` lines are kept even when they scrolled out of the tail.
        assert!(
            e.message.contains("--- errors ---\nerror: lstat"),
            "{}",
            e.message
        );
    }
}
