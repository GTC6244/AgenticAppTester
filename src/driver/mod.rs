//! Platform-neutral driver interface over the on-device helper.

pub mod android;
pub mod ios;

use std::sync::Mutex;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::{Result, ToolError, code};
use crate::helper::{HelperClient, element_id};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Platform {
    Android,
    Ios,
}

/// Element locator strategies exposed to the agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Locator {
    /// Android resource-id (e.g. `com.app:id/login`); iOS accessibility identifier.
    Id,
    /// Android content-desc; iOS accessibility id / name.
    AccessibilityId,
    /// Exact visible text (Android `text`; iOS label, value or name).
    Text,
    /// Class name, e.g. `android.widget.Button` / `XCUIElementTypeButton`.
    Class,
    Xpath,
    /// iOS NSPredicate string (iOS only).
    Predicate,
    /// iOS class chain (iOS only).
    ClassChain,
    /// Android UiSelector, e.g. `new UiSelector().text("OK")` (Android only).
    Uiselector,
    /// Flutter widget key (`ValueKey('login')` → `login`). Needs the Flutter
    /// VM service (debug build); otherwise falls back to `id`.
    FlutterKey,
    /// Flutter widget runtime type, e.g. `ElevatedButton` (VM service only).
    FlutterType,
    /// Flutter rendered text (VM service; otherwise falls back to `text`).
    FlutterText,
}

impl Locator {
    /// The Flutter widget finder for `flutter_*` locators.
    pub fn flutter(self) -> Option<crate::flutter::tree::FlutterBy> {
        use crate::flutter::tree::FlutterBy;
        match self {
            Locator::FlutterKey => Some(FlutterBy::Key),
            Locator::FlutterType => Some(FlutterBy::Type),
            Locator::FlutterText => Some(FlutterBy::Text),
            _ => None,
        }
    }

    /// Native locator used when the Flutter VM service is unavailable.
    pub fn native_fallback(self) -> Option<Locator> {
        match self {
            Locator::FlutterKey => Some(Locator::Id),
            Locator::FlutterText => Some(Locator::Text),
            Locator::FlutterType => None,
            other => Some(other),
        }
    }
}

/// How `text` / `accessibility_id` values are compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MatchMode {
    /// The whole string (default).
    #[default]
    Exact,
    /// The string starts with the value, e.g. "Messages" matches the Flutter
    /// label "Messages\nTab 2 of 4".
    Prefix,
    /// The value appears anywhere in the string.
    Contains,
}

/// A match mode plus case sensitivity, for `text` / `accessibility_id`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TextMatch {
    pub mode: MatchMode,
    pub ignore_case: bool,
}

impl TextMatch {
    pub const EXACT: TextMatch = TextMatch {
        mode: MatchMode::Exact,
        ignore_case: false,
    };

    pub fn new(mode: MatchMode, ignore_case: bool) -> Self {
        Self { mode, ignore_case }
    }

    pub fn is_exact(&self) -> bool {
        *self == Self::EXACT
    }

    /// Whether `hay` matches `needle` under this mode (local matching).
    pub fn matches(&self, hay: &str, needle: &str) -> bool {
        let (h, n) = if self.ignore_case {
            (fold_case(hay), fold_case(needle))
        } else {
            (hay.to_string(), needle.to_string())
        };
        match self.mode {
            MatchMode::Exact => h == n,
            MatchMode::Prefix => h.starts_with(&n),
            MatchMode::Contains => h.contains(&n),
        }
    }

    /// Short human description, e.g. `starts with (ignoring case)`.
    pub fn describe(&self) -> String {
        let m = match self.mode {
            MatchMode::Exact => "equals",
            MatchMode::Prefix => "starts with",
            MatchMode::Contains => "contains",
        };
        if self.ignore_case {
            format!("{m} (ignoring case)")
        } else {
            m.to_string()
        }
    }

    /// The relaxations of `self`, from least to most relaxed (for hints).
    pub fn relaxations(&self) -> Vec<TextMatch> {
        let all = [
            TextMatch::new(MatchMode::Exact, false),
            TextMatch::new(MatchMode::Exact, true),
            TextMatch::new(MatchMode::Prefix, false),
            TextMatch::new(MatchMode::Prefix, true),
            TextMatch::new(MatchMode::Contains, false),
            TextMatch::new(MatchMode::Contains, true),
        ];
        let rank = |m: &TextMatch| all.iter().position(|a| a == m).unwrap_or(0);
        let me = rank(self);
        all.into_iter()
            .filter(|m| {
                rank(m) > me
                    && m.mode as u8 >= self.mode as u8
                    && (m.ignore_case || !self.ignore_case)
            })
            .collect()
    }
}

/// Upper-case letters folded by case-insensitive matching on Android (XPath
/// 1.0 `translate`): ASCII and Latin-1. iOS predicates fold all of Unicode.
fn fold_pairs() -> impl Iterator<Item = (char, char)> {
    ('A'..='Z')
        .chain('\u{C0}'..='\u{D6}')
        .chain('\u{D8}'..='\u{DE}')
        .map(|c| (c, char::from_u32(c as u32 + 32).unwrap_or(c)))
}

/// Lower-cases `s` the way [`xpath_fold`] does.
pub fn fold_case(s: &str) -> String {
    s.chars()
        .map(|c| fold_pairs().find(|(u, _)| *u == c).map_or(c, |(_, l)| l))
        .collect()
}

/// `translate(<expr>, 'ABC…', 'abc…')`: XPath 1.0 has no `lower-case`.
pub fn xpath_fold(expr: &str) -> String {
    let (upper, lower): (String, String) = fold_pairs().unzip();
    format!("translate({expr}, '{upper}', '{lower}')")
}

fn flutter_only(by: Locator) -> ToolError {
    ToolError::invalid(format!(
        "locator {by:?} is resolved against the Flutter widget tree, not the native driver"
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub fn center(&self) -> (f64, f64) {
        (self.x + self.width / 2.0, self.y + self.height / 2.0)
    }

    fn from_value(v: &Value) -> Result<Self> {
        serde_json::from_value(v.clone())
            .map_err(|e| ToolError::transport(code::HELPER_PROTOCOL, format!("bad rect {v}: {e}")))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    Element(String),
    Point(f64, f64),
}

#[async_trait]
pub trait DeviceDriver: Send + Sync {
    fn platform(&self) -> Platform;
    fn session_id(&self) -> Option<String>;
    /// Creates a helper session; optionally launches `app_id`.
    async fn start_session(&self, app_id: Option<&str>) -> Result<String>;
    async fn end_session(&self) -> Result<()>;
    /// Raw XML page source.
    async fn source(&self) -> Result<String>;
    /// `m` applies to `text` / `accessibility_id` (others are always exact).
    async fn find_elements(&self, by: Locator, value: &str, m: TextMatch) -> Result<Vec<String>>;
    async fn element_text(&self, id: &str) -> Result<String>;
    async fn element_rect(&self, id: &str) -> Result<Rect>;
    async fn element_attribute(&self, id: &str, name: &str) -> Result<Value>;
    async fn click(&self, id: &str) -> Result<()>;
    async fn tap(&self, x: f64, y: f64) -> Result<()>;
    /// Types into `id`, or into the focused element when `None`.
    async fn type_text(&self, id: Option<&str>, text: &str) -> Result<()>;
    async fn clear(&self, id: &str) -> Result<()>;
    async fn swipe(&self, from: (f64, f64), to: (f64, f64), duration_ms: u64) -> Result<()>;
    async fn long_press(&self, target: Target, duration_ms: u64) -> Result<()>;
    async fn press_key(&self, key: &str) -> Result<()>;
    async fn launch_app(&self, app_id: &str) -> Result<()>;
    async fn terminate_app(&self, app_id: &str) -> Result<()>;
    async fn active_app(&self) -> Result<Value>;
    /// Base64 PNG.
    async fn screenshot(&self) -> Result<String>;
}

/// Session bookkeeping shared by both drivers.
pub(crate) struct W3cSession {
    pub client: HelperClient,
    id: Mutex<Option<String>>,
}

impl W3cSession {
    pub fn new(client: HelperClient) -> Self {
        Self {
            client,
            id: Mutex::new(None),
        }
    }

    pub fn get_id(&self) -> Option<String> {
        self.id.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub fn set_id(&self, id: Option<String>) {
        *self.id.lock().unwrap_or_else(|p| p.into_inner()) = id;
    }

    /// `/session/<id><suffix>`, or a `no_session` error.
    pub fn path(&self, suffix: &str) -> Result<String> {
        let id = self.get_id().ok_or_else(|| {
            ToolError::app(code::NO_SESSION, "no helper session")
                .with_hint("Call start_session first.")
        })?;
        Ok(format!("/session/{id}{suffix}"))
    }

    pub async fn get(&self, suffix: &str) -> Result<Value> {
        self.client.get(&self.path(suffix)?).await
    }

    pub async fn post(&self, suffix: &str, body: Value) -> Result<Value> {
        self.client.post(&self.path(suffix)?, body).await
    }

    pub async fn end(&self) -> Result<()> {
        if let Some(id) = self.get_id() {
            self.set_id(None);
            self.client.delete(&format!("/session/{id}")).await?;
        }
        Ok(())
    }

    pub async fn find(&self, body: Value) -> Result<Vec<String>> {
        let v = self.post("/elements", body).await?;
        let arr = v.as_array().ok_or_else(|| {
            ToolError::transport(
                code::HELPER_PROTOCOL,
                format!("expected element array, got {v}"),
            )
        })?;
        Ok(arr.iter().filter_map(element_id).collect())
    }

    pub async fn rect(&self, id: &str) -> Result<Rect> {
        Rect::from_value(&self.get(&format!("/element/{id}/rect")).await?)
    }

    pub async fn text(&self, id: &str) -> Result<String> {
        let v = self.get(&format!("/element/{id}/text")).await?;
        Ok(v.as_str().unwrap_or_default().to_string())
    }
}

fn as_string(v: Value) -> Result<String> {
    match v {
        Value::String(s) => Ok(s),
        other => Err(ToolError::transport(
            code::HELPER_PROTOCOL,
            format!("expected string, got {other}"),
        )),
    }
}

/// W3C pointer action sequence for a single touch finger.
pub fn touch_actions(steps: Vec<Value>) -> Value {
    json!({
        "actions": [{
            "type": "pointer",
            "id": "finger1",
            "parameters": {"pointerType": "touch"},
            "actions": steps,
        }]
    })
}

pub fn move_to(x: f64, y: f64, duration_ms: u64) -> Value {
    json!({"type": "pointerMove", "duration": duration_ms, "x": x.round() as i64, "y": y.round() as i64})
}

pub fn down() -> Value {
    json!({"type": "pointerDown", "button": 0})
}

pub fn up() -> Value {
    json!({"type": "pointerUp", "button": 0})
}

pub fn pause(ms: u64) -> Value {
    json!({"type": "pause", "duration": ms})
}

/// Quotes a string as an XPath 1.0 literal.
pub fn xpath_literal(s: &str) -> String {
    if !s.contains('\'') {
        format!("'{s}'")
    } else if !s.contains('"') {
        format!("\"{s}\"")
    } else {
        let parts: Vec<String> = s.split('\'').map(|p| format!("'{p}'")).collect();
        format!("concat({})", parts.join(", \"'\", "))
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use serde_json::Value;
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// Expects exactly one `verb path` request (optionally with `body`) and
    /// replies `{"value": reply}`. Verified when the server drops.
    pub async fn expect(
        server: &MockServer,
        verb: &str,
        p: &str,
        body: Option<Value>,
        reply: Value,
    ) {
        let mut m = Mock::given(method(verb)).and(path(p.to_string()));
        if let Some(b) = body {
            m = m.and(body_json(b));
        }
        m.respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "value": reply })),
        )
        .expect(1)
        .named(format!("{verb} {p}"))
        .mount(server)
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xpath_literals() {
        assert_eq!(xpath_literal("OK"), "'OK'");
        assert_eq!(xpath_literal("it's"), "\"it's\"");
        assert_eq!(xpath_literal("a'b\"c"), "concat('a', \"'\", 'b\"c')");
    }

    #[test]
    fn text_match_modes() {
        let flutter = "Messages\nTab 2 of 4";
        assert!(!TextMatch::EXACT.matches(flutter, "Messages"));
        assert!(TextMatch::new(MatchMode::Prefix, false).matches(flutter, "Messages"));
        assert!(!TextMatch::new(MatchMode::Prefix, false).matches(flutter, "messages"));
        assert!(TextMatch::new(MatchMode::Prefix, true).matches(flutter, "messages"));
        assert!(TextMatch::new(MatchMode::Contains, false).matches(flutter, "Tab 2"));
        assert!(TextMatch::new(MatchMode::Exact, true).matches("ÉCOLE", "école"));
        assert_eq!(fold_case("ÀB×Þz"), "àb×þz");
        let r = TextMatch::EXACT.relaxations();
        assert_eq!(r.len(), 5);
        assert_eq!(r[0], TextMatch::new(MatchMode::Exact, true));
        assert_eq!(r[1], TextMatch::new(MatchMode::Prefix, false));
        // Relaxing a case-insensitive prefix never goes back to case-sensitive.
        assert_eq!(
            TextMatch::new(MatchMode::Prefix, true).relaxations(),
            [TextMatch::new(MatchMode::Contains, true)]
        );
        assert_eq!(
            TextMatch::new(MatchMode::Prefix, true).describe(),
            "starts with (ignoring case)"
        );
    }

    #[test]
    fn xpath_fold_tables_line_up() {
        let f = xpath_fold("@text");
        let parts: Vec<&str> = f.split('\'').collect();
        assert_eq!(parts[1].chars().count(), parts[3].chars().count());
        assert!(parts[1].starts_with("ABC") && parts[3].starts_with("abc"));
    }

    #[test]
    fn rect_center() {
        let r = Rect {
            x: 10.0,
            y: 20.0,
            width: 100.0,
            height: 50.0,
        };
        assert_eq!(r.center(), (60.0, 45.0));
    }
}
