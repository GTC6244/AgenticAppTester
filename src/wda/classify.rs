//! Maps xcodebuild / go-ios output to specific `transport` error codes with
//! remediation text, so the agent (and its user) know what to fix.

use crate::error::{ToolError, code};

/// How many output lines a provisioning error carries.
pub const TAIL_LINES: usize = 30;

const XCODE_TOO_OLD_HINT: &str = "Install an Xcode that supports the device's iOS version (its iOS SDK, see \
     `xcodebuild -showsdks`, must have the same major version as the device's iOS, see list_devices os_version; a \
     beta if no release has it yet), select it with `sudo xcode-select -s` or DEVELOPER_DIR (or set \
     ios.wda.xcodebuild), then call start_session again. \"Enable UI Automation\" on the phone does not help.";

struct Rule {
    code: &'static str,
    what: &'static str,
    hint: &'static str,
    /// Matches one lowercased output line.
    matches: fn(&str) -> bool,
}

/// Checked in order; the first rule matching any line wins, except that
/// `xcode_too_old` only wins over `ui_automation_disabled` (see
/// [`classify_except`]).
const RULES: &[Rule] = &[
    Rule {
        // Ahead of `ui_automation_disabled`: an Xcode too old for the
        // device's iOS prints this, then XCTest times out "enabling
        // automation mode" as if UI automation were off.
        code: code::XCODE_TOO_OLD,
        what: "the selected Xcode has no device support for this device's iOS version, so XCTest cannot start \
               WebDriverAgent",
        hint: XCODE_TOO_OLD_HINT,
        matches: |l| {
            l.contains("error locating devicesupport directory")
                || l.contains("could not locate device support files")
                || l.contains("is not supported by this version of xcode")
        },
    },
    Rule {
        code: code::UI_AUTOMATION_DISABLED,
        what: "iOS has not allowed UI automation on this device, so XCTest cannot start WebDriverAgent",
        hint: "On the iPhone: Settings > Developer > check that \"Enable UI Automation\" is on (iOS asks for \
               Touch ID / Face ID or the passcode). The Developer menu only shows with Developer Mode on (Settings > \
               Privacy & Security > Developer Mode). If iOS shows \"Enable UI Automation\" when a session starts, \
               confirm it there; iOS can ask again later (for example after an update or restart), so check the \
               switch even if it was set before. This is not a locked phone: no passcode is typed for it. If the \
               switch is on, check that Xcode supports the device's iOS: list_devices shows os_version and \
               xcode_supported (an Xcode older than the device's iOS fails the same way; that is xcode_too_old).",
        matches: |l| {
            l.contains("enabling automation mode")
                || l.contains("enable ui automation")
                || l.contains("ui automation")
                    && (l.contains("disabled") || l.contains("not enabled"))
                || l.contains("automation mode")
                    && (l.contains("disabled") || l.contains("not enabled"))
        },
    },
    Rule {
        // Xcode's run-destination preflight prints "Unlock <name> to
        // Continue" both for a locked phone and while iOS waits for the
        // "Enable UI Automation" confirmation on an unlocked one, so this is
        // only a candidate: `WdaProvisioner::launch` confirms the lock state
        // before reporting it.
        code: code::DEVICE_LOCKED,
        what: "the device is locked, so XCTest cannot launch WebDriverAgent",
        hint: "Set devices.\"<udid>\".pin and pair the ESP32 keyboard \
               (ios.bt_kbd_port) so start_session unlocks it itself (it types the passcode only after `devicectl` reports the phone \
               locked) and relaunches WDA; otherwise unlock it, then call start_session again. If the phone is not \
               locked, iOS is probably waiting for \"Enable UI Automation\" (Settings > Developer).",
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
    classify_except(output, &[])
}

/// [`classify`], ignoring the rules for the codes in `skip`.
pub fn classify_except(output: &str, skip: &[&str]) -> Option<ToolError> {
    let lines: Vec<(String, &str)> = output
        .lines()
        .map(|l| (l.to_ascii_lowercase(), l.trim()))
        .collect();
    let first = first_match(output, &lines, skip)?;
    if first.code != code::XCODE_TOO_OLD {
        return Some(first);
    }
    // The DeviceSupport line only explains the automation-mode timeout it
    // causes; it can also show up next to an unrelated failure (or on a run
    // that still works), so any other specific cause wins over it.
    let mut others = skip.to_vec();
    others.extend([code::XCODE_TOO_OLD, code::UI_AUTOMATION_DISABLED]);
    Some(first_match(output, &lines, &others).unwrap_or(first))
}

/// The first rule (not in `skip`) matching any of `lines`.
fn first_match(output: &str, lines: &[(String, &str)], skip: &[&str]) -> Option<ToolError> {
    RULES
        .iter()
        .filter(|r| !skip.contains(&r.code))
        .find_map(|r| {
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
    failure_except(output, &[], fallback, what, hint)
}

/// [`failure`], ignoring the rules for the codes in `skip`.
pub fn failure_except(
    output: &str,
    skip: &[&str],
    fallback: &'static str,
    what: &str,
    hint: impl Into<String>,
) -> ToolError {
    classify_except(output, skip).unwrap_or_else(|| {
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
                include_str!("fixtures/xcodebuild_unlock_to_continue.txt"),
                code::DEVICE_LOCKED,
            ),
            (
                include_str!("fixtures/xcodebuild_device_support_timeout.txt"),
                code::XCODE_TOO_OLD,
            ),
            (
                include_str!("fixtures/xcodebuild_device_support_missing.txt"),
                code::XCODE_TOO_OLD,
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

    /// Xcode 26.3 (iOS 26.2 SDK) against an iOS 27.2.1 iPhone with "Enable
    /// UI Automation" on: the DeviceSupport error wins over the automation
    /// timeout it causes.
    #[test]
    fn an_xcode_too_old_for_the_device_is_not_ui_automation() {
        for text in [
            include_str!("fixtures/xcodebuild_device_support_timeout.txt"),
            include_str!("fixtures/xcodebuild_device_support_missing.txt"),
        ] {
            let e = classify(text).unwrap();
            assert_eq!(e.code, code::XCODE_TOO_OLD);
            assert!(
                e.message.contains("Error locating DeviceSupport directory"),
                "{}",
                e.message
            );
            let hint = e.hint.unwrap();
            assert!(hint.contains("Install an Xcode that supports"), "{hint}");
            // Without the rule it would read as UI automation being off.
            assert_eq!(
                classify_except(text, &[code::XCODE_TOO_OLD]).map(|e| e.code),
                Some(code::UI_AUTOMATION_DISABLED)
            );
        }
        // Only the DeviceSupport line, still streaming: classified too
        // (`wait_ready` decides whether to wait on it).
        let first = "2026-12-18 08:39:11.302 xcodebuild[1:2] [MT] DVTDevice: Error locating DeviceSupport \
                     directory using Optional(\"arm64e\") or Optional(\"arm64e\"): nilError";
        assert_eq!(code_of(first), Some(code::XCODE_TOO_OLD));
        assert_eq!(
            code_of("The device's iOS 27.0 is not supported by this version of Xcode."),
            Some(code::XCODE_TOO_OLD)
        );
    }

    /// The DeviceSupport line next to another specific failure: that
    /// failure is the cause, whatever the line order.
    #[test]
    fn other_causes_win_over_the_device_support_line() {
        let ds = "[MT] DVTDevice: Error locating DeviceSupport directory using Optional(\"arm64e\"): nilError";
        for (other, want) in [
            ("Unlock iPhone to Continue", code::DEVICE_LOCKED),
            (
                "error: No profiles for 'com.example.WDA' were found",
                code::PROFILE_MISSING,
            ),
            ("ERROR failed to get tunnel info", code::TUNNEL_MISSING),
        ] {
            for text in [format!("{ds}\n{other}"), format!("{other}\n{ds}")] {
                assert_eq!(code_of(&text), Some(want), "{text}");
            }
        }
        // Skipping the other cause brings the DeviceSupport line back.
        let text = format!("{ds}\nUnlock iPhone to Continue");
        assert_eq!(
            classify_except(&text, &[code::DEVICE_LOCKED]).map(|e| e.code),
            Some(code::XCODE_TOO_OLD)
        );
        // Still ahead of the automation timeout it causes.
        let text = format!("{ds}\nTimed out while enabling automation mode.");
        assert_eq!(code_of(&text), Some(code::XCODE_TOO_OLD));
    }

    /// The automation-mode timeout on a device this Xcode supports (the
    /// captured run minus its DeviceSupport line): not a lock, and no rule
    /// but this one fits.
    #[test]
    fn ui_automation_timeout_is_not_a_lock() {
        let text = include_str!("fixtures/xcodebuild_ui_automation_timeout.txt");
        let e = classify(text).unwrap();
        assert_eq!(e.code, code::UI_AUTOMATION_DISABLED);
        assert!(
            e.message
                .contains("Timed out while enabling automation mode")
        );
        let hint = e.hint.unwrap();
        assert!(hint.contains("Enable UI Automation"));
        assert!(hint.contains("xcode_supported"), "{hint}");
        assert!(classify_except(text, &[code::UI_AUTOMATION_DISABLED]).is_none());
        // The preflight line is only a lock candidate and can be skipped.
        let preflight = include_str!("fixtures/xcodebuild_unlock_to_continue.txt");
        assert!(classify_except(preflight, &[code::DEVICE_LOCKED]).is_none());
        for l in [
            "Enable UI Automation: Touch ID to continue with XCTest",
            "UI Automation is disabled on this device",
        ] {
            assert_eq!(code_of(l), Some(code::UI_AUTOMATION_DISABLED), "{l}");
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
