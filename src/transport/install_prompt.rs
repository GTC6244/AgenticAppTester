//! Accepts the on-device confirmation dialog that some OEM ROMs show for every
//! `adb install` (MIUI/HyperOS "Install via USB", ColorOS, vivo, and the
//! generic package installer), but only for the UiA2 helper's own APKs.
//!
//! While our `adb install` of a hash-verified helper APK is running, the
//! screen is read with Android's built-in `uiautomator dump` (the UiA2 helper
//! is not installed at that point). A button is tapped only when all of these
//! hold:
//!
//! - every node on screen belongs to one known installer / security package
//!   (no other app's window, such as an overlay, shares the screen),
//! - a node's whole text is the helper package being installed
//!   (`io.appium.uiautomator2.server` does not match
//!   `io.appium.uiautomator2.server.test`, nor a label that contains it),
//! - the button's text is one of the configured positive texts
//!   (case-insensitive, a trailing countdown like `(5)` ignored), it is
//!   `enabled` (MIUI may count down before enabling it), and its bounds lie
//!   inside the dialog window,
//! - two consecutive screen reads agree on it (fresh reads after each tap;
//!   at most a few taps per install).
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
    /// An installer window shares the screen with another app's window
    /// (overlay, split screen): never touched, it could cover the button.
    Foreign,
    /// Our dialog, but none of its buttons has a configured text. `seen`
    /// lists the texts of the dialog, for `android.install_prompt_buttons`.
    NoButton { seen: Vec<String> },
    /// Our dialog, but the positive button is disabled (countdown) or not
    /// fully inside the dialog window.
    Wait,
    /// Tap this button of our dialog.
    Tap { x: i64, y: i64, text: String },
}

impl Decision {
    /// Same kind of decision (for logging state changes once).
    fn kind(&self) -> u8 {
        match self {
            Decision::NoDialog => 0,
            Decision::NotOurs => 1,
            Decision::Foreign => 2,
            Decision::NoButton { .. } => 3,
            Decision::Wait => 4,
            Decision::Tap { .. } => 5,
        }
    }
}

fn parse_bounds(b: &str) -> Option<[i64; 4]> {
    // Exactly `[x1,y1][x2,y2]`.
    let inner = b.trim().strip_prefix('[')?.strip_suffix(']')?;
    let (p1, p2) = inner.split_once("][")?;
    let pair = |p: &str| -> Option<(i64, i64)> {
        let (a, b) = p.split_once(',')?;
        Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
    };
    let ((x1, y1), (x2, y2)) = (pair(p1)?, pair(p2)?);
    (x2 > x1 && y2 > y1).then_some([x1, y1, x2, y2])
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

/// The node's whole text (or content-desc) is exactly `target`. A sentence
/// or app label that merely contains the package name does not count.
fn names(n: &Node, target: &str) -> bool {
    n.text.trim() == target || n.desc.trim() == target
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

/// `inner` lies within `outer`, with non-negative coordinates.
fn inside(inner: [i64; 4], outer: [i64; 4]) -> bool {
    inner[0] >= 0
        && inner[1] >= 0
        && inner[0] >= outer[0]
        && inner[1] >= outer[1]
        && inner[2] <= outer[2]
        && inner[3] <= outer[3]
}

/// Decides what to do about a `uiautomator dump` of the screen while
/// `target` (a helper package name) is being installed.
pub fn decide(xml: &str, target: &str, buttons: &[String]) -> Decision {
    let nodes = parse(xml);
    if !nodes
        .iter()
        .any(|n| PROMPT_PACKAGES.contains(&n.package.as_str()))
    {
        return Decision::NoDialog;
    }
    // Every node must come from one allowlisted installer package: any
    // other window on screen could sit over the button or carry the name.
    let pkg = nodes[0].package.as_str();
    if !PROMPT_PACKAGES.contains(&pkg) || nodes.iter().any(|n| n.package != pkg) {
        return Decision::Foreign;
    }
    if !nodes.iter().any(|n| names(n, target)) {
        return Decision::NotOurs;
    }
    // The dialog window: the first (root) node's bounds.
    let Some(window) = nodes[0].bounds.filter(|w| w[0] >= 0 && w[1] >= 0) else {
        return Decision::Wait;
    };
    let wanted: Vec<String> = buttons.iter().map(|b| b.trim().to_lowercase()).collect();
    let mut matched = false;
    let mut seen = Vec::new();
    for n in &nodes {
        let label = if n.text.trim().is_empty() {
            &n.desc
        } else {
            &n.text
        };
        if label.trim().is_empty() {
            continue;
        }
        if !wanted.contains(&button_label(label)) {
            seen.push(label.trim().to_string());
            continue;
        }
        matched = true;
        let Some(b @ [x1, y1, x2, y2]) = n.bounds else {
            continue;
        };
        if !n.enabled || !inside(b, window) {
            continue;
        }
        return Decision::Tap {
            x: (x1 + x2) / 2,
            y: (y1 + y2) / 2,
            text: label.trim().to_string(),
        };
    }
    if matched {
        Decision::Wait
    } else {
        Decision::NoButton { seen }
    }
}

/// Taps at most this many buttons per install (multi-step dialogs need a
/// few; anything more means the screen is not what we expect).
const MAX_TAPS: usize = 4;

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

/// What the watcher saw while the install ran (for the failure hint).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Seen {
    /// Our dialog showed up, but no button had a configured text; the
    /// texts it had.
    pub unmatched_buttons: Option<Vec<String>>,
    /// Buttons tapped.
    pub taps: usize,
}

/// Watches the screen until dropped, tapping the positive button of install
/// dialogs that name `target`. A button is tapped only when two consecutive
/// reads agree on it (the screen did not change in between), and after a
/// tap two fresh reads are needed again, so a dialog that is going away is
/// not tapped twice. Meant to be raced against the install.
async fn watch(
    adb: &Adb,
    serial: &str,
    target: &str,
    buttons: &[String],
    poll: Duration,
    seen: &std::sync::Mutex<Seen>,
) {
    let mut last: Option<Decision> = None;
    loop {
        let d = match dump(adb, serial).await {
            Some(xml) => decide(&xml, target, buttons),
            None => Decision::NoDialog,
        };
        let changed = last.as_ref().is_none_or(|l| l.kind() != d.kind());
        match &d {
            Decision::Tap { x, y, text } if last.as_ref() == Some(&d) => {
                let taps = seen.lock().unwrap().taps;
                if taps >= MAX_TAPS {
                    if changed {
                        tracing::warn!(
                            serial,
                            "install prompt tapped {taps} times already; not tapping again"
                        );
                    }
                } else {
                    tracing::info!(
                        serial,
                        package = target,
                        button = %text,
                        x,
                        y,
                        "accepting the install prompt for the UiA2 helper"
                    );
                    seen.lock().unwrap().taps += 1;
                    let (xs, ys) = (x.to_string(), y.to_string());
                    if let Err(e) = adb.shell(serial, ["input", "tap", &xs, &ys]).await {
                        tracing::warn!(serial, error = %e, "tapping the install prompt failed");
                    }
                    // Two fresh reads before any further tap.
                    last = None;
                    tokio::time::sleep(poll).await;
                    continue;
                }
            }
            Decision::Tap { .. } => {}
            Decision::NotOurs if changed => tracing::warn!(
                serial,
                package = target,
                "an install dialog is showing that does not name the UiA2 helper; not touching it"
            ),
            Decision::Foreign if changed => tracing::warn!(
                serial,
                "an install dialog shares the screen with another app's window; not touching it"
            ),
            Decision::NoButton { seen: labels } => {
                if changed {
                    tracing::warn!(
                        serial,
                        package = target,
                        texts = ?labels,
                        "the UiA2 helper's install dialog has no button with a text from \
                         android.install_prompt_buttons; not tapping"
                    );
                }
                seen.lock().unwrap().unmatched_buttons = Some(labels.clone());
            }
            Decision::Wait if changed => {
                tracing::debug!(serial, "install prompt button not enabled yet")
            }
            _ => {}
        }
        last = Some(d);
        tokio::time::sleep(poll).await;
    }
}

/// Runs `install` while accepting the helper's install prompts; polling stops
/// when `install` returns. Also returns what the watcher saw.
pub async fn while_installing<T>(
    install: impl Future<Output = T>,
    adb: &Adb,
    serial: &str,
    target: &str,
    buttons: &[String],
    poll: Duration,
) -> (T, Seen) {
    let seen = std::sync::Mutex::new(Seen::default());
    let r = tokio::select! {
        biased;
        r = install => r,
        _ = watch(adb, serial, target, buttons, poll, &seen) => unreachable!("watch never returns"),
    };
    (r, seen.into_inner().unwrap())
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
        assert!(matches!(
            decide(MIUI_SERVER, SERVER, &["OK".to_string()]),
            Decision::NoButton { .. }
        ));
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

    /// Runs a held "install" against a screen that always shows our dialog
    /// (it never goes away when tapped) until `reads` screen reads happened.
    async fn sticky(reads: usize) -> Vec<usize> {
        use crate::runner::Output;
        use crate::runner::fake::FakeRunner;
        use std::sync::{Arc, Mutex};
        // Read count at each tap.
        let st = Arc::new(Mutex::new((0usize, Vec::new())));
        let (s1, s2) = (st.clone(), st.clone());
        let r = FakeRunner::new(move |c| {
            let a = c.args.join(" ");
            let mut s = s1.lock().unwrap();
            if a.contains("uiautomator dump") {
                s.0 += 1;
                return Ok(Output::ok(MIUI_SERVER));
            }
            if a.contains("input tap") {
                let n = s.0;
                s.1.push(n);
            }
            Ok(Output::ok("Success"))
        })
        .hold_while(move |c| c.args.iter().any(|a| a == "install") && s2.lock().unwrap().0 < reads);
        let adb = Adb::new(Arc::new(r.clone()), "adb");
        let install = adb.run("emu-1", ["install", "x.apk"]);
        let (out, seen) = while_installing(
            install,
            &adb,
            "emu-1",
            SERVER,
            &buttons(),
            Duration::from_millis(1),
        )
        .await;
        assert!(out.is_ok());
        let taps = st.lock().unwrap().1.clone();
        assert_eq!(seen.taps, taps.len());
        taps
    }

    #[tokio::test]
    async fn taps_need_two_agreeing_fresh_reads_and_are_capped() {
        // Reads 1+2 agree -> tap; 3+4 after it -> tap; ... at most MAX_TAPS.
        assert_eq!(sticky(3).await, [2]);
        let taps = sticky(40).await;
        assert_eq!(taps, [2, 4, 6, 8]);
        assert_eq!(taps.len(), MAX_TAPS);
    }

    /// A generic installer screen; `extra` nodes are appended.
    fn generic(name_node: &str, button_bounds: &str, extra: &str) -> String {
        format!(
            r#"<?xml version='1.0' ?><hierarchy rotation="0">
            <node text="" package="com.android.packageinstaller" enabled="true" bounds="[0,0][1080,2000]">
            <node text="Unknown app" package="com.android.packageinstaller" enabled="true" bounds="[0,0][1080,300]" />
            <node text="{name_node}" package="com.android.packageinstaller" enabled="true" bounds="[0,300][1080,600]" />
            <node text="Cancel" package="com.android.packageinstaller" enabled="true" bounds="[0,1800][500,1900]" />
            <node text="Continue installation" package="com.android.packageinstaller" enabled="true" bounds="{button_bounds}" />
            </node>{extra}
            </hierarchy>"#
        )
    }

    #[test]
    fn multi_step_and_generic_installer() {
        assert_eq!(
            decide(
                &generic(SERVER, "[600,1800][1000,1900]", ""),
                SERVER,
                &buttons()
            ),
            Decision::Tap {
                x: 800,
                y: 1850,
                text: "Continue installation".into()
            }
        );
        // Our button text, but in another app's window: not a dialog.
        let xml = format!(
            r#"<hierarchy><node text="{SERVER}" package="com.example.app" enabled="true" bounds="[0,0][10,10]" />
            <node text="Install" package="com.example.app" enabled="true" bounds="[0,0][10,10]" /></hierarchy>"#
        );
        assert_eq!(decide(&xml, SERVER, &buttons()), Decision::NoDialog);
    }

    #[test]
    fn other_windows_on_screen_block_tapping() {
        // An overlay of another app in the same dump, even one that is not
        // over the button.
        let overlay = r#"<node text="" package="com.example.overlay" enabled="true" bounds="[0,1700][1080,2000]" />"#;
        let xml = generic(SERVER, "[600,1800][1000,1900]", overlay);
        assert_eq!(decide(&xml, SERVER, &buttons()), Decision::Foreign);
        // The other app's window first, the installer after it.
        let xml = MIUI_SERVER.replacen(
            "<hierarchy rotation=\"0\">",
            &format!("<hierarchy rotation=\"0\">{overlay}"),
            1,
        );
        assert_eq!(decide(&xml, SERVER, &buttons()), Decision::Foreign);
        // Two allowlisted installers at once are not one dialog either.
        let mixed = MIUI_SERVER.replacen(
            "package=\"com.miui.securitycenter\"",
            "package=\"com.android.packageinstaller\"",
            1,
        );
        assert_eq!(decide(&mixed, SERVER, &buttons()), Decision::Foreign);
    }

    #[test]
    fn a_label_that_merely_contains_the_name_is_not_ours() {
        for label in [
            format!("Get {SERVER}"),
            format!("Do you want to install {SERVER}?"),
            format!("{SERVER}2"),
            TEST.to_string(),
        ] {
            let xml = generic(&label, "[600,1800][1000,1900]", "");
            assert_eq!(
                decide(&xml, SERVER, &buttons()),
                Decision::NotOurs,
                "{label}"
            );
        }
        let padded = generic(&format!("  {SERVER} "), "[600,1800][1000,1900]", "");
        assert!(matches!(
            decide(&padded, SERVER, &buttons()),
            Decision::Tap { .. }
        ));
    }

    #[test]
    fn buttons_outside_the_dialog_window_are_not_tapped() {
        for b in [
            "[600,1900][1000,2100]", // runs past the window
            "[-400,1800][100,1900]", // negative
            "[600,1800][1000,1800]", // empty
            "[600,1800,1000,1900]",  // malformed
            "[600,1800][1000,1900][1,1]",
            "",
        ] {
            let xml = generic(SERVER, b, "");
            assert_eq!(decide(&xml, SERVER, &buttons()), Decision::Wait, "{b}");
        }
        assert_eq!(parse_bounds("[1,2][3,4]"), Some([1, 2, 3, 4]));
        assert_eq!(parse_bounds("[1,2][3,4"), None);
        assert_eq!(parse_bounds("[3,2][1,4]"), None);
    }

    #[test]
    fn unknown_button_texts_are_reported() {
        let xml = MIUI_SERVER
            .replace("text=\"Install\"", "text=\"Installieren\"")
            .replace("text=\"Deny (10)\"", "text=\"Ablehnen\"");
        let Decision::NoButton { seen } = decide(&xml, SERVER, &buttons()) else {
            panic!("expected NoButton");
        };
        assert!(seen.contains(&"Installieren".to_string()), "{seen:?}");
        assert_eq!(
            decide(&xml, SERVER, &["installieren".to_string()]),
            Decision::Tap {
                x: 311,
                y: 2102,
                text: "Installieren".into()
            }
        );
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
