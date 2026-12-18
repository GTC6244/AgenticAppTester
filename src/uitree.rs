//! Turns raw UiAutomator2 / WDA XML page source into a compact, annotated
//! outline for the agent, and supports local filtering of that outline.
//!
//! Nodes are kept when they carry semantics (text, content-desc/label,
//! resource-id/identifier, value) or are interactive. Generic containers
//! (`android.view.View`, `XCUIElementTypeOther`) are *not* dropped when they
//! carry semantics, since that is all Flutter exposes. Empty layout wrappers
//! are flattened (their children move up a level).

use quick_xml::XmlVersion;
use quick_xml::events::{BytesStart, Event};
use serde::Serialize;

use crate::driver::Locator;
use crate::error::{Result, ToolError, code};

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Node {
    #[serde(skip)]
    pub depth: usize,
    /// Full class / XCUIElementType.
    pub class: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Android content-desc / iOS label.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Android resource-id / iOS accessibility identifier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rect: Option<[i64; 4]>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub flags: Vec<&'static str>,
}

impl Node {
    fn has_semantics(&self) -> bool {
        self.text.is_some() || self.label.is_some() || self.id.is_some() || self.value.is_some()
    }

    fn is_interactive(&self) -> bool {
        self.flags.iter().any(|f| {
            matches!(
                *f,
                "clickable" | "long_clickable" | "scrollable" | "checkable" | "editable"
            )
        })
    }

    fn short_class(&self) -> &str {
        let c = self.class.rsplit('.').next().unwrap_or(&self.class);
        c.strip_prefix("XCUIElementType").unwrap_or(c)
    }

    /// One-line rendering used by the compact tree.
    pub fn line(&self) -> String {
        let mut s = format!("{}{}", "  ".repeat(self.depth), self.short_class());
        let q = |v: &str| v.replace('\n', "\\n").replace('"', "\\\"");
        if let Some(t) = &self.text {
            s.push_str(&format!(" \"{}\"", q(t)));
        }
        if let Some(l) = &self.label {
            s.push_str(&format!(" label=\"{}\"", q(l)));
        }
        if let Some(i) = &self.id {
            s.push_str(&format!(" id={i}"));
        }
        if let Some(v) = &self.value {
            s.push_str(&format!(" value=\"{}\"", q(v)));
        }
        if let Some([x, y, w, h]) = self.rect {
            s.push_str(&format!(" [{x},{y} {w}x{h}]"));
        }
        if !self.flags.is_empty() {
            s.push_str(&format!(" {{{}}}", self.flags.join(",")));
        }
        s
    }

    /// Local match for `get_ui_tree`'s filter (mirrors the driver locators).
    pub fn matches(&self, by: Locator, needle: &str) -> bool {
        let eq = |o: &Option<String>| o.as_deref() == Some(needle);
        match by {
            Locator::Id => {
                eq(&self.id)
                    || self
                        .id
                        .as_deref()
                        .is_some_and(|i| i.ends_with(&format!(":id/{needle}")))
            }
            Locator::AccessibilityId => eq(&self.label) || eq(&self.id),
            Locator::Text => eq(&self.text) || eq(&self.label) || eq(&self.value),
            Locator::Class => self.class == needle || self.short_class() == needle,
            _ => false,
        }
    }
}

fn non_empty(s: Option<String>) -> Option<String> {
    s.filter(|v| !v.trim().is_empty())
}

struct Attrs(Vec<(String, String)>);

impl Attrs {
    fn from(e: &BytesStart) -> Result<Self> {
        let mut v = Vec::new();
        for a in e.attributes().with_checks(false) {
            let a = a.map_err(xml_err)?;
            let key = AsRef::<str>::as_ref(&a.key).to_string();
            let val = a
                .normalized_value(XmlVersion::Implicit1_0)
                .map_err(xml_err)?
                .into_owned();
            v.push((key, val));
        }
        Ok(Self(v))
    }

    fn get(&self, k: &str) -> Option<String> {
        self.0
            .iter()
            .find(|(key, _)| key == k)
            .map(|(_, v)| v.clone())
    }

    fn flag(&self, k: &str) -> bool {
        self.get(k).as_deref() == Some("true")
    }
}

fn xml_err(e: impl std::fmt::Display) -> ToolError {
    ToolError::transport(
        code::HELPER_PROTOCOL,
        format!("unparseable page source: {e}"),
    )
}

/// Parses Android `bounds="[l,t][r,b]"` into `[x, y, w, h]`.
fn parse_bounds(b: &str) -> Option<[i64; 4]> {
    let nums: Vec<i64> = b
        .split(|c: char| !c.is_ascii_digit() && c != '-')
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse().ok())
        .collect();
    match nums.as_slice() {
        [l, t, r, b] => Some([*l, *t, r - l, b - t]),
        _ => None,
    }
}

fn to_node(tag: &str, a: &Attrs, depth: usize) -> Option<Node> {
    if tag == "hierarchy" || tag == "AppiumAUT" {
        return None;
    }
    let mut flags = Vec::new();
    let node = if let Some(bounds) = a.get("bounds") {
        // Android (UiAutomator2)
        for (attr, flag) in [
            ("clickable", "clickable"),
            ("long-clickable", "long_clickable"),
            ("scrollable", "scrollable"),
            ("checkable", "checkable"),
            ("checked", "checked"),
            ("selected", "selected"),
            ("focused", "focused"),
            ("password", "password"),
        ] {
            if a.flag(attr) {
                flags.push(flag);
            }
        }
        if a.get("enabled").as_deref() == Some("false") {
            flags.push("disabled");
        }
        let class = a.get("class").unwrap_or_else(|| tag.to_string());
        if class.ends_with("EditText") {
            flags.push("editable");
        }
        Node {
            depth,
            class,
            text: non_empty(a.get("text")),
            label: non_empty(a.get("content-desc")),
            id: non_empty(a.get("resource-id")),
            value: None,
            rect: parse_bounds(&bounds),
            flags,
        }
    } else {
        // iOS (WebDriverAgent). `name` is the identifier when set, else the label.
        let class = a.get("type").unwrap_or_else(|| tag.to_string());
        let label = non_empty(a.get("label"));
        let name = non_empty(a.get("name"));
        let id = name.filter(|n| Some(n) != label.as_ref());
        if a.get("enabled").as_deref() == Some("false") {
            flags.push("disabled");
        }
        if a.get("visible").as_deref() == Some("false") {
            flags.push("hidden");
        }
        if a.flag("selected") {
            flags.push("selected");
        }
        if matches!(
            class.as_str(),
            "XCUIElementTypeButton"
                | "XCUIElementTypeCell"
                | "XCUIElementTypeLink"
                | "XCUIElementTypeSwitch"
        ) {
            flags.push("clickable");
        }
        if matches!(
            class.as_str(),
            "XCUIElementTypeTextField"
                | "XCUIElementTypeSecureTextField"
                | "XCUIElementTypeTextView"
        ) {
            flags.push("editable");
        }
        let num = |k: &str| {
            a.get(k)
                .and_then(|v| v.parse::<f64>().ok())
                .map(|f| f.round() as i64)
        };
        let rect = match (num("x"), num("y"), num("width"), num("height")) {
            (Some(x), Some(y), Some(w), Some(h)) => Some([x, y, w, h]),
            _ => None,
        };
        let value = non_empty(a.get("value")).filter(|v| Some(v) != label.as_ref());
        Node {
            depth,
            class,
            text: None,
            label,
            id,
            value,
            rect,
            flags,
        }
    };
    Some(node)
}

/// Parses page source into the list of meaningful nodes (pre-order).
pub fn parse(xml: &str) -> Result<Vec<Node>> {
    let mut reader = quick_xml::Reader::from_str(xml);
    let mut out = Vec::new();
    // For each open element: whether it emitted a node (affects child depth).
    let mut stack: Vec<bool> = Vec::new();
    let depth_of = |stack: &[bool]| stack.iter().filter(|e| **e).count();
    loop {
        match reader.read_event().map_err(xml_err)? {
            Event::Start(e) => {
                let tag = AsRef::<str>::as_ref(&e.name()).to_string();
                let node = to_node(&tag, &Attrs::from(&e)?, depth_of(&stack));
                let keep = node
                    .as_ref()
                    .is_some_and(|n| n.has_semantics() || n.is_interactive());
                if keep {
                    out.extend(node);
                }
                stack.push(keep);
            }
            Event::Empty(e) => {
                let tag = AsRef::<str>::as_ref(&e.name()).to_string();
                if let Some(n) = to_node(&tag, &Attrs::from(&e)?, depth_of(&stack))
                    && (n.has_semantics() || n.is_interactive())
                {
                    out.push(n);
                }
            }
            Event::End(_) => {
                stack.pop();
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(out)
}

/// Renders nodes as an indented outline.
pub fn render(nodes: &[Node]) -> String {
    nodes.iter().map(Node::line).collect::<Vec<_>>().join("\n")
}

/// Nodes matching a locator (Id, AccessibilityId, Text, Class).
pub fn find<'a>(nodes: &'a [Node], by: Locator, value: &str) -> Vec<&'a Node> {
    nodes.iter().filter(|n| n.matches(by, value)).collect()
}

/// True when the tree looks like the semantics bridge is not on yet
/// (e.g. Flutter before accessibility is enabled): at most one meaningful node.
pub fn looks_empty(nodes: &[Node]) -> bool {
    nodes.iter().filter(|n| n.has_semantics()).count() <= 1
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Trimmed UiAutomator2 source of a Flutter app (Semantics identifiers
    /// become resource-id, labels land in content-desc of android.view.View).
    const FLUTTER_ANDROID: &str = r#"<?xml version='1.0' encoding='UTF-8' standalone='yes' ?>
<hierarchy index="0" class="hierarchy" rotation="0" width="1080" height="2400">
  <android.widget.FrameLayout index="0" package="com.example.app" class="android.widget.FrameLayout" text="" resource-id="" content-desc="" clickable="false" enabled="true" bounds="[0,0][1080,2400]" displayed="true">
    <android.view.View index="0" package="com.example.app" class="android.view.View" text="" resource-id="" content-desc="" clickable="false" enabled="true" bounds="[0,0][1080,2400]" displayed="true">
      <android.view.View index="0" package="com.example.app" class="android.view.View" text="" resource-id="" content-desc="Welcome back" clickable="false" enabled="true" bounds="[40,200][1040,300]" displayed="true" />
      <android.widget.EditText index="1" package="com.example.app" class="android.widget.EditText" text="" resource-id="email_field" content-desc="" hint="Email" clickable="true" focusable="true" enabled="true" bounds="[40,400][1040,520]" displayed="true" />
      <android.widget.Button index="2" package="com.example.app" class="android.widget.Button" text="" resource-id="login_button" content-desc="Log in" clickable="true" enabled="true" bounds="[40,600][1040,720]" displayed="true" />
      <android.view.View index="3" package="com.example.app" class="android.view.View" text="" resource-id="" content-desc="Forgot&#10;password?" clickable="true" enabled="true" bounds="[40,800][1040,880]" displayed="true" />
    </android.view.View>
  </android.widget.FrameLayout>
</hierarchy>"#;

    /// Trimmed WDA source of the same Flutter app.
    const FLUTTER_IOS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<XCUIElementTypeApplication type="XCUIElementTypeApplication" name="Example" label="Example" enabled="true" visible="true" accessible="false" x="0" y="0" width="390" height="844" index="0">
  <XCUIElementTypeWindow type="XCUIElementTypeWindow" enabled="true" visible="true" accessible="false" x="0" y="0" width="390" height="844" index="0">
    <XCUIElementTypeOther type="XCUIElementTypeOther" enabled="true" visible="true" accessible="false" x="0" y="0" width="390" height="844" index="0">
      <XCUIElementTypeOther type="XCUIElementTypeOther" name="Welcome back" label="Welcome back" enabled="true" visible="true" accessible="true" x="20" y="100" width="350" height="50" index="0"/>
      <XCUIElementTypeTextField type="XCUIElementTypeTextField" name="email_field" label="Email" enabled="true" visible="true" accessible="true" x="20" y="200" width="350" height="56" index="1"/>
      <XCUIElementTypeButton type="XCUIElementTypeButton" name="login_button" label="Log in" enabled="true" visible="true" accessible="true" x="20" y="300" width="350" height="56" index="2"/>
      <XCUIElementTypeStaticText type="XCUIElementTypeStaticText" value="v1.2.3" name="v1.2.3" label="v1.2.3" enabled="true" visible="true" accessible="true" x="20" y="800" width="100" height="20" index="3"/>
    </XCUIElementTypeOther>
  </XCUIElementTypeWindow>
</XCUIElementTypeApplication>"#;

    #[test]
    fn flutter_android_tree_keeps_semantics_and_finds_by_id_and_label() {
        let nodes = parse(FLUTTER_ANDROID).unwrap();
        // Generic View with a content-desc survives; empty wrappers are dropped.
        let welcome = find(&nodes, Locator::AccessibilityId, "Welcome back");
        assert_eq!(welcome.len(), 1);
        assert_eq!(welcome[0].class, "android.view.View");

        let by_id = find(&nodes, Locator::Id, "login_button");
        assert_eq!(by_id.len(), 1);
        assert_eq!(by_id[0].label.as_deref(), Some("Log in"));
        assert_eq!(by_id[0].rect, Some([40, 600, 1000, 120]));

        assert_eq!(find(&nodes, Locator::Text, "Log in").len(), 1);
        assert_eq!(find(&nodes, Locator::Text, "Forgot\npassword?").len(), 1);
        assert_eq!(
            find(&nodes, Locator::Id, "email_field")[0].flags,
            ["clickable", "editable"]
        );
        assert_eq!(find(&nodes, Locator::Class, "Button").len(), 1);

        let out = render(&nodes);
        assert!(
            out.contains("Button label=\"Log in\" id=login_button [40,600 1000x120] {clickable}"),
            "{out}"
        );
        assert!(out.contains("View label=\"Forgot\\npassword?\""), "{out}");
        assert!(!out.contains("FrameLayout"), "{out}");
        assert!(!looks_empty(&nodes));
    }

    #[test]
    fn flutter_ios_tree_keeps_semantics_and_finds_by_id_and_label() {
        let nodes = parse(FLUTTER_IOS).unwrap();
        let by_id = find(&nodes, Locator::Id, "login_button");
        assert_eq!(by_id.len(), 1);
        assert_eq!(by_id[0].class, "XCUIElementTypeButton");
        assert_eq!(by_id[0].label.as_deref(), Some("Log in"));

        let by_label = find(&nodes, Locator::AccessibilityId, "Welcome back");
        assert_eq!(by_label.len(), 1);
        assert_eq!(by_label[0].class, "XCUIElementTypeOther");
        // name == label means no separate identifier.
        assert!(by_label[0].id.is_none());

        assert_eq!(find(&nodes, Locator::Text, "Email").len(), 1);
        assert_eq!(find(&nodes, Locator::Text, "v1.2.3").len(), 1);

        let out = render(&nodes);
        assert!(
            out.contains("Button label=\"Log in\" id=login_button [20,300 350x56] {clickable}"),
            "{out}"
        );
        assert!(out.contains("Other label=\"Welcome back\""), "{out}");
        assert!(!out.contains("Window"), "{out}");
    }

    #[test]
    fn empty_tree_detection() {
        let empty = r#"<hierarchy><android.widget.FrameLayout class="android.widget.FrameLayout" text="" content-desc="" resource-id="" bounds="[0,0][10,10]"><android.view.View class="android.view.View" bounds="[0,0][10,10]"/></android.widget.FrameLayout></hierarchy>"#;
        let nodes = parse(empty).unwrap();
        assert!(nodes.is_empty());
        assert!(looks_empty(&nodes));
    }

    #[test]
    fn bounds_parsing() {
        assert_eq!(parse_bounds("[0,10][100,60]"), Some([0, 10, 100, 50]));
        assert_eq!(parse_bounds("junk"), None);
    }

    #[test]
    fn malformed_xml_is_protocol_error() {
        assert!(parse("<a><b></a>").is_err());
    }
}
