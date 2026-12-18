//! Turns raw UiA2 helper / WDA XML page source into a compact, annotated
//! outline for the agent, and supports local filtering of that outline.
//!
//! Nodes are kept when they carry semantics (text, content-desc/label,
//! resource-id/identifier, value) or are interactive. Generic containers
//! (`android.view.View`, `XCUIElementTypeOther`) are *not* dropped when they
//! carry semantics, since that is all Flutter exposes. Empty layout wrappers
//! are flattened (their children move up a level).

use quick_xml::XmlVersion;
use quick_xml::events::{BytesStart, Event};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::driver::{Locator, TextMatch};
use crate::error::{Result, ToolError, code};

/// What `get_ui_tree`'s `filter_by` can select on: a locator (compared with
/// `filter_value`) or a state flag (`filter_value` "true" / "false", default
/// "true").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FilterBy {
    /// resource-id / accessibility identifier.
    Id,
    /// content-desc / accessibility label.
    AccessibilityId,
    /// text, content-desc / label, or value.
    Text,
    /// Full or short class, e.g. `android.widget.Button` or `Button`.
    Class,
    Selected,
    Checked,
    Enabled,
    Disabled,
    Focused,
    Clickable,
    Checkable,
    Scrollable,
    Editable,
}

impl FilterBy {
    /// The locator, for the non-flag variants.
    pub fn locator(self) -> Option<Locator> {
        Some(match self {
            FilterBy::Id => Locator::Id,
            FilterBy::AccessibilityId => Locator::AccessibilityId,
            FilterBy::Text => Locator::Text,
            FilterBy::Class => Locator::Class,
            _ => return None,
        })
    }

    pub fn is_flag(self) -> bool {
        self.locator().is_none()
    }
}

/// A parsed `get_ui_tree` filter.
#[derive(Debug, Clone, PartialEq)]
pub enum Filter {
    Locator(Locator, String, TextMatch),
    /// A state flag and the wanted value.
    Flag(FilterBy, bool),
}

impl Filter {
    /// Builds a filter from the tool arguments, with errors that say what is
    /// accepted.
    pub fn new(by: FilterBy, value: Option<String>, m: TextMatch) -> Result<Self> {
        match by.locator() {
            Some(l) => {
                let v = value.ok_or_else(|| {
                    ToolError::invalid(format!(
                        "filter_by {} needs filter_value",
                        serde_json::to_value(by).unwrap_or_default()
                    ))
                })?;
                if !m.is_exact() && !matches!(l, Locator::Text | Locator::AccessibilityId) {
                    return Err(ToolError::invalid(
                        "match / ignore_case apply to filter_by text and accessibility_id only",
                    ));
                }
                Ok(Filter::Locator(l, v, m))
            }
            None => {
                let want = match value.as_deref().map(str::trim) {
                    None | Some("") | Some("true") => true,
                    Some("false") => false,
                    Some(other) => {
                        return Err(ToolError::invalid(format!(
                            "filter_by {} is a state flag: filter_value must be \"true\" or \"false\" (got {other:?})",
                            serde_json::to_value(by).unwrap_or_default()
                        )));
                    }
                };
                Ok(Filter::Flag(by, want))
            }
        }
    }

    pub fn matches(&self, n: &Node) -> bool {
        match self {
            Filter::Locator(by, v, m) => n.matches(*by, v, *m),
            Filter::Flag(f, want) => n.has_flag(*f) == *want,
        }
    }
}

/// The accepted `filter_by` values, for error messages.
pub const FILTER_BY_VALUES: &str = "id, accessibility_id, text, class (with filter_value), or a state flag: \
     selected, checked, enabled, disabled, focused, clickable, checkable, scrollable, editable";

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
    /// `m` applies to `text` and `accessibility_id`.
    pub fn matches(&self, by: Locator, needle: &str, m: TextMatch) -> bool {
        let eq = |o: &Option<String>| o.as_deref() == Some(needle);
        let tm = |o: &Option<String>| o.as_deref().is_some_and(|v| m.matches(v, needle));
        match by {
            Locator::Id => {
                eq(&self.id)
                    || self
                        .id
                        .as_deref()
                        .is_some_and(|i| i.ends_with(&format!(":id/{needle}")))
            }
            Locator::AccessibilityId => tm(&self.label) || tm(&self.id),
            Locator::Text => tm(&self.text) || tm(&self.label) || tm(&self.value),
            Locator::Class => self.class == needle || self.short_class() == needle,
            _ => false,
        }
    }

    /// Whether a state flag is set (`enabled` = not `disabled`).
    pub fn has_flag(&self, f: FilterBy) -> bool {
        let name = match f {
            FilterBy::Enabled => return !self.flags.contains(&"disabled"),
            FilterBy::Selected => "selected",
            FilterBy::Checked => "checked",
            FilterBy::Disabled => "disabled",
            FilterBy::Focused => "focused",
            FilterBy::Clickable => "clickable",
            FilterBy::Checkable => "checkable",
            FilterBy::Scrollable => "scrollable",
            FilterBy::Editable => "editable",
            FilterBy::Id | FilterBy::AccessibilityId | FilterBy::Text | FilterBy::Class => {
                return false;
            }
        };
        self.flags.contains(&name)
    }

    /// The string a match was made on, for hints (label, else text, else value).
    pub fn display(&self) -> Option<&str> {
        self.label
            .as_deref()
            .or(self.text.as_deref())
            .or(self.value.as_deref())
            .or(self.id.as_deref())
    }

    /// Compact element description for `find_elements` / `get_element`:
    /// label, identifier, class and state flags (empty ones omitted).
    pub fn summary(&self) -> Value {
        let mut v = json!({"class": self.class});
        if let Some(l) = &self.label {
            v["label"] = json!(l);
        }
        if let Some(i) = &self.id {
            v["identifier"] = json!(i);
        }
        if let Some(val) = &self.value {
            v["value"] = json!(val);
        }
        if !self.flags.is_empty() {
            v["flags"] = json!(self.flags);
        }
        v
    }

    fn same_semantics(&self, o: &Node) -> bool {
        self.class == o.class
            && self.text == o.text
            && self.label == o.label
            && self.id == o.id
            && self.value == o.value
            && self.flags == o.flags
    }
}

/// The node behind a native element, found by its rect (as reported by the
/// helper) among `nodes` from [`parse_all`]. When several nodes share the
/// rect, `locator` (what found the element) and `text` narrow them down;
/// `None` when it stays ambiguous.
pub fn lookup<'a>(
    nodes: &'a [Node],
    rect: [i64; 4],
    text: Option<&str>,
    locator: Option<(Locator, &str, TextMatch)>,
) -> Option<&'a Node> {
    let mut c: Vec<&Node> = nodes.iter().filter(|n| n.rect == Some(rect)).collect();
    let narrow = |c: &mut Vec<&'a Node>, keep: &dyn Fn(&Node) -> bool| {
        let k: Vec<&Node> = c.iter().copied().filter(|n| keep(n)).collect();
        if !k.is_empty() {
            *c = k;
        }
    };
    if let Some((by, v, m)) = locator
        && matches!(
            by,
            Locator::Id | Locator::AccessibilityId | Locator::Text | Locator::Class
        )
    {
        narrow(&mut c, &|n| n.matches(by, v, m));
    }
    if let Some(t) = text.filter(|t| !t.is_empty()) {
        let s = Some(t.to_string());
        narrow(&mut c, &|n| n.text == s || n.label == s || n.value == s);
    }
    if c.len() > 1 {
        narrow(&mut c, &|n| n.has_semantics());
    }
    match c.as_slice() {
        [] => None,
        [first, rest @ ..] if rest.iter().all(|n| n.same_semantics(first)) => Some(first),
        _ => None,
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
        // Android (UiA2 helper)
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
    parse_with(xml, false)
}

/// Parses page source into every node, including empty layout wrappers
/// (element lookups by rect).
pub fn parse_all(xml: &str) -> Result<Vec<Node>> {
    parse_with(xml, true)
}

fn parse_with(xml: &str, keep_all: bool) -> Result<Vec<Node>> {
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
                    .is_some_and(|n| keep_all || n.has_semantics() || n.is_interactive());
                if keep {
                    out.extend(node);
                }
                stack.push(keep);
            }
            Event::Empty(e) => {
                let tag = AsRef::<str>::as_ref(&e.name()).to_string();
                if let Some(n) = to_node(&tag, &Attrs::from(&e)?, depth_of(&stack))
                    && (keep_all || n.has_semantics() || n.is_interactive())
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
pub fn find<'a>(nodes: &'a [Node], by: Locator, value: &str, m: TextMatch) -> Vec<&'a Node> {
    nodes.iter().filter(|n| n.matches(by, value, m)).collect()
}

/// Nodes matching a `get_ui_tree` filter.
pub fn filter<'a>(nodes: &'a [Node], f: &Filter) -> Vec<&'a Node> {
    nodes.iter().filter(|n| f.matches(n)).collect()
}

/// True when the tree looks like the semantics bridge is not on yet
/// (e.g. Flutter before accessibility is enabled): at most one meaningful node.
pub fn looks_empty(nodes: &[Node]) -> bool {
    nodes.iter().filter(|n| n.has_semantics()).count() <= 1
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::driver::MatchMode;

    /// UiA2 helper source of a Flutter bottom tab bar (release build): each
    /// tab's label is a multi-line content-desc, "Messages" sits in a wrapper
    /// with the same bounds, and the first tab is selected.
    pub(crate) const FLUTTER_TABS: &str = r#"<?xml version='1.0' encoding='UTF-8' standalone='yes' ?>
<hierarchy index="0" class="hierarchy" rotation="0" width="1080" height="2400">
  <android.widget.FrameLayout index="0" package="ing.example" class="android.widget.FrameLayout" text="" resource-id="" content-desc="" clickable="false" enabled="true" bounds="[0,0][1080,2400]">
    <android.view.View index="0" package="ing.example" class="android.view.View" text="" resource-id="" content-desc="Inbox" clickable="false" enabled="true" bounds="[40,200][1040,300]" />
    <android.view.View index="1" package="ing.example" class="android.view.View" text="" resource-id="" content-desc="" clickable="false" enabled="true" bounds="[0,2200][1080,2400]">
      <android.view.View index="0" package="ing.example" class="android.view.View" text="" resource-id="" content-desc="Home&#10;Tab 1 of 4" clickable="true" selected="true" enabled="true" bounds="[0,2200][270,2400]" />
      <android.view.View index="1" package="ing.example" class="android.view.View" text="" resource-id="" content-desc="" clickable="false" enabled="true" bounds="[270,2200][540,2400]">
        <android.view.View index="0" package="ing.example" class="android.view.View" text="" resource-id="tab_messages" content-desc="Messages&#10;Tab 2 of 4" clickable="true" selected="false" enabled="true" bounds="[270,2200][540,2400]" />
      </android.view.View>
      <android.view.View index="2" package="ing.example" class="android.view.View" text="" resource-id="" content-desc="Documents&#10;Tab 3 of 4" clickable="true" selected="false" enabled="true" bounds="[540,2200][810,2400]" />
      <android.view.View index="3" package="ing.example" class="android.view.View" text="" resource-id="" content-desc="Settings&#10;Tab 4 of 4" clickable="true" selected="false" enabled="false" bounds="[810,2200][1080,2400]" />
    </android.view.View>
  </android.widget.FrameLayout>
</hierarchy>"#;

    #[test]
    fn multi_line_flutter_labels_match_by_prefix_and_contains() {
        let nodes = parse(FLUTTER_TABS).unwrap();
        assert!(find(&nodes, Locator::Text, "Messages", TextMatch::EXACT).is_empty());
        let prefix = TextMatch::new(MatchMode::Prefix, false);
        let hits = find(&nodes, Locator::Text, "Messages", prefix);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id.as_deref(), Some("tab_messages"));
        assert_eq!(
            find(&nodes, Locator::AccessibilityId, "messages", prefix).len(),
            0
        );
        assert_eq!(
            find(
                &nodes,
                Locator::AccessibilityId,
                "messages",
                TextMatch::new(MatchMode::Prefix, true)
            )
            .len(),
            1
        );
        let tabs = find(
            &nodes,
            Locator::Text,
            "of 4",
            TextMatch::new(MatchMode::Contains, false),
        );
        assert_eq!(tabs.len(), 4);
    }

    #[test]
    fn filters_accept_state_flags() {
        let nodes = parse(FLUTTER_TABS).unwrap();
        let f = Filter::new(FilterBy::Selected, None, TextMatch::EXACT).unwrap();
        let sel = filter(&nodes, &f);
        assert_eq!(sel.len(), 1);
        assert_eq!(sel[0].label.as_deref(), Some("Home\nTab 1 of 4"));
        let f = Filter::new(FilterBy::Enabled, Some("false".into()), TextMatch::EXACT).unwrap();
        assert_eq!(
            filter(&nodes, &f)[0].display(),
            Some("Settings\nTab 4 of 4")
        );
        let f = Filter::new(FilterBy::Clickable, Some("true".into()), TextMatch::EXACT).unwrap();
        assert_eq!(filter(&nodes, &f).len(), 4);
        // Bad flag values and missing locator values say what is accepted.
        let e = Filter::new(FilterBy::Checked, Some("yes".into()), TextMatch::EXACT).unwrap_err();
        assert!(e.message.contains("\"true\" or \"false\""), "{}", e.message);
        let e = Filter::new(FilterBy::Text, None, TextMatch::EXACT).unwrap_err();
        assert!(e.message.contains("filter_value"), "{}", e.message);
        let e = Filter::new(
            FilterBy::Class,
            Some("View".into()),
            TextMatch::new(MatchMode::Prefix, false),
        )
        .unwrap_err();
        assert!(
            e.message.contains("text and accessibility_id"),
            "{}",
            e.message
        );
        let f = Filter::new(
            FilterBy::Text,
            Some("Documents".into()),
            TextMatch::new(MatchMode::Prefix, false),
        )
        .unwrap();
        assert_eq!(filter(&nodes, &f).len(), 1);
        // Unknown filter_by values are rejected by serde with the list.
        let err = serde_json::from_value::<FilterBy>(json!("pressed")).unwrap_err();
        assert!(err.to_string().contains("selected"), "{err}");
    }

    #[test]
    fn lookup_finds_the_node_behind_an_element() {
        let all = parse_all(FLUTTER_TABS).unwrap();
        // The wrapper and the tab share the rect: the locator decides.
        let rect = [270, 2200, 270, 200];
        let m = TextMatch::new(MatchMode::Prefix, false);
        let n = lookup(&all, rect, Some(""), Some((Locator::Text, "Messages", m))).unwrap();
        assert_eq!(n.label.as_deref(), Some("Messages\nTab 2 of 4"));
        let s = n.summary();
        assert_eq!(s["label"], "Messages\nTab 2 of 4");
        assert_eq!(s["identifier"], "tab_messages");
        assert_eq!(s["class"], "android.view.View");
        assert_eq!(s["flags"], json!(["clickable"]));
        // Without a locator, the node with semantics wins over the wrapper.
        assert_eq!(
            lookup(&all, rect, None, None).unwrap().id.as_deref(),
            Some("tab_messages")
        );
        let settings = lookup(&all, [810, 2200, 270, 200], None, None).unwrap();
        assert_eq!(
            settings.summary()["flags"],
            json!(["clickable", "disabled"])
        );
        assert!(lookup(&all, [1, 2, 3, 4], None, None).is_none());
    }

    /// Trimmed UiA2 helper source of a Flutter app (Semantics identifiers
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
        let welcome = find(
            &nodes,
            Locator::AccessibilityId,
            "Welcome back",
            TextMatch::EXACT,
        );
        assert_eq!(welcome.len(), 1);
        assert_eq!(welcome[0].class, "android.view.View");

        let by_id = find(&nodes, Locator::Id, "login_button", TextMatch::EXACT);
        assert_eq!(by_id.len(), 1);
        assert_eq!(by_id[0].label.as_deref(), Some("Log in"));
        assert_eq!(by_id[0].rect, Some([40, 600, 1000, 120]));

        assert_eq!(
            find(&nodes, Locator::Text, "Log in", TextMatch::EXACT).len(),
            1
        );
        assert_eq!(
            find(&nodes, Locator::Text, "Forgot\npassword?", TextMatch::EXACT).len(),
            1
        );
        assert_eq!(
            find(&nodes, Locator::Id, "email_field", TextMatch::EXACT)[0].flags,
            ["clickable", "editable"]
        );
        assert_eq!(
            find(&nodes, Locator::Class, "Button", TextMatch::EXACT).len(),
            1
        );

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
        let by_id = find(&nodes, Locator::Id, "login_button", TextMatch::EXACT);
        assert_eq!(by_id.len(), 1);
        assert_eq!(by_id[0].class, "XCUIElementTypeButton");
        assert_eq!(by_id[0].label.as_deref(), Some("Log in"));

        let by_label = find(
            &nodes,
            Locator::AccessibilityId,
            "Welcome back",
            TextMatch::EXACT,
        );
        assert_eq!(by_label.len(), 1);
        assert_eq!(by_label[0].class, "XCUIElementTypeOther");
        // name == label means no separate identifier.
        assert!(by_label[0].id.is_none());

        assert_eq!(
            find(&nodes, Locator::Text, "Email", TextMatch::EXACT).len(),
            1
        );
        assert_eq!(
            find(&nodes, Locator::Text, "v1.2.3", TextMatch::EXACT).len(),
            1
        );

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
