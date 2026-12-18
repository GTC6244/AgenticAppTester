//! Widget tree from the Flutter inspector (`getRootWidgetTree`), flattened,
//! compacted for the agent and searchable by key, type and text.
//!
//! The inspector returns the whole element tree (hundreds of framework
//! wrappers). The compact outline keeps widgets that matter to a tester:
//! those with a user key (`ValueKey`/`Key`/`ObjectKey`), visible text, or an
//! interactive / landmark type. Inside an interactive widget, only text and
//! keyed descendants are kept (a button's internal `InkWell`s are noise).

use serde::Serialize;
use serde_json::Value;

/// Widget finder strategies (`find_elements` `flutter_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlutterBy {
    Key,
    Type,
    Text,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct WidgetNode {
    #[serde(rename = "type")]
    pub widget_type: String,
    /// Normalized key: `login` for `ValueKey('login')`, `3` for `ValueKey(3)`;
    /// other keys as printed (`[GlobalKey#1a2b3]`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Global rect in tap units (Android device pixels, iOS points).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rect: Option<[i64; 4]>,
    #[serde(skip)]
    pub raw_key: Option<String>,
    /// Inspector object id (ephemeral, tied to the inspector object group).
    #[serde(skip)]
    pub value_id: Option<String>,
    #[serde(skip)]
    pub parent: Option<usize>,
    #[serde(skip)]
    pub keep: bool,
}

/// Interactive widgets: kept, and their internals collapsed.
const INTERACTIVE: &[&str] = &[
    "ElevatedButton",
    "TextButton",
    "OutlinedButton",
    "FilledButton",
    "IconButton",
    "FloatingActionButton",
    "BackButton",
    "CloseButton",
    "CupertinoButton",
    "InkWell",
    "InkResponse",
    "GestureDetector",
    "TextField",
    "TextFormField",
    "CupertinoTextField",
    "Checkbox",
    "CheckboxListTile",
    "Switch",
    "SwitchListTile",
    "CupertinoSwitch",
    "Radio",
    "RadioListTile",
    "Slider",
    "DropdownButton",
    "DropdownButtonFormField",
    "PopupMenuButton",
    "ListTile",
    "Tab",
    "Chip",
    "ActionChip",
    "ChoiceChip",
    "FilterChip",
    "InputChip",
];

/// Landmarks: kept for orientation.
const LANDMARKS: &[&str] = &[
    "Scaffold",
    "AppBar",
    "SliverAppBar",
    "CupertinoNavigationBar",
    "AlertDialog",
    "Dialog",
    "SimpleDialog",
    "CupertinoAlertDialog",
    "BottomSheet",
    "SnackBar",
    "Drawer",
    "BottomNavigationBar",
    "NavigationBar",
    "NavigationRail",
    "TabBar",
    "ListView",
    "GridView",
    "PageView",
    "CustomScrollView",
    "SingleChildScrollView",
    "Form",
    "Image",
    "Icon",
];

/// Parses the inspector JSON (the extension's `result`) into a pre-order list.
pub fn parse(root: &Value) -> Vec<WidgetNode> {
    let mut out: Vec<WidgetNode> = Vec::new();
    // Iterative: real trees are deep enough to make recursion risky.
    let mut stack: Vec<(&Value, Option<usize>)> = vec![(root, None)];
    while let Some((v, parent)) = stack.pop() {
        if !v.is_object() {
            continue;
        }
        let widget_type = v["widgetRuntimeType"]
            .as_str()
            .or_else(|| v["description"].as_str())
            .unwrap_or("?")
            .to_string();
        let raw_key = v["description"]
            .as_str()
            .and_then(|d| d.strip_prefix(&format!("{widget_type}-")))
            .filter(|k| k.starts_with('['))
            .map(str::to_string);
        let text = v["textPreview"]
            .as_str()
            .filter(|t| !t.trim().is_empty())
            .map(str::to_string);
        out.push(WidgetNode {
            key: raw_key.as_deref().map(normalize_key),
            raw_key,
            text,
            value_id: v["valueId"].as_str().map(str::to_string),
            parent,
            keep: v["createdByLocalProject"] == Value::Bool(true),
            widget_type,
            rect: None,
        });
        let me = out.len() - 1;
        if let Some(children) = v["children"].as_array() {
            for c in children.iter().rev() {
                stack.push((c, Some(me)));
            }
        }
    }
    hoist_text(&mut out);
    mark_kept(&mut out);
    out
}

/// `[<'login'>]` → `login`, `[<3>]` → `3`; other keys unchanged.
pub fn normalize_key(raw: &str) -> String {
    raw.strip_prefix("[<")
        .and_then(|k| k.strip_suffix(">]"))
        .map(|k| {
            k.strip_prefix('\'')
                .and_then(|k| k.strip_suffix('\''))
                .unwrap_or(k)
                .to_string()
        })
        .unwrap_or_else(|| raw.to_string())
}

/// A user-assigned key (as opposed to framework-internal GlobalKeys and
/// private slot keys such as `ValueKey(_ScaffoldSlot.body)`).
fn is_user_key(raw: &str) -> bool {
    (raw.starts_with("[<") || raw.starts_with("[ObjectKey")) && !normalize_key(raw).starts_with('_')
}

const TEXT_TYPES: &[&str] = &["Text", "SelectableText", "RichText"];

/// The inspector previews a paragraph's text on every widget whose first
/// render object is that paragraph (`DefaultTextStyle`, `Text`, `RichText`,
/// …). Keep it once: on the `Text` (else the `RichText`), so the agent sees
/// and finds one node per string.
fn hoist_text(nodes: &mut [WidgetNode]) {
    for n in nodes.iter_mut() {
        if !TEXT_TYPES.contains(&n.widget_type.as_str()) {
            n.text = None;
        }
    }
    for i in 0..nodes.len() {
        if nodes[i].widget_type != "RichText" || nodes[i].text.is_none() {
            continue;
        }
        if let Some(p) = nodes[i].parent
            && matches!(nodes[p].widget_type.as_str(), "Text" | "SelectableText")
        {
            let t = nodes[i].text.take();
            if nodes[p].text.is_none() {
                nodes[p].text = t;
            }
        }
    }
}

fn mark_kept(nodes: &mut [WidgetNode]) {
    // Pre-order: parents come first, so "inside an interactive widget" can be
    // carried down.
    let mut inside = vec![false; nodes.len()];
    for i in 0..nodes.len() {
        let n = &nodes[i];
        let in_interactive = n.parent.is_some_and(|p| inside[p]);
        let user_key = n.raw_key.as_deref().is_some_and(is_user_key);
        let t = n.widget_type.as_str();
        let interactive = INTERACTIVE.contains(&t);
        let keep = user_key
            || n.text.is_some()
            || (!in_interactive
                && (interactive || LANDMARKS.contains(&t) || (n.keep && !t.starts_with('_'))));
        inside[i] = in_interactive || (keep && interactive);
        nodes[i].keep = keep;
    }
}

/// Number of kept ancestors (indentation in the compact outline).
fn kept_depth(nodes: &[WidgetNode], i: usize) -> usize {
    let mut d = 0;
    let mut p = nodes[i].parent;
    while let Some(j) = p {
        if nodes[j].keep {
            d += 1;
        }
        p = nodes[j].parent;
    }
    d
}

fn line(n: &WidgetNode, depth: usize) -> String {
    let q = |v: &str| v.replace('\n', "\\n").replace('"', "\\\"");
    let mut s = format!("{}{}", "  ".repeat(depth), n.widget_type);
    if let Some(k) = &n.key {
        s.push_str(&format!(" key={}", q(k)));
    }
    if let Some(t) = &n.text {
        s.push_str(&format!(" \"{}\"", q(t)));
    }
    if let Some([x, y, w, h]) = n.rect {
        s.push_str(&format!(" [{x},{y} {w}x{h}]"));
    }
    s
}

/// Indices of the nodes shown in the compact outline.
pub fn kept(nodes: &[WidgetNode]) -> Vec<usize> {
    (0..nodes.len()).filter(|&i| nodes[i].keep).collect()
}

/// The compact outline: one line per kept widget.
pub fn render(nodes: &[WidgetNode]) -> String {
    kept(nodes)
        .into_iter()
        .map(|i| line(&nodes[i], kept_depth(nodes, i)))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Matches against the whole tree (not only the kept nodes).
pub fn find(nodes: &[WidgetNode], by: FlutterBy, value: &str) -> Vec<usize> {
    (0..nodes.len())
        .filter(|&i| {
            let n = &nodes[i];
            match by {
                FlutterBy::Key => {
                    n.key.as_deref() == Some(value) || n.raw_key.as_deref() == Some(value)
                }
                FlutterBy::Type => n.widget_type == value,
                FlutterBy::Text => n.text.as_deref() == Some(value),
            }
        })
        .collect()
}

/// Global rect of a box with `size` under a column-major 4x4 transform
/// (`RenderObject.getTransformTo(null)`), as `[x, y, w, h]`.
pub fn transform_rect(m: &[f64; 16], width: f64, height: f64) -> [f64; 4] {
    let apply = |x: f64, y: f64| {
        let w = m[3] * x + m[7] * y + m[15];
        let w = if w == 0.0 { 1.0 } else { w };
        (
            (m[0] * x + m[4] * y + m[12]) / w,
            (m[1] * x + m[5] * y + m[13]) / w,
        )
    };
    let pts = [
        apply(0.0, 0.0),
        apply(width, 0.0),
        apply(0.0, height),
        apply(width, height),
    ];
    let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    for (x, y) in pts {
        x0 = x0.min(x);
        y0 = y0.min(y);
        x1 = x1.max(x);
        y1 = y1.max(y);
    }
    [x0, y0, x1 - x0, y1 - y0]
}

/// Scales a logical-pixel rect to tap units and rounds it.
pub fn to_device(r: [f64; 4], scale: f64) -> [i64; 4] {
    r.map(|v| (v * scale).round() as i64)
}

/// `ext.flutter.driver` finder parameters for a Tier 2 command.
pub fn driver_finder(by: FlutterBy, value: &str) -> serde_json::Map<String, Value> {
    let mut m = serde_json::Map::new();
    match by {
        FlutterBy::Key => {
            m.insert("finderType".into(), "ByValueKey".into());
            m.insert("keyValueString".into(), value.into());
            let is_int = value.parse::<i64>().is_ok();
            m.insert(
                "keyValueType".into(),
                if is_int { "int" } else { "String" }.into(),
            );
        }
        FlutterBy::Type => {
            m.insert("finderType".into(), "ByType".into());
            m.insert("type".into(), value.into());
        }
        FlutterBy::Text => {
            m.insert("finderType".into(), "ByText".into());
            m.insert("text".into(), value.into());
        }
    }
    m
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    fn n(desc: &str, ty: &str, id: &str, children: Vec<Value>) -> Value {
        json!({"description": desc, "widgetRuntimeType": ty, "valueId": id, "children": children})
    }

    /// Shape of a real `getRootWidgetTree(isSummaryTree, withPreviews,
    /// fullDetails=false)` reply (the sample counter app), trimmed.
    pub fn sample_tree() -> Value {
        let text = |id: &str, s: &str, key: Option<&str>| {
            let desc = key.map_or("Text".to_string(), |k| format!("Text-{k}"));
            // Real replies preview the text on both Text and its RichText.
            let mut t = n(
                &desc,
                "Text",
                id,
                vec![
                    json!({"description": "RichText", "widgetRuntimeType": "RichText",
                    "valueId": format!("{id}r"), "textPreview": s, "children": []}),
                ],
            );
            if id != "inspector-11" {
                t["textPreview"] = json!(s);
            }
            t
        };
        n(
            "[root]",
            "RootWidget",
            "inspector-0",
            vec![n(
                "_RawViewInternal-[_DeprecatedRawViewKey FlutterView#2da52]",
                "_RawViewInternal",
                "inspector-1",
                vec![n(
                    "MaterialApp",
                    "MaterialApp",
                    "inspector-2",
                    vec![n(
                        "Scaffold",
                        "Scaffold",
                        "inspector-3",
                        vec![
                            n(
                                "AppBar",
                                "AppBar",
                                "inspector-4",
                                vec![text("inspector-5", "AAT sample", None)],
                            ),
                            n(
                                "ListView",
                                "ListView",
                                "inspector-6",
                                vec![
                                    n(
                                        "Padding",
                                        "Padding",
                                        "inspector-7",
                                        vec![text(
                                            "inspector-8",
                                            "Count: 0",
                                            Some("[<'counter'>]"),
                                        )],
                                    ),
                                    n(
                                        "ElevatedButton-[<'increment'>]",
                                        "ElevatedButton",
                                        "inspector-9",
                                        vec![n(
                                            "InkWell",
                                            "InkWell",
                                            "inspector-10",
                                            vec![text("inspector-11", "Increment", None)],
                                        )],
                                    ),
                                    n(
                                        "ListTile-[<3>]",
                                        "ListTile",
                                        "inspector-12",
                                        vec![json!({"description": "DefaultTextStyle",
                                            "widgetRuntimeType": "DefaultTextStyle",
                                            "valueId": "inspector-14", "textPreview": "Row 3",
                                            "children": [text("inspector-13", "Row 3", None)]})],
                                    ),
                                    n(
                                        "LayoutId-[<_ScaffoldSlot.body>]",
                                        "LayoutId",
                                        "inspector-15",
                                        vec![],
                                    ),
                                ],
                            ),
                        ],
                    )],
                )],
            )],
        )
    }

    #[test]
    fn compacts_the_inspector_tree() {
        let nodes = parse(&sample_tree());
        let out = render(&nodes);
        assert_eq!(
            out,
            "Scaffold\n  AppBar\n    Text \"AAT sample\"\n  ListView\n    Text key=counter \"Count: 0\"\n    \
             ElevatedButton key=increment\n      Text \"Increment\"\n    ListTile key=3\n      Text \"Row 3\""
        );
        // Framework wrappers, the button's InkWell and RichText are dropped.
        assert!(!out.contains("InkWell") && !out.contains("RichText") && !out.contains("Padding"));
        assert!(!out.contains("FlutterView"));
    }

    #[test]
    fn finders_match_key_type_and_text() {
        let nodes = parse(&sample_tree());
        let by_key = find(&nodes, FlutterBy::Key, "increment");
        assert_eq!(by_key.len(), 1);
        assert_eq!(nodes[by_key[0]].widget_type, "ElevatedButton");
        assert_eq!(nodes[by_key[0]].value_id.as_deref(), Some("inspector-9"));
        // The raw form and int keys work too.
        assert_eq!(find(&nodes, FlutterBy::Key, "[<'increment'>]"), by_key);
        assert_eq!(find(&nodes, FlutterBy::Key, "3").len(), 1);
        assert_eq!(find(&nodes, FlutterBy::Type, "Text").len(), 4);
        // Text is hoisted to the Text widget, so it matches once.
        let t = find(&nodes, FlutterBy::Text, "Increment");
        assert_eq!(t.len(), 1);
        assert_eq!(nodes[t[0]].widget_type, "Text");
        assert!(find(&nodes, FlutterBy::Text, "nope").is_empty());
        // Non-kept nodes are searchable as well.
        assert_eq!(find(&nodes, FlutterBy::Type, "InkWell").len(), 1);
    }

    #[test]
    fn key_normalization() {
        assert_eq!(normalize_key("[<'login'>]"), "login");
        assert_eq!(normalize_key("[<42>]"), "42");
        assert_eq!(normalize_key("[GlobalKey#1a2b3]"), "[GlobalKey#1a2b3]");
        assert!(is_user_key("[<'x'>]") && !is_user_key("[GlobalKey#1]"));
        assert!(!is_user_key("[<_ScaffoldSlot.body>]"));
        assert!(!is_user_key("[GlobalObjectKey _MaterialAppState#2f6c0]"));
    }

    #[test]
    fn rect_from_transform() {
        // Translation only (the sample's button, logical px).
        let mut m = [0.0; 16];
        m[0] = 1.0;
        m[5] = 1.0;
        m[10] = 1.0;
        m[15] = 1.0;
        m[12] = 142.3867530822754;
        m[13] = 186.0;
        let r = transform_rect(&m, 117.22649383544922, 48.0);
        assert_eq!(to_device(r, 1.0), [142, 186, 117, 48]);
        assert_eq!(to_device(r, 2.75), [392, 512, 322, 132]);
        // Scale 2 about the origin.
        m[0] = 2.0;
        m[5] = 2.0;
        assert_eq!(
            to_device(transform_rect(&m, 10.0, 5.0), 1.0),
            [142, 186, 20, 10]
        );
    }

    #[test]
    fn driver_finders() {
        let f = driver_finder(FlutterBy::Key, "login");
        assert_eq!(f["finderType"], "ByValueKey");
        assert_eq!(f["keyValueType"], "String");
        assert_eq!(driver_finder(FlutterBy::Key, "3")["keyValueType"], "int");
        assert_eq!(driver_finder(FlutterBy::Text, "OK")["text"], "OK");
        assert_eq!(driver_finder(FlutterBy::Type, "Switch")["type"], "Switch");
    }
}
