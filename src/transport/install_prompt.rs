//! Accepts the on-device confirmation dialog that some OEM ROMs show for every
//! `adb install` (MIUI/HyperOS "Install via USB", ColorOS, vivo, and the
//! generic package installer), but only for the UiA2 helper's own APKs.
//!
//! While our `adb install` of a hash-verified helper APK is running, the
//! screen is read with Android's built-in `uiautomator dump` (the UiA2 helper
//! is not installed at that point). A button is tapped only when all of these
//! hold:
//!
//! - a node of the dialog belongs to a known installer / security package,
//! - a node of that dialog names the helper package being installed (as a
//!   whole token: `io.appium.uiautomator2.server` does not match
//!   `io.appium.uiautomator2.server.test` or any other app),
//! - the button is in that dialog, its text is one of the configured positive
//!   texts (case-insensitive, a trailing countdown like `(5)` ignored), and
//!   it is `enabled` (MIUI may count down before enabling it).
//!
//! Polling stops as soon as the install command returns.

use std::future::Future;
use std::time::Duration;

use quick_xml::XmlVersion;
use quick_xml::events::Event;

use super::adb::Adb;

/// Packages that show install confirmation dialogs.
pub const PROMPT_PACKAGES: &[&str] = &[
    "com.miui.securitycenter",
    "com.android.packageinstaller",
    "com.google.android.packageinstaller",
    "com.coloros.safecenter",
    "com.oplus.safecenter",
    "com.coloros.securitypermission",
    "com.oppo.safe",
    "com.vivo.permissionmanager",
    "com.bbk.account",
    "com.iqoo.secure",
];

/// Default positive button texts (compared case-insensitively).
pub const DEFAULT_BUTTONS: &[&str] = &[
    "Install",
    "Continue installation",
    "Continue install",
    "Install anyway",
    "Continue",
    "Allow",
    "安装",
    "继续安装",
    "仍然安装",
    "允许",
];

/// Where `uiautomator dump` writes on the device (`/dev/tty` does not work
/// on MIUI: it prints nothing).
const DUMP_PATH: &str = "/data/local/tmp/aat-install-prompt.xml";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Node {
    package: String,
    text: String,
    desc: String,
    id: String,
    enabled: bool,
    bounds: Option<[i64; 4]>,
}

/// What to do about the current screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// No install dialog on screen.
    NoDialog,
    /// An install dialog that does not name our helper: never touched.
    NotOurs,
    /// Our dialog, but no enabled positive button (yet).
    Wait,
    /// Tap this button of our dialog.
    Tap { x: i64, y: i64, text: String },
}

fn parse_bounds(b: &str) -> Option<[i64; 4]> {
    let n: Vec<i64> = b
        .split(|c: char| !(c.is_ascii_digit() || c == '-'))
        .filter(|s| !s.is_empty())
        .map(|s| s.parse().ok())
        .collect::<Option<_>>()?;
    match n[..] {
        [x1, y1, x2, y2] if x2 > x1 && y2 > y1 => Some([x1, y1, x2, y2]),
        _ => None,
    }
}

fn parse(xml: &str) -> Vec<Node> {
    let mut r = quick_xml::Reader::from_str(xml);
    let mut out = Vec::new();
    loop {
        match r.read_event() {
            Ok(Event::Start(e) | Event::Empty(e)) if AsRef::<str>::as_ref(&e.name()) == "node" => {
                let mut n = Node::default();
                for a in e.attributes().with_checks(false).flatten() {
                    let Ok(v) = a.normalized_value(XmlVersion::Implicit1_0) else {
                        continue;
                    };
                    match AsRef::<str>::as_ref(&a.key) {
                        "package" => n.package = v.into_owned(),
                        "text" => n.text = v.into_owned(),
                        "content-desc" => n.desc = v.into_owned(),
                        "resource-id" => n.id = v.into_owned(),
                        "enabled" => n.enabled = v == "true",
                        "bounds" => n.bounds = parse_bounds(&v),
                        _ => {}
                    }
                }
                out.push(n);
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    out
}

/// `target` occurs in `text` as a whole token (not as part of a longer
/// package name or word).
fn names(text: &str, target: &str) -> bool {
    let ident = |c: char| c.is_alphanumeric() || matches!(c, '.' | '_');
    text.match_indices(target).any(|(i, _)| {
        let before = text[..i].chars().next_back();
        let after = text[i + target.len()..].chars().next();
        // A sentence-ending dot after the name is fine.
        let after_ok = match after {
            None => true,
            Some('.') => text[i + target.len() + 1..]
                .chars()
                .next()
                .is_none_or(|c| !ident(c)),
            Some(c) => !ident(c),
        };
        before.is_none_or(|c| !ident(c)) && after_ok
    })
}

/// Button text without a countdown suffix, lowercased: "Install (5)",
/// "Install 5s", "安装（3）" -> "install" / "安装".
fn button_label(text: &str) -> String {
    let digits = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit());
    let mut t = text.trim();
    if let Some(i) = t.rfind(['(', '（']) {
        let inner = t[i..]
            .trim_start_matches(['(', '（'])
            .trim_end_matches([')', '）'])
            .trim()
            .trim_end_matches(['s', 'S', '秒']);
        if digits(inner) {
            t = t[..i].trim_end();
        }
    } else {
        let s = t.trim_end_matches(['s', 'S', '秒']);
        let d = s.trim_end_matches(|c: char| c.is_ascii_digit());
        if d.len() < s.len() && d.ends_with(' ') {
            t = d.trim_end();
        }
    }
    t.to_lowercase()
}

/// Decides what to do about a `uiautomator dump` of the screen while
/// `target` (a helper package name) is being installed.
pub fn decide(xml: &str, target: &str, buttons: &[String]) -> Decision {
    let nodes = parse(xml);
    let dialog: Vec<&Node> = nodes
        .iter()
        .filter(|n| PROMPT_PACKAGES.contains(&n.package.as_str()))
        .collect();
    if dialog.is_empty() {
        return Decision::NoDialog;
    }
    if !dialog
        .iter()
        .any(|n| names(&n.text, target) || names(&n.desc, target))
    {
        return Decision::NotOurs;
    }
    let wanted: Vec<String> = buttons.iter().map(|b| b.trim().to_lowercase()).collect();
    for n in &dialog {
        let label = if n.text.trim().is_empty() {
            &n.desc
        } else {
            &n.text
        };
        if label.trim().is_empty() || !wanted.contains(&button_label(label)) {
            continue;
        }
        let Some([x1, y1, x2, y2]) = n.bounds else {
            continue;
        };
        if !n.enabled {
            continue;
        }
        return Decision::Tap {
            x: (x1 + x2) / 2,
            y: (y1 + y2) / 2,
            text: label.trim().to_string(),
        };
    }
    Decision::Wait
}

/// Reads the screen once (`None` if the dump failed).
async fn dump(adb: &Adb, serial: &str) -> Option<String> {
    let script = format!(
        "uiautomator dump {DUMP_PATH} >/dev/null 2>&1; cat {DUMP_PATH} 2>/dev/null; rm -f {DUMP_PATH}"
    );
    match adb.shell(serial, [script]).await {
        Ok(o) if o.stdout.contains("<hierarchy") => Some(o.stdout),
        Ok(_) => None,
        Err(e) => {
            tracing::debug!(serial, error = %e, "uiautomator dump failed");
            None
        }
    }
}

/// Watches the screen forever, tapping the positive button of install
/// dialogs that name `target`. Meant to be raced against the install.
async fn watch(adb: &Adb, serial: &str, target: &str, buttons: &[String], poll: Duration) {
    loop {
        if let Some(xml) = dump(adb, serial).await {
            match decide(&xml, target, buttons) {
                Decision::Tap { x, y, text } => {
                    tracing::info!(
                        serial,
                        package = target,
                        button = %text,
                        x,
                        y,
                        "accepting the install prompt for the UiA2 helper"
                    );
                    let (xs, ys) = (x.to_string(), y.to_string());
                    if let Err(e) = adb.shell(serial, ["input", "tap", &xs, &ys]).await {
                        tracing::warn!(serial, error = %e, "tapping the install prompt failed");
                    }
                }
                Decision::NotOurs => {
                    tracing::warn!(
                        serial,
                        package = target,
                        "an install dialog is showing that does not name the UiA2 helper; not touching it"
                    );
                }
                Decision::Wait => {
                    tracing::debug!(serial, "install prompt button not enabled yet")
                }
                Decision::NoDialog => {}
            }
        }
        tokio::time::sleep(poll).await;
    }
}

/// Runs `install` while accepting the helper's install prompts; polling stops
/// when `install` returns.
pub async fn while_installing<T>(
    install: impl Future<Output = T>,
    adb: &Adb,
    serial: &str,
    target: &str,
    buttons: &[String],
    poll: Duration,
) -> T {
    tokio::select! {
        biased;
        r = install => r,
        _ = watch(adb, serial, target, buttons, poll) => unreachable!("watch never returns"),
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;

    const SERVER: &str = "io.appium.uiautomator2.server";
    const TEST: &str = "io.appium.uiautomator2.server.test";

    fn buttons() -> Vec<String> {
        DEFAULT_BUTTONS.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn miui_dialog_naming_our_helper_is_tapped_at_the_button_center() {
        // Real dumps from a Xiaomi (MIUI 13, API 31); Install is
        // [99,2033][523,2171].
        let tap = Decision::Tap {
            x: 311,
            y: 2102,
            text: "Install".into(),
        };
        assert_eq!(decide(MIUI_SERVER, SERVER, &buttons()), tap);
        assert_eq!(decide(MIUI_TEST, TEST, &buttons()), tap);
    }

    #[test]
    fn dialogs_for_other_packages_are_left_alone() {
        // The test-package dialog does not name the server and vice versa.
        assert_eq!(decide(MIUI_TEST, SERVER, &buttons()), Decision::NotOurs);
        assert_eq!(decide(MIUI_SERVER, TEST, &buttons()), Decision::NotOurs);
        let other = MIUI_SERVER.replace(SERVER, "com.example.evil");
        assert_eq!(decide(&other, SERVER, &buttons()), Decision::NotOurs);
        let prefixed = MIUI_SERVER.replace(SERVER, "x.io.appium.uiautomator2.server");
        assert_eq!(decide(&prefixed, SERVER, &buttons()), Decision::NotOurs);
    }

    #[test]
    fn no_dialog_no_tap() {
        assert_eq!(decide(NO_DIALOG, SERVER, &buttons()), Decision::NoDialog);
        assert_eq!(decide("", SERVER, &buttons()), Decision::NoDialog);
        assert_eq!(decide("<not xml", SERVER, &buttons()), Decision::NoDialog);
    }

    #[test]
    fn disabled_countdown_button_waits() {
        let counting = disabled_install(MIUI_SERVER);
        assert_eq!(decide(&counting, SERVER, &buttons()), Decision::Wait);
    }

    #[test]
    fn button_texts_are_configurable_and_countdowns_ignored() {
        assert_eq!(
            decide(MIUI_SERVER, SERVER, &["Deny".to_string()]),
            Decision::Tap {
                x: 768,
                y: 2102,
                text: "Deny (10)".into()
            }
        );
        assert_eq!(
            decide(MIUI_SERVER, SERVER, &["OK".to_string()]),
            Decision::Wait
        );
        for (t, want) in [
            ("Install (5)", "install"),
            ("INSTALL", "install"),
            ("Install 5s", "install"),
            ("安装（3）", "安装"),
            ("Continue installation", "continue installation"),
            ("Remember my choice", "remember my choice"),
            ("Allow", "allow"),
        ] {
            assert_eq!(button_label(t), want, "{t}");
        }
    }

    #[test]
    fn multi_step_and_generic_installer() {
        // A warning screen of the generic installer naming the package in a
        // sentence, with "Continue installation".
        let xml = format!(
            r#"<?xml version='1.0' ?><hierarchy rotation="0">
            <node text="Unknown app" package="com.android.packageinstaller" enabled="true" bounds="[0,0][1080,300]" />
            <node text="Do you want to install {SERVER}?" package="com.android.packageinstaller" enabled="true" bounds="[0,300][1080,600]" />
            <node text="Cancel" package="com.android.packageinstaller" enabled="true" bounds="[0,1800][500,1900]" />
            <node text="Continue installation" package="com.android.packageinstaller" enabled="true" bounds="[600,1800][1000,1900]" />
            </hierarchy>"#
        );
        assert_eq!(
            decide(&xml, SERVER, &buttons()),
            Decision::Tap {
                x: 800,
                y: 1850,
                text: "Continue installation".into()
            }
        );
        // Our button text, but in another app's window: not part of the dialog.
        let xml = format!(
            r#"<hierarchy><node text="{SERVER}" package="com.example.app" enabled="true" bounds="[0,0][10,10]" />
            <node text="Install" package="com.example.app" enabled="true" bounds="[0,0][10,10]" /></hierarchy>"#
        );
        assert_eq!(decide(&xml, SERVER, &buttons()), Decision::NoDialog);
    }

    #[test]
    fn names_matches_whole_tokens() {
        assert!(names(SERVER, SERVER));
        assert!(names(&format!("Install {SERVER}?"), SERVER));
        assert!(names(&format!("Install {SERVER}."), SERVER));
        assert!(!names(TEST, SERVER));
        assert!(!names(&format!("{SERVER}2"), SERVER));
    }
}

/// Captured `uiautomator dump` screens (Xiaomi, MIUI 13, API 31).
#[cfg(test)]
pub(crate) mod fixtures {
    pub const MIUI_SERVER: &str = include_str!("fixtures/miui_install_server.xml");
    pub const MIUI_TEST: &str = include_str!("fixtures/miui_install_test.xml");
    pub const NO_DIALOG: &str = include_str!("fixtures/no_dialog.xml");

    /// The same dialog with Install still counting down (disabled).
    pub fn disabled_install(xml: &str) -> String {
        let enabled = r#"text="Install" resource-id="android:id/button2" class="android.widget.Button" package="com.miui.securitycenter" content-desc="" checkable="false" checked="false" clickable="true" enabled="true""#;
        assert!(xml.contains(enabled));
        xml.replace(
            enabled,
            r#"text="Install (3)" resource-id="android:id/button2" class="android.widget.Button" package="com.miui.securitycenter" content-desc="" checkable="false" checked="false" clickable="true" enabled="false""#,
        )
    }
}
