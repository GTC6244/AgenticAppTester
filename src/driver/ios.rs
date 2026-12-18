//! iOS driver over WebDriverAgent (device port 8100).

use async_trait::async_trait;
use serde_json::{Value, json};

use super::{
    DeviceDriver, Locator, MatchMode, Platform, Rect, Target, TextMatch, W3cSession, as_string,
};
use crate::error::{Result, ToolError, code};
use crate::helper::HelperClient;

pub struct IosWdaDriver {
    s: W3cSession,
}

impl IosWdaDriver {
    pub fn new(client: HelperClient) -> Self {
        Self {
            s: W3cSession::new(client),
        }
    }

    pub fn client(&self) -> &HelperClient {
        &self.s.client
    }
}

/// Quotes a string as an NSPredicate string literal.
pub fn predicate_literal(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Maps a locator to WDA's `(using, value)`.
///
/// WDA's `name` is the accessibility identifier when one is set (Flutter
/// `Semantics(identifier:)`), else the label. Flutter semantics nodes carry
/// their text in `label`, so `text` and `accessibility_id` match label/name.
/// `m` (match mode, case) applies to `text` and `accessibility_id`.
pub fn wda_locator(by: Locator, value: &str, m: TextMatch) -> Result<(&'static str, String)> {
    let lit = predicate_literal(value);
    let op = format!(
        "{}{}",
        match m.mode {
            MatchMode::Exact => "==",
            MatchMode::Prefix => "BEGINSWITH",
            MatchMode::Contains => "CONTAINS",
        },
        if m.ignore_case { "[c]" } else { "" }
    );
    Ok(match by {
        Locator::Id => ("accessibility id", value.to_string()),
        Locator::AccessibilityId => (
            "predicate string",
            format!("name {op} {lit} OR label {op} {lit}"),
        ),
        Locator::Text => (
            "predicate string",
            format!("label {op} {lit} OR value {op} {lit} OR name {op} {lit}"),
        ),
        Locator::Class => ("class name", value.to_string()),
        Locator::Xpath => ("xpath", value.to_string()),
        Locator::Predicate => ("predicate string", value.to_string()),
        Locator::ClassChain => ("class chain", value.to_string()),
        Locator::Uiselector => {
            return Err(ToolError::invalid(
                "uiselector is Android-only; use id, accessibility_id, text, class, xpath, predicate or class_chain",
            ));
        }
        Locator::FlutterKey | Locator::FlutterType | Locator::FlutterText => {
            return Err(super::flutter_only(by));
        }
    })
}

/// Text typed through `/wda/keys` for named keys.
fn ios_key_text(key: &str) -> Option<&'static str> {
    Some(match key {
        "enter" | "return" => "\n",
        "tab" => "\t",
        "space" => " ",
        "delete" | "backspace" => "\u{8}",
        _ => return None,
    })
}

fn secs(ms: u64) -> f64 {
    ms as f64 / 1000.0
}

#[async_trait]
impl DeviceDriver for IosWdaDriver {
    fn platform(&self) -> Platform {
        Platform::Ios
    }

    fn session_id(&self) -> Option<String> {
        self.s.get_id()
    }

    async fn start_session(&self, app_id: Option<&str>) -> Result<String> {
        let mut always = json!({"platformName": "iOS", "shouldWaitForQuiescence": false});
        if let Some(app) = app_id {
            always["bundleId"] = json!(app);
        }
        let (id, _) = self
            .s
            .client
            .create_session(json!({"alwaysMatch": always, "firstMatch": [{}]}))
            .await?;
        self.s.set_id(Some(id.clone()));
        Ok(id)
    }

    async fn end_session(&self) -> Result<()> {
        self.s.end().await
    }

    async fn source(&self) -> Result<String> {
        as_string(self.s.client.get("/source").await?)
    }

    async fn find_elements(&self, by: Locator, value: &str, m: TextMatch) -> Result<Vec<String>> {
        let (using, value) = wda_locator(by, value, m)?;
        self.s.find(json!({"using": using, "value": value})).await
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
        self.s
            .post("/wda/tap", json!({"x": x, "y": y}))
            .await
            .map(drop)
    }

    async fn type_text(&self, id: Option<&str>, text: &str) -> Result<()> {
        let body = json!({"value": [text]});
        match id {
            Some(id) => self
                .s
                .post(&format!("/element/{id}/value"), body)
                .await
                .map(drop),
            None => self.s.post("/wda/keys", body).await.map(drop),
        }
    }

    async fn clear(&self, id: &str) -> Result<()> {
        self.s
            .post(&format!("/element/{id}/clear"), json!({}))
            .await
            .map(drop)
    }

    async fn swipe(&self, from: (f64, f64), to: (f64, f64), duration_ms: u64) -> Result<()> {
        self.s
            .post(
                "/wda/dragfromtoforduration",
                json!({"fromX": from.0, "fromY": from.1, "toX": to.0, "toY": to.1, "duration": secs(duration_ms)}),
            )
            .await
            .map(drop)
    }

    async fn long_press(&self, target: Target, duration_ms: u64) -> Result<()> {
        let d = secs(duration_ms);
        match target {
            Target::Point(x, y) => self
                .s
                .post("/wda/touchAndHold", json!({"x": x, "y": y, "duration": d}))
                .await
                .map(drop),
            Target::Element(id) => self
                .s
                .post(
                    &format!("/wda/element/{id}/touchAndHold"),
                    json!({"duration": d}),
                )
                .await
                .map(drop),
        }
    }

    async fn press_key(&self, key: &str) -> Result<()> {
        let k = key.trim().to_ascii_lowercase();
        match k.as_str() {
            "home" => self.s.client.post("/wda/homescreen", json!({})).await.map(drop),
            "volume_up" | "volumeup" => self
                .s
                .post("/wda/pressButton", json!({"name": "volumeUp"}))
                .await
                .map(drop),
            "volume_down" | "volumedown" => self
                .s
                .post("/wda/pressButton", json!({"name": "volumeDown"}))
                .await
                .map(drop),
            "back" => Err(ToolError::app(code::UNSUPPORTED, "iOS has no back key")
                .with_hint("Tap the app's back button (find it in get_ui_tree) or swipe from the left edge.")),
            other => match ios_key_text(other) {
                Some(t) => self.s.post("/wda/keys", json!({"value": [t]})).await.map(drop),
                None => Err(ToolError::invalid(format!(
                    "unknown iOS key {key:?}; use home, volume_up, volume_down, enter, tab, space, delete"
                ))),
            },
        }
    }

    async fn launch_app(&self, app_id: &str) -> Result<()> {
        self.s
            .post("/wda/apps/launch", json!({"bundleId": app_id}))
            .await
            .map(drop)
    }

    async fn terminate_app(&self, app_id: &str) -> Result<()> {
        self.s
            .post("/wda/apps/terminate", json!({"bundleId": app_id}))
            .await
            .map(drop)
    }

    async fn active_app(&self) -> Result<Value> {
        self.s.client.get("/wda/activeAppInfo").await
    }

    async fn screenshot(&self) -> Result<String> {
        as_string(self.s.client.get("/screenshot").await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::test_support::expect;
    use wiremock::MockServer;

    async fn driver() -> (IosWdaDriver, MockServer) {
        let server = MockServer::start().await;
        expect(
            &server,
            "POST",
            "/session",
            None,
            json!({"sessionId": "W", "capabilities": {}}),
        )
        .await;
        let d = IosWdaDriver::new(HelperClient::new(server.uri()));
        assert_eq!(d.start_session(Some("com.example.app")).await.unwrap(), "W");
        (d, server)
    }

    #[tokio::test]
    async fn routes_map_to_wda_endpoints() {
        let (d, server) = driver().await;
        expect(
            &server,
            "GET",
            "/source",
            None,
            json!("<XCUIElementTypeApplication/>"),
        )
        .await;
        expect(
            &server,
            "POST",
            "/session/W/elements",
            Some(json!({"using": "accessibility id", "value": "login_button"})),
            json!([{"ELEMENT": "u1"}]),
        )
        .await;
        expect(
            &server,
            "POST",
            "/session/W/element/u1/click",
            None,
            json!(null),
        )
        .await;
        expect(
            &server,
            "POST",
            "/session/W/wda/tap",
            Some(json!({"x": 10.0, "y": 20.0})),
            json!(null),
        )
        .await;
        expect(
            &server,
            "POST",
            "/session/W/element/u1/value",
            Some(json!({"value": ["hi"]})),
            json!(null),
        )
        .await;
        expect(
            &server,
            "POST",
            "/session/W/wda/keys",
            Some(json!({"value": ["\n"]})),
            json!(null),
        )
        .await;
        expect(
            &server,
            "POST",
            "/session/W/wda/dragfromtoforduration",
            Some(json!({"fromX": 1.0, "fromY": 2.0, "toX": 3.0, "toY": 4.0, "duration": 0.5})),
            json!(null),
        )
        .await;
        expect(
            &server,
            "POST",
            "/session/W/wda/touchAndHold",
            Some(json!({"x": 5.0, "y": 6.0, "duration": 1.0})),
            json!(null),
        )
        .await;
        expect(
            &server,
            "POST",
            "/session/W/wda/element/u1/touchAndHold",
            Some(json!({"duration": 2.0})),
            json!(null),
        )
        .await;
        expect(&server, "POST", "/wda/homescreen", None, json!(null)).await;
        expect(
            &server,
            "POST",
            "/session/W/wda/pressButton",
            Some(json!({"name": "volumeUp"})),
            json!(null),
        )
        .await;
        expect(
            &server,
            "POST",
            "/session/W/wda/apps/launch",
            Some(json!({"bundleId": "com.example.app"})),
            json!(null),
        )
        .await;
        expect(
            &server,
            "POST",
            "/session/W/wda/apps/terminate",
            Some(json!({"bundleId": "com.example.app"})),
            json!(true),
        )
        .await;
        expect(
            &server,
            "GET",
            "/wda/activeAppInfo",
            None,
            json!({"bundleId": "com.example.app"}),
        )
        .await;
        expect(&server, "GET", "/screenshot", None, json!("iVBOR")).await;
        expect(&server, "DELETE", "/session/W", None, json!(null)).await;

        assert!(d.source().await.unwrap().starts_with("<XCUI"));
        assert_eq!(
            d.find_elements(Locator::Id, "login_button", TextMatch::EXACT)
                .await
                .unwrap(),
            ["u1"]
        );
        d.click("u1").await.unwrap();
        d.tap(10.0, 20.0).await.unwrap();
        d.type_text(Some("u1"), "hi").await.unwrap();
        d.press_key("enter").await.unwrap();
        d.swipe((1.0, 2.0), (3.0, 4.0), 500).await.unwrap();
        d.long_press(Target::Point(5.0, 6.0), 1000).await.unwrap();
        d.long_press(Target::Element("u1".into()), 2000)
            .await
            .unwrap();
        d.press_key("home").await.unwrap();
        d.press_key("volume_up").await.unwrap();
        d.launch_app("com.example.app").await.unwrap();
        d.terminate_app("com.example.app").await.unwrap();
        assert_eq!(d.active_app().await.unwrap()["bundleId"], "com.example.app");
        assert_eq!(d.screenshot().await.unwrap(), "iVBOR");
        d.end_session().await.unwrap();
    }

    #[tokio::test]
    async fn back_key_is_unsupported_app_error() {
        let (d, _s) = driver().await;
        let e = d.press_key("back").await.unwrap_err();
        assert_eq!(e.code, code::UNSUPPORTED);
        assert!(!e.is_transport());
    }

    #[test]
    fn flutter_friendly_locators() {
        assert_eq!(
            wda_locator(Locator::AccessibilityId, "Log in", TextMatch::EXACT).unwrap(),
            (
                "predicate string",
                r#"name == "Log in" OR label == "Log in""#.into()
            )
        );
        assert_eq!(
            wda_locator(Locator::Text, r#"say "hi""#, TextMatch::EXACT)
                .unwrap()
                .1,
            r#"label == "say \"hi\"" OR value == "say \"hi\"" OR name == "say \"hi\"""#
        );
        assert_eq!(
            wda_locator(
                Locator::ClassChain,
                "**/XCUIElementTypeButton",
                TextMatch::EXACT
            )
            .unwrap()
            .0,
            "class chain"
        );
        assert!(wda_locator(Locator::Uiselector, "x", TextMatch::EXACT).is_err());
    }

    #[test]
    fn relaxed_text_matching_uses_predicates() {
        assert_eq!(
            wda_locator(
                Locator::AccessibilityId,
                "Messages",
                TextMatch::new(MatchMode::Prefix, false)
            )
            .unwrap()
            .1,
            r#"name BEGINSWITH "Messages" OR label BEGINSWITH "Messages""#
        );
        assert_eq!(
            wda_locator(
                Locator::Text,
                "tab",
                TextMatch::new(MatchMode::Contains, true)
            )
            .unwrap()
            .1,
            r#"label CONTAINS[c] "tab" OR value CONTAINS[c] "tab" OR name CONTAINS[c] "tab""#
        );
        assert_eq!(
            wda_locator(Locator::Text, "ok", TextMatch::new(MatchMode::Exact, true))
                .unwrap()
                .1,
            r#"label ==[c] "ok" OR value ==[c] "ok" OR name ==[c] "ok""#
        );
    }
}
