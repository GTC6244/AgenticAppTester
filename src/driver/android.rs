//! Android driver over the UiA2 helper (device port 6790).
//!
//! UiA2 cannot launch/stop apps itself, so app lifecycle goes through adb.

use async_trait::async_trait;
use serde_json::{Value, json};

use super::{
    DeviceDriver, Locator, MatchMode, Platform, Rect, Target, TextMatch, W3cSession, as_string,
    down, move_to, pause, touch_actions, up, xpath_literal,
};
use crate::error::{Result, ToolError, code};
use crate::helper::HelperClient;
use crate::transport::adb::Adb;
use crate::uitree;

pub struct AndroidUiA2Driver {
    s: W3cSession,
    adb: Adb,
    serial: String,
}

impl AndroidUiA2Driver {
    pub fn new(client: HelperClient, adb: Adb, serial: impl Into<String>) -> Self {
        Self {
            s: W3cSession::new(client),
            adb,
            serial: serial.into(),
        }
    }
}

/// XPath condition comparing `attr` (e.g. `@text`) with `value` under
/// `m.mode`, case-sensitively (`ignore_case` goes through
/// [`folded_selector`]). `value` is always an XPath string literal, so
/// quotes, backslashes and regex metacharacters are matched literally.
fn xpath_cond(attr: &str, value: &str, m: TextMatch) -> String {
    let (lhs, lit) = (attr, xpath_literal(value));
    match m.mode {
        MatchMode::Exact => format!("{lhs}={lit}"),
        MatchMode::Prefix => format!("starts-with({lhs}, {lit})"),
        MatchMode::Contains => format!("contains({lhs}, {lit})"),
    }
}

/// `ignore_case` for `text` / `accessibility_id` on Android. XPath 1.0 can
/// only fold case with `translate` tables (ASCII / Latin-1 in practice), so
/// the page source is matched here with full Unicode folding (as on iOS) and
/// the matching nodes are selected by their exact attribute values, each an
/// XPath literal. `None`: nothing matches.
pub fn folded_selector(
    xml: &str,
    by: Locator,
    value: &str,
    m: TextMatch,
) -> Result<Option<String>> {
    let mut conds = std::collections::BTreeSet::new();
    for n in uitree::parse_all(xml)? {
        if matches!(by, Locator::Text)
            && let Some(t) = &n.text
            && m.matches(t, value)
        {
            conds.insert(format!("@text={}", xpath_literal(t)));
        }
        if let Some(l) = &n.label
            && m.matches(l, value)
        {
            conds.insert(format!("@content-desc={}", xpath_literal(l)));
        }
    }
    Ok((!conds.is_empty()).then(|| {
        format!(
            "//*[{}]",
            conds.into_iter().collect::<Vec<_>>().join(" or ")
        )
    }))
}

/// Maps a locator to UiA2's `(strategy, selector)`.
///
/// `text` matches `@text` or `@content-desc`: Flutter puts visible labels in
/// content-desc of generic `android.view.View` semantics nodes. `m` (match
/// mode, case) applies to `text` and `accessibility_id`.
pub fn uia2_locator(by: Locator, value: &str, m: TextMatch) -> Result<(&'static str, String)> {
    if m.ignore_case && matches!(by, Locator::Text | Locator::AccessibilityId) {
        return Err(ToolError::invalid(
            "ignore_case is matched on the page source (folded_selector), not in a selector",
        ));
    }
    Ok(match by {
        Locator::AccessibilityId if !m.is_exact() => (
            "xpath",
            format!("//*[{}]", xpath_cond("@content-desc", value, m)),
        ),
        Locator::Text if !m.is_exact() => (
            "xpath",
            format!(
                "//*[{} or {}]",
                xpath_cond("@text", value, m),
                xpath_cond("@content-desc", value, m)
            ),
        ),
        Locator::Id if value.contains(":id/") => ("id", value.to_string()),
        // Bare ids: Flutter `Semantics(identifier:)` appears as a bare
        // resource-id; native apps use `<pkg>:id/<name>`. Match either.
        Locator::Id => {
            let lit = xpath_literal(value);
            let suffix = xpath_literal(&format!(":id/{value}"));
            (
                "xpath",
                format!(
                    "//*[@resource-id={lit} or substring(@resource-id, string-length(@resource-id) - {} + 1)={suffix}]",
                    value.chars().count() + 4
                ),
            )
        }
        Locator::AccessibilityId => ("accessibility id", value.to_string()),
        Locator::Text => {
            let lit = xpath_literal(value);
            ("xpath", format!("//*[@text={lit} or @content-desc={lit}]"))
        }
        Locator::Class => ("class name", value.to_string()),
        Locator::Xpath => ("xpath", value.to_string()),
        Locator::Uiselector => ("-android uiautomator", value.to_string()),
        Locator::Predicate | Locator::ClassChain => {
            return Err(ToolError::invalid(format!(
                "locator {by:?} is iOS-only; use id, accessibility_id, text, class, xpath or uiselector"
            )));
        }
        Locator::FlutterKey | Locator::FlutterType | Locator::FlutterText => {
            return Err(super::flutter_only(by));
        }
    })
}

/// Validates an Android `package` or `package/activity` before it goes into an
/// `adb shell` command line. `adb shell` hands the joined arguments to the
/// device's `sh`, so anything beyond package-name characters (`;`, `$`, spaces,
/// quotes, ...) would be interpreted by the shell.
pub fn validate_app_id(app_id: &str) -> Result<()> {
    let (pkg, activity) = match app_id.split_once('/') {
        Some((p, a)) => (p, Some(a)),
        None => (app_id, None),
    };
    let pkg_ok = !pkg.is_empty()
        && !pkg.starts_with('.')
        && pkg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.');
    let act_ok = activity.is_none_or(|a| {
        !a.is_empty()
            && a.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
    });
    if pkg_ok && act_ok {
        Ok(())
    } else {
        Err(ToolError::invalid(format!(
            "invalid Android app id {app_id:?}: expected <package> or <package>/<activity> \
             (letters, digits, '_' and '.')"
        )))
    }
}

/// Android keycode for a key name, or a raw number / `keycode:<n>`.
pub fn android_keycode(key: &str) -> Option<i64> {
    let k = key.trim().to_ascii_lowercase();
    if let Some(n) = k
        .strip_prefix("keycode:")
        .or(Some(k.as_str()))
        .and_then(|s| s.parse().ok())
    {
        return Some(n);
    }
    Some(match k.as_str() {
        "home" => 3,
        "back" => 4,
        "call" => 5,
        "dpad_up" | "up" => 19,
        "dpad_down" | "down" => 20,
        "dpad_left" | "left" => 21,
        "dpad_right" | "right" => 22,
        "dpad_center" => 23,
        "volume_up" => 24,
        "volume_down" => 25,
        "power" => 26,
        "camera" => 27,
        "tab" => 61,
        "space" => 62,
        "enter" | "return" => 66,
        "delete" | "backspace" | "del" => 67,
        "menu" => 82,
        "search" => 84,
        "escape" | "esc" => 111,
        "forward_del" => 112,
        "app_switch" | "recents" => 187,
        "wakeup" => 224,
        "sleep" => 223,
        _ => return None,
    })
}

/// Parses the focused app from `dumpsys window` output.
pub fn parse_focus(dumpsys: &str) -> Option<(String, String)> {
    dumpsys
        .lines()
        .filter(|l| l.contains("mCurrentFocus=") || l.contains("mFocusedApp="))
        .find_map(|l| {
            l.split_whitespace().find_map(|tok| {
                let tok = tok.trim_end_matches('}');
                let (pkg, act) = tok.split_once('/')?;
                if pkg.contains('.') && !pkg.contains('=') {
                    Some((pkg.to_string(), act.to_string()))
                } else {
                    None
                }
            })
        })
}

#[async_trait]
impl DeviceDriver for AndroidUiA2Driver {
    fn platform(&self) -> Platform {
        Platform::Android
    }

    fn session_id(&self) -> Option<String> {
        self.s.get_id()
    }

    async fn start_session(&self, app_id: Option<&str>) -> Result<String> {
        let caps = json!({
            "alwaysMatch": {"platformName": "Android", "automationName": "UiAutomator2"},
            "firstMatch": [{}],
        });
        let (id, _) = self.s.client.create_session(caps).await?;
        self.s.set_id(Some(id.clone()));
        if let Some(app) = app_id {
            self.launch_app(app).await?;
        }
        Ok(id)
    }

    async fn end_session(&self) -> Result<()> {
        self.s.end().await
    }

    async fn source(&self) -> Result<String> {
        as_string(self.s.get("/source").await?)
    }

    async fn find_elements(&self, by: Locator, value: &str, m: TextMatch) -> Result<Vec<String>> {
        if m.ignore_case && matches!(by, Locator::Text | Locator::AccessibilityId) {
            let xml = self.source().await?;
            let Some(selector) = folded_selector(&xml, by, value, m)? else {
                return Ok(Vec::new());
            };
            return self
                .s
                .find(json!({"strategy": "xpath", "selector": selector, "context": ""}))
                .await;
        }
        let (strategy, selector) = uia2_locator(by, value, m)?;
        self.s
            .find(json!({"strategy": strategy, "selector": selector, "context": ""}))
            .await
    }

    async fn element_text(&self, id: &str) -> Result<String> {
        self.s.text(id).await
    }

    async fn element_rect(&self, id: &str) -> Result<Rect> {
        self.s.rect(id).await
    }

    async fn element_attribute(&self, id: &str, name: &str) -> Result<Value> {
        self.s.get(&format!("/element/{id}/attribute/{name}")).await
    }

    async fn click(&self, id: &str) -> Result<()> {
        self.s
            .post(&format!("/element/{id}/click"), json!({}))
            .await
            .map(drop)
    }

    async fn tap(&self, x: f64, y: f64) -> Result<()> {
        let body = touch_actions(vec![move_to(x, y, 0), down(), pause(50), up()]);
        self.s.post("/actions", body).await.map(drop)
    }

    async fn type_text(&self, id: Option<&str>, text: &str) -> Result<()> {
        match id {
            Some(id) => self
                .s
                .post(
                    &format!("/element/{id}/value"),
                    json!({"text": text, "replace": false, "value": [text]}),
                )
                .await
                .map(drop),
            None => self
                .s
                .post("/keys", json!({"text": text, "value": [text]}))
                .await
                .map(drop),
        }
    }

    async fn clear(&self, id: &str) -> Result<()> {
        self.s
            .post(&format!("/element/{id}/clear"), json!({}))
            .await
            .map(drop)
    }

    async fn swipe(&self, from: (f64, f64), to: (f64, f64), duration_ms: u64) -> Result<()> {
        let body = touch_actions(vec![
            move_to(from.0, from.1, 0),
            down(),
            move_to(to.0, to.1, duration_ms),
            up(),
        ]);
        self.s.post("/actions", body).await.map(drop)
    }

    async fn long_press(&self, target: Target, duration_ms: u64) -> Result<()> {
        let (x, y) = match target {
            Target::Point(x, y) => (x, y),
            Target::Element(id) => self.s.rect(&id).await?.center(),
        };
        let body = touch_actions(vec![move_to(x, y, 0), down(), pause(duration_ms), up()]);
        self.s.post("/actions", body).await.map(drop)
    }

    async fn press_key(&self, key: &str) -> Result<()> {
        let keycode = android_keycode(key)
            .ok_or_else(|| ToolError::invalid(format!("unknown Android key {key:?}")))?;
        self.s
            .post("/appium/device/press_keycode", json!({"keycode": keycode}))
            .await
            .map(drop)
    }

    async fn launch_app(&self, app_id: &str) -> Result<()> {
        validate_app_id(app_id)?;
        let out = if app_id.contains('/') {
            self.adb
                .shell(&self.serial, ["am", "start", "-W", "-n", app_id])
                .await?
        } else {
            self.adb
                .shell(
                    &self.serial,
                    [
                        "monkey",
                        "-p",
                        app_id,
                        "-c",
                        "android.intent.category.LAUNCHER",
                        "1",
                    ],
                )
                .await?
        };
        let all = format!("{}{}", out.stdout, out.stderr);
        if all.contains("No activities found")
            || all.contains("Error:")
            || all.contains("monkey aborted")
        {
            return Err(ToolError::app(
                code::APP_ERROR,
                format!("could not launch {app_id}: {}", all.trim()),
            )
            .with_hint("Check the package name is installed (adb shell pm list packages)."));
        }
        Ok(())
    }

    async fn terminate_app(&self, app_id: &str) -> Result<()> {
        validate_app_id(app_id)?;
        let pkg = app_id.split('/').next().unwrap_or(app_id);
        self.adb
            .shell(&self.serial, ["am", "force-stop", pkg])
            .await
            .map(drop)
    }

    async fn active_app(&self) -> Result<Value> {
        let out = self.adb.shell(&self.serial, ["dumpsys", "window"]).await?;
        Ok(match parse_focus(&out.stdout) {
            Some((pkg, act)) => json!({"package": pkg, "activity": act}),
            None => json!({"package": null, "activity": null}),
        })
    }

    async fn screenshot(&self) -> Result<String> {
        as_string(self.s.get("/screenshot").await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::test_support::expect;
    use crate::runner::Output;
    use crate::runner::fake::FakeRunner;
    use std::sync::Arc;
    use wiremock::MockServer;

    async fn driver(runner: FakeRunner) -> (AndroidUiA2Driver, MockServer) {
        let server = MockServer::start().await;
        expect(
            &server,
            "POST",
            "/session",
            None,
            json!({"sessionId": "S", "capabilities": {}}),
        )
        .await;
        let d = AndroidUiA2Driver::new(
            HelperClient::new(server.uri()),
            Adb::new(Arc::new(runner), "adb"),
            "emu-1",
        );
        d.start_session(None).await.unwrap();
        (d, server)
    }

    #[tokio::test]
    async fn routes_map_to_uia2_endpoints() {
        let (d, server) = driver(FakeRunner::default()).await;
        expect(
            &server,
            "GET",
            "/session/S/source",
            None,
            json!("<hierarchy/>"),
        )
        .await;
        expect(
            &server,
            "POST",
            "/session/S/elements",
            Some(json!({"strategy": "id", "selector": "com.app:id/login", "context": ""})),
            json!([{"ELEMENT": "e1", "element-6066-11e4-a52e-4f735466cecf": "e1"}]),
        )
        .await;
        expect(
            &server,
            "GET",
            "/session/S/element/e1/text",
            None,
            json!("Log in"),
        )
        .await;
        expect(
            &server,
            "GET",
            "/session/S/element/e1/rect",
            None,
            json!({"x": 0, "y": 10, "width": 100, "height": 40}),
        )
        .await;
        expect(
            &server,
            "GET",
            "/session/S/element/e1/attribute/content-desc",
            None,
            json!("login"),
        )
        .await;
        expect(
            &server,
            "POST",
            "/session/S/element/e1/click",
            None,
            json!(null),
        )
        .await;
        expect(
            &server,
            "POST",
            "/session/S/element/e1/value",
            Some(json!({"text": "hi", "replace": false, "value": ["hi"]})),
            json!(null),
        )
        .await;
        expect(
            &server,
            "POST",
            "/session/S/keys",
            Some(json!({"text": "yo", "value": ["yo"]})),
            json!(null),
        )
        .await;
        expect(
            &server,
            "POST",
            "/session/S/element/e1/clear",
            None,
            json!(null),
        )
        .await;
        expect(
            &server,
            "POST",
            "/session/S/appium/device/press_keycode",
            Some(json!({"keycode": 4})),
            json!(null),
        )
        .await;
        expect(
            &server,
            "GET",
            "/session/S/screenshot",
            None,
            json!("iVBOR"),
        )
        .await;
        expect(&server, "DELETE", "/session/S", None, json!(null)).await;

        assert_eq!(d.source().await.unwrap(), "<hierarchy/>");
        assert_eq!(
            d.find_elements(Locator::Id, "com.app:id/login", TextMatch::EXACT)
                .await
                .unwrap(),
            ["e1"]
        );
        assert_eq!(d.element_text("e1").await.unwrap(), "Log in");
        assert_eq!(d.element_rect("e1").await.unwrap().center(), (50.0, 30.0));
        assert_eq!(
            d.element_attribute("e1", "content-desc").await.unwrap(),
            "login"
        );
        d.click("e1").await.unwrap();
        d.type_text(Some("e1"), "hi").await.unwrap();
        d.type_text(None, "yo").await.unwrap();
        d.clear("e1").await.unwrap();
        d.press_key("back").await.unwrap();
        assert_eq!(d.screenshot().await.unwrap(), "iVBOR");
        d.end_session().await.unwrap();
        assert!(d.session_id().is_none());
    }

    #[tokio::test]
    async fn gestures_use_w3c_actions() {
        let (d, server) = driver(FakeRunner::default()).await;
        let tap = touch_actions(vec![move_to(5.0, 6.0, 0), down(), pause(50), up()]);
        let swipe = touch_actions(vec![
            move_to(1.0, 2.0, 0),
            down(),
            move_to(3.0, 4.0, 300),
            up(),
        ]);
        let hold = touch_actions(vec![move_to(5.0, 6.0, 0), down(), pause(1000), up()]);
        expect(
            &server,
            "POST",
            "/session/S/actions",
            Some(tap),
            json!(null),
        )
        .await;
        expect(
            &server,
            "POST",
            "/session/S/actions",
            Some(swipe),
            json!(null),
        )
        .await;
        expect(
            &server,
            "POST",
            "/session/S/actions",
            Some(hold),
            json!(null),
        )
        .await;
        d.tap(5.0, 6.0).await.unwrap();
        d.swipe((1.0, 2.0), (3.0, 4.0), 300).await.unwrap();
        d.long_press(Target::Point(5.0, 6.0), 1000).await.unwrap();
    }

    #[tokio::test]
    async fn app_lifecycle_goes_through_adb() {
        let runner = FakeRunner::new(|c| {
            Ok(if c.args.iter().any(|a| a == "dumpsys") {
                Output::ok(
                    "  mCurrentFocus=Window{1a2b u0 com.example.app/com.example.app.MainActivity}\n",
                )
            } else {
                Output::ok("Events injected: 1")
            })
        });
        let (d, _server) = driver(runner.clone()).await;
        d.launch_app("com.example.app").await.unwrap();
        d.launch_app("com.example.app/.Main").await.unwrap();
        d.terminate_app("com.example.app").await.unwrap();
        let active = d.active_app().await.unwrap();
        assert_eq!(active["package"], "com.example.app");
        assert_eq!(
            runner.lines(),
            [
                "adb -s emu-1 shell monkey -p com.example.app -c android.intent.category.LAUNCHER 1",
                "adb -s emu-1 shell am start -W -n com.example.app/.Main",
                "adb -s emu-1 shell am force-stop com.example.app",
                "adb -s emu-1 shell dumpsys window",
            ]
        );
    }

    #[tokio::test]
    async fn stale_element_is_app_error_with_hint() {
        let (d, server) = driver(FakeRunner::default()).await;
        wiremock::Mock::given(wiremock::matchers::path("/session/S/element/old/click"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_json(json!({
                "value": {"error": "stale element reference", "message": "gone"}
            })))
            .mount(&server)
            .await;
        let e = d.click("old").await.unwrap_err();
        assert_eq!(e.code, code::STALE_ELEMENT);
        assert!(!e.is_transport());
        assert!(e.hint.is_some());
    }

    #[test]
    fn flutter_friendly_locators() {
        // Semantics(identifier:) -> resource-id
        let (s, sel) = uia2_locator(Locator::Id, "login_button", TextMatch::EXACT).unwrap();
        assert_eq!(s, "xpath");
        assert!(
            sel.starts_with("//*[@resource-id='login_button' or substring("),
            "{sel}"
        );
        assert!(sel.contains("- 16 + 1)=':id/login_button'"), "{sel}");
        assert_eq!(
            uia2_locator(Locator::Id, "com.app:id/login", TextMatch::EXACT).unwrap(),
            ("id", "com.app:id/login".into())
        );
        // Semantics label -> content-desc
        assert_eq!(
            uia2_locator(Locator::AccessibilityId, "Log in", TextMatch::EXACT)
                .unwrap()
                .0,
            "accessibility id"
        );
        assert_eq!(
            uia2_locator(Locator::Text, "Log in", TextMatch::EXACT).unwrap(),
            (
                "xpath",
                "//*[@text='Log in' or @content-desc='Log in']".into()
            )
        );
        assert!(uia2_locator(Locator::Predicate, "x", TextMatch::EXACT).is_err());
    }

    #[test]
    fn ignore_case_folds_all_of_unicode_on_the_page_source() {
        let xml = r#"<hierarchy>
  <android.widget.TextView text="ΑΘΗΝΑ" content-desc="" bounds="[0,0][10,10]" />
  <android.view.View text="" content-desc="ПРИВЕТ&#10;Tab 1 of 2" bounds="[0,10][10,20]" />
  <android.view.View text="" content-desc="it's &quot;Q&quot;" bounds="[0,20][10,30]" />
  <android.view.View text="Other" content-desc="" resource-id="αθηνα" bounds="[0,30][10,40]" />
</hierarchy>"#;
        let exact_ci = TextMatch::new(MatchMode::Exact, true);
        assert_eq!(
            folded_selector(xml, Locator::Text, "αθηνα", exact_ci).unwrap(),
            Some("//*[@text='ΑΘΗΝΑ']".into())
        );
        // accessibility_id: content-desc only (not text, not resource-id).
        assert_eq!(
            folded_selector(xml, Locator::AccessibilityId, "αθηνα", exact_ci).unwrap(),
            None
        );
        assert_eq!(
            folded_selector(
                xml,
                Locator::AccessibilityId,
                "привет",
                TextMatch::new(MatchMode::Prefix, true)
            )
            .unwrap(),
            Some("//*[@content-desc='ПРИВЕТ\nTab 1 of 2']".into())
        );
        // Quotes in the matched value are an XPath literal (concat).
        assert_eq!(
            folded_selector(
                xml,
                Locator::Text,
                "IT'S",
                TextMatch::new(MatchMode::Prefix, true)
            )
            .unwrap(),
            Some(r#"//*[@content-desc=concat('it', "'", 's "Q"')]"#.into())
        );
    }

    #[test]
    fn relaxed_text_matching_uses_xpath() {
        // Flutter joins multi-line labels into content-desc: "Messages\nTab 2 of 4".
        let prefix = TextMatch::new(MatchMode::Prefix, false);
        assert_eq!(
            uia2_locator(Locator::Text, "Messages", prefix).unwrap(),
            (
                "xpath",
                "//*[starts-with(@text, 'Messages') or starts-with(@content-desc, 'Messages')]"
                    .into()
            )
        );
        assert_eq!(
            uia2_locator(
                Locator::AccessibilityId,
                "Tab 2",
                TextMatch::new(MatchMode::Contains, false)
            )
            .unwrap(),
            ("xpath", "//*[contains(@content-desc, 'Tab 2')]".into())
        );
        // ignore_case never goes into a selector: it is matched on the source.
        assert!(
            uia2_locator(
                Locator::AccessibilityId,
                "MESSAGES",
                TextMatch::new(MatchMode::Exact, true),
            )
            .is_err()
        );
        // Quotes, backslashes and regex metacharacters stay literal.
        assert_eq!(
            uia2_locator(
                Locator::Text,
                r#"it's "a\b" .*[x]"#,
                TextMatch::new(MatchMode::Contains, false)
            )
            .unwrap()
            .1,
            r#"//*[contains(@text, concat('it', "'", 's "a\b" .*[x]')) or contains(@content-desc, concat('it', "'", 's "a\b" .*[x]'))]"#
        );
        // Exact, case-sensitive stays on the fast native strategy.
        assert_eq!(
            uia2_locator(Locator::AccessibilityId, "Log in", TextMatch::EXACT)
                .unwrap()
                .0,
            "accessibility id"
        );
    }

    #[test]
    fn app_ids_are_validated() {
        for ok in [
            "com.example.app",
            "com.example.app/.Main",
            "a_b.c/com.a.Main",
        ] {
            assert!(validate_app_id(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "com.x; rm -rf /sdcard",
            "com.x&&reboot",
            "com.x/$(id)",
            "com.x/",
            "/.Main",
            "-p",
            "com.x Main",
            "com.x/.Main'",
        ] {
            let e = validate_app_id(bad).unwrap_err();
            assert_eq!(e.code, code::INVALID_ARGUMENT, "{bad}");
        }
    }

    #[tokio::test]
    async fn injected_app_ids_never_reach_adb() {
        let runner = FakeRunner::default();
        let (d, _server) = driver(runner.clone()).await;
        assert!(d.launch_app("com.x; reboot").await.is_err());
        assert!(d.launch_app("com.x/.Main;reboot").await.is_err());
        assert!(d.terminate_app("com.x`reboot`").await.is_err());
        assert!(runner.lines().is_empty(), "{:?}", runner.lines());
    }

    #[test]
    fn keycodes() {
        assert_eq!(android_keycode("BACK"), Some(4));
        assert_eq!(android_keycode("enter"), Some(66));
        assert_eq!(android_keycode("keycode:82"), Some(82));
        assert_eq!(android_keycode("120"), Some(120));
        assert_eq!(android_keycode("nope"), None);
    }
}
