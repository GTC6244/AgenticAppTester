//! Whether the installed Xcode can run XCTest on a device's iOS version.
//!
//! An Xcode whose iOS SDK is older than the device's iOS major version cannot
//! start WebDriverAgent there: xcodebuild prints `Error locating
//! DeviceSupport directory` and XCTest later times out "enabling automation
//! mode", which looks like UI automation being off. Comparing the versions
//! up front (`devicectl` for the device, `xcodebuild -showsdks` for the SDK)
//! fails fast with [`code::XCODE_TOO_OLD`] instead.
//!
//! Only the major version is compared: Xcode runs tests on newer minor
//! releases of the iOS it was built for (an iOS 26.5 device with the iOS 26.2
//! SDK works), but not on the next major release.

use std::time::Duration;

use serde_json::Value;

use super::devicectl_json;
use crate::error::{ToolError, code};
use crate::runner::{Cmd, CommandRunner};

/// iOS version, UDID and CoreDevice identifier of one device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceOs {
    pub udid: String,
    pub identifier: String,
    pub os_version: String,
}

/// Every device `xcrun devicectl list devices` knows (empty when unknown:
/// not macOS, devicectl missing or failing).
pub async fn devicectl_devices(runner: &dyn CommandRunner) -> Vec<DeviceOs> {
    devicectl_json(runner, "devices", &["list", "devices"])
        .await
        .map(|t| parse_devicectl_devices(&t))
        .unwrap_or_default()
}

fn parse_devicectl_devices(json: &str) -> Vec<DeviceOs> {
    let Ok(v) = serde_json::from_str::<Value>(json) else {
        return Vec::new();
    };
    let s = |d: &Value, p: &str| d.pointer(p).and_then(Value::as_str).map(str::to_string);
    v.pointer("/result/devices")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|d| {
            Some(DeviceOs {
                udid: s(d, "/hardwareProperties/udid").unwrap_or_default(),
                identifier: s(d, "/identifier").unwrap_or_default(),
                os_version: s(d, "/deviceProperties/osVersionNumber")?,
            })
        })
        .collect()
}

/// The iOS version of `device` (a UDID or CoreDevice identifier) in `devices`.
pub fn os_version_of<'a>(devices: &'a [DeviceOs], device: &str) -> Option<&'a str> {
    devices
        .iter()
        .find(|d| d.udid.eq_ignore_ascii_case(device) || d.identifier.eq_ignore_ascii_case(device))
        .map(|d| d.os_version.as_str())
}

/// The newest iOS (`iphoneos`) SDK version of the selected Xcode, from
/// `xcodebuild -showsdks -json`. `None` when unknown.
pub async fn ios_sdk_version(runner: &dyn CommandRunner, xcodebuild: &str) -> Option<String> {
    if !cfg!(target_os = "macos") && !cfg!(test) {
        return None;
    }
    let cmd = Cmd::new(xcodebuild, ["-showsdks", "-json"]).timeout(Duration::from_secs(60));
    match runner.run(&cmd).await {
        Ok(out) if out.success() => parse_ios_sdk(&out.stdout),
        _ => None,
    }
}

fn parse_ios_sdk(json: &str) -> Option<String> {
    serde_json::from_str::<Value>(json)
        .ok()?
        .as_array()?
        .iter()
        .filter(|s| s["platform"] == "iphoneos")
        .filter_map(|s| s["sdkVersion"].as_str().or(s["platformVersion"].as_str()))
        .max_by_key(|v| version_key(v))
        .map(str::to_string)
}

/// The leading digits of a version component: "2" -> 2, "0 beta" / "0b1"
/// -> 0, "beta" -> None.
fn component(p: &str) -> Option<u32> {
    let p = p.trim();
    let end = p.find(|c: char| !c.is_ascii_digit()).unwrap_or(p.len());
    p[..end].parse().ok()
}

/// "27.2.1" -> [27, 2, 1] (non-numeric parts count as 0).
fn version_key(v: &str) -> Vec<u32> {
    v.split('.').map(|p| component(p).unwrap_or(0)).collect()
}

/// The major version ("27.0 beta 2" -> 27); `None` if it has no leading
/// number, so an unparseable version never blocks a launch.
fn major(v: &str) -> Option<u32> {
    component(v.split('.').next()?)
}

/// Whether an Xcode with the iOS `sdk` can run XCTest on iOS `device_os`
/// (same or older major version). `None` if either does not parse.
pub fn supports(sdk: &str, device_os: &str) -> Option<bool> {
    Some(major(device_os)? <= major(sdk)?)
}

/// `list_devices` fields for each of `udids`: `os_version` (from devicectl)
/// and `xcode_supported` (whether the iOS SDK of `xcodebuild` covers it);
/// `null` when unknown. `xcodebuild` is `None` when Xcode does not launch
/// WebDriverAgent (go-ios or no provisioner): `xcode_supported` is then
/// always `null`, and `-showsdks` is not run.
pub async fn list_fields(
    runner: &dyn CommandRunner,
    xcodebuild: Option<&str>,
    udids: &[String],
) -> Vec<Value> {
    let devices = if udids.is_empty() {
        Vec::new()
    } else {
        devicectl_devices(runner).await
    };
    let sdk = match xcodebuild {
        Some(x) if udids.iter().any(|u| os_version_of(&devices, u).is_some()) => {
            ios_sdk_version(runner, x).await
        }
        _ => None,
    };
    udids
        .iter()
        .map(|u| {
            let os = os_version_of(&devices, u);
            let ok = os
                .zip(sdk.as_deref())
                .and_then(|(os, sdk)| supports(sdk, os));
            serde_json::json!({"os_version": os, "xcode_supported": ok})
        })
        .collect()
}

/// `xcode_too_old` naming both versions.
pub fn xcode_too_old(xcode: &str, sdk: &str, device_os: &str, udid: &str) -> ToolError {
    let want = major(device_os).map_or_else(|| device_os.to_string(), |m| m.to_string());
    ToolError::transport(
        code::XCODE_TOO_OLD,
        format!(
            "device {udid} runs iOS {device_os}, but {xcode} only has the iOS {sdk} SDK, which cannot run \
             XCTest (WebDriverAgent) on iOS {want}"
        ),
    )
    .with_hint(format!(
        "Install an Xcode that supports iOS {want} (its iOS SDK must be {want}.x or newer; a beta if no release \
         has it yet) and select it with `sudo xcode-select -s /Applications/<Xcode>.app` or DEVELOPER_DIR, or set \
         ios.wda.xcodebuild to its xcodebuild. Then call start_session again. This is not a device setting: \
         \"Enable UI Automation\" does not help."
    ))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::runner::Output;
    use crate::runner::fake::FakeRunner;

    /// `xcodebuild -showsdks -json` from Xcode 26.3 (17C529), trimmed.
    pub const SHOWSDKS: &str = include_str!("fixtures/xcodebuild_showsdks_26_3.json");
    /// `devicectl list devices --json-output` with an iOS 27.2.1 iPhone and
    /// an iOS 18.7 iPad (identifiers anonymised).
    pub const DEVICES: &str = include_str!("fixtures/devicectl_list_devices.json");

    #[test]
    fn parses_the_ios_sdk_and_device_versions() {
        assert_eq!(parse_ios_sdk(SHOWSDKS).as_deref(), Some("26.2"));
        assert_eq!(parse_ios_sdk("[]"), None);
        assert_eq!(parse_ios_sdk("not json"), None);
        let d = parse_devicectl_devices(DEVICES);
        assert_eq!(d.len(), 2);
        assert_eq!(
            os_version_of(&d, "00008030-0000AAAABBBBCCCC"),
            Some("27.2.1")
        );
        assert_eq!(
            os_version_of(&d, "11111111-2222-3333-4444-555555555555"),
            Some("27.2.1")
        );
        assert_eq!(
            os_version_of(&d, "0000aaaa1111bbbb2222cccc3333dddd4444eeee"),
            Some("18.7.10")
        );
        assert_eq!(os_version_of(&d, "nope"), None);
        assert!(parse_devicectl_devices("{}").is_empty());
    }

    #[test]
    fn only_a_newer_major_ios_is_unsupported() {
        assert_eq!(supports("26.2", "27.2.1"), Some(false));
        assert_eq!(supports("26.2", "26.5.2"), Some(true));
        assert_eq!(supports("26.2", "18.7.10"), Some(true));
        assert_eq!(supports("26.2", "26"), Some(true));
        assert_eq!(supports("", "27.0"), None);
        assert!(version_key("26.10") > version_key("26.9"));
    }

    /// Beta-style suffixes, whitespace and garbage: a leading number is
    /// enough, anything else is unknown (never a false `false`).
    #[test]
    fn version_strings_are_parsed_leniently() {
        assert_eq!(supports("27.0", "27.0 beta 2"), Some(true));
        assert_eq!(supports("26.2", "27 beta"), Some(false));
        assert_eq!(supports("27.0b1", " 27.1 "), Some(true));
        assert_eq!(supports("26.2", "beta"), None);
        assert_eq!(supports("26.2", ""), None);
        assert_eq!(supports("x", "27.0"), None);
        assert_eq!(version_key("26.4 beta"), [26, 4]);
        assert_eq!(version_key("26.x"), [26, 0]);
        // Several iphoneos entries (e.g. a beta SDK side by side): the
        // newest wins, numerically; platformVersion when sdkVersion is
        // missing; other platforms are ignored.
        let sdks = r#"[
            {"platform":"iphoneos","sdkVersion":"26.9"},
            {"platform":"iphoneos","platformVersion":"26.10"},
            {"platform":"iphonesimulator","sdkVersion":"27.0"},
            {"platform":"macosx","sdkVersion":"27.0"}
        ]"#;
        assert_eq!(parse_ios_sdk(sdks).as_deref(), Some("26.10"));
        assert_eq!(
            parse_ios_sdk(r#"[{"platform":"iphonesimulator","sdkVersion":"27.0"}]"#),
            None
        );
    }

    #[test]
    fn the_error_names_both_versions() {
        let e = xcode_too_old("Xcode 26.3 (17C529)", "26.2", "27.2.1", "U");
        assert_eq!((e.is_transport(), e.code), (true, code::XCODE_TOO_OLD));
        for want in ["iOS 27.2.1", "Xcode 26.3 (17C529)", "iOS 26.2 SDK"] {
            assert!(e.message.contains(want), "{want}: {}", e.message);
        }
        assert!(
            e.hint
                .unwrap()
                .contains("Install an Xcode that supports iOS 27")
        );
    }

    #[tokio::test]
    async fn commands_and_failures() {
        let runner = FakeRunner::new(|c| {
            if c.program == "xcrun" {
                std::fs::write(c.args.last().unwrap(), DEVICES).unwrap();
                return Ok(Output::ok(""));
            }
            Ok(Output::ok(SHOWSDKS))
        });
        assert_eq!(devicectl_devices(&runner).await.len(), 2);
        assert_eq!(
            ios_sdk_version(&runner, "/x/xcodebuild").await.as_deref(),
            Some("26.2")
        );
        let lines = runner.lines();
        assert!(lines[0].starts_with("xcrun devicectl list devices --quiet --json-output "));
        assert_eq!(lines[1], "/x/xcodebuild -showsdks -json");

        let failing = FakeRunner::new(|_| Ok(Output::fail(1, "no xcrun")));
        assert!(devicectl_devices(&failing).await.is_empty());
        assert_eq!(ios_sdk_version(&failing, "xcodebuild").await, None);
    }

    #[tokio::test]
    async fn list_fields_per_device() {
        let runner = FakeRunner::new(|c| {
            if c.program == "xcrun" {
                std::fs::write(c.args.last().unwrap(), DEVICES).unwrap();
                return Ok(Output::ok(""));
            }
            Ok(Output::ok(SHOWSDKS))
        });
        let udids = [
            "00008030-0000AAAABBBBCCCC".to_string(),
            "0000aaaa1111bbbb2222cccc3333dddd4444eeee".into(),
            "unknown".into(),
        ];
        let f = list_fields(&runner, Some("xcodebuild"), &udids).await;
        assert_eq!(
            f,
            [
                serde_json::json!({"os_version": "27.2.1", "xcode_supported": false}),
                serde_json::json!({"os_version": "18.7.10", "xcode_supported": true}),
                serde_json::json!({"os_version": null, "xcode_supported": null}),
            ]
        );
        // Xcode does not launch WDA (go-ios, none): versions only, and
        // xcodebuild never runs.
        let before = runner.lines().len();
        let f = list_fields(&runner, None, &udids).await;
        assert_eq!(f[0]["os_version"], "27.2.1");
        assert!(f.iter().all(|f| f["xcode_supported"].is_null()));
        assert!(
            runner.lines()[before..]
                .iter()
                .all(|l| !l.contains("-showsdks"))
        );
        // No devices: nothing runs.
        let quiet = FakeRunner::default();
        assert!(
            list_fields(&quiet, Some("xcodebuild"), &[])
                .await
                .is_empty()
        );
        assert!(quiet.lines().is_empty());
    }
}
