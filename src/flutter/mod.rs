//! Optional Flutter-aware layer over the Dart VM service (debug builds).
//!
//! Sits next to the native driver, never replaces it: reads (widget tree,
//! `flutter_*` finders, frame-based idle waits) come from the VM service,
//! while every action is still a native tap at the widget's global rect.
//! When there is no usable VM service (release build, profile build without
//! inspector extensions, not a Flutter app) everything falls back to the
//! native semantics path and the reason is reported in `capabilities`.
//!
//! ```text
//! logcat / syslog ──URI──▶ forward (adb / iproxy, leased host port)
//!     ──ws──▶ VM service ──▶ ext.flutter.inspector.* / Flutter.Frame events
//! ```

pub mod discovery;
pub mod tree;
pub mod vm;

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;
use futures_util::StreamExt;
use serde::Serialize;
use serde_json::{Map, Value, json};
use tokio::sync::broadcast::error::RecvError;

use crate::config::FlutterConfig;
use crate::error::{Result, STALE_HINT, ToolError, code};
use crate::runner::Background;
use tree::{FlutterBy, WidgetNode};
use vm::{StreamEvent, VmService};

/// Inspector object group used for every tree read (disposed before the next).
const GROUP: &str = "aat";
/// Element IDs handed out for widgets: `flutter:<generation>:<index>`.
const ID_PREFIX: &str = "flutter:";
/// Rect resolutions in flight at once (each is a handful of VM requests).
const RECT_CONCURRENCY: usize = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// VM service with widget-inspector extensions: full Tier 1.
    Debug,
    /// VM service without inspector extensions: frame events only.
    Profile,
    /// A Flutter app with no VM service.
    Release,
    /// No Flutter engine seen in the app's log.
    NotFlutter,
    /// Could not tell (no app known, log rotated, discovery failed).
    Unknown,
    /// `flutter.enabled = false`.
    Disabled,
}

/// A VM service forward owned by the session (torn down by the engine).
pub enum Forward {
    None,
    /// `adb forward tcp:<host_port> tcp:<device port>`.
    Adb {
        serial: String,
        host_port: u16,
    },
    /// iOS forwarder process (`iproxy` / `ios forward`) on `host_port`.
    Proc {
        host_port: u16,
        proc: Box<dyn Background>,
    },
}

impl Forward {
    pub fn host_port(&self) -> Option<u16> {
        match self {
            Forward::None => None,
            Forward::Adb { host_port, .. } | Forward::Proc { host_port, .. } => Some(*host_port),
        }
    }
}

struct Conn {
    vm: VmService,
    isolate: String,
    /// Inspector tree extension to use (newest available).
    inspector: Option<&'static str>,
    /// `ext.flutter.driver` registered *and* enabled in config.
    driver: bool,
    driver_registered: bool,
    /// Logical pixels → tap units (Android: device pixel ratio; iOS: 1).
    scale: f64,
    endpoint: String,
    /// Fixed VM id of `WidgetInspectorService._instance` (rect lookups).
    inspector_field: Mutex<Option<String>>,
    /// Why rects could not be resolved on the last read (the lookup relies
    /// on private Flutter fields that a Flutter upgrade may rename).
    rects_note: Mutex<Option<String>>,
}

impl Conn {
    fn rects_note(&self) -> Option<String> {
        self.rects_note
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

struct Inner {
    app: Option<String>,
    mode: Mode,
    reason: Option<String>,
    conn: Option<Conn>,
    forward: Forward,
    /// The connection dropped since the last detection.
    lost: bool,
}

#[derive(Default)]
struct Cache {
    generation: u64,
    nodes: Vec<WidgetNode>,
    /// Tier 2 finders for unambiguous `find_elements` hits.
    finders: HashMap<usize, (FlutterBy, String)>,
}

/// A widget resolved from a `flutter:` element ID.
#[derive(Debug, Clone)]
pub struct Widget {
    pub node: WidgetNode,
    pub finder: Option<(FlutterBy, String)>,
}

impl Widget {
    /// Center of the widget's rect, in tap units.
    pub fn center(&self) -> Result<(f64, f64)> {
        let [x, y, w, h] = self.node.rect.ok_or_else(|| {
            ToolError::app(
                code::NO_SUCH_ELEMENT,
                format!("{} has no on-screen rect", self.node.widget_type),
            )
            .with_hint(
                "The widget is not laid out (off-screen or not a box), or rects are unavailable \
                 (see flutter.capabilities.rects_note from get_active_app). Scroll it into view and \
                 find it again, or use a native locator.",
            )
        })?;
        Ok((x as f64 + w as f64 / 2.0, y as f64 + h as f64 / 2.0))
    }
}

pub struct FlutterContext {
    pub cfg: FlutterConfig,
    inner: tokio::sync::Mutex<Inner>,
    cache: Mutex<Cache>,
    generation: AtomicU64,
    /// Serializes detection, re-detection and teardown, so concurrent tool
    /// calls never overwrite (and leak) each other's forward and port lease.
    detect: tokio::sync::Mutex<()>,
    /// The fallback state (mode, app, reason) whose full reason the agent has
    /// already been given: later responses carry the short summary only.
    reported: Mutex<Option<String>>,
}

pub fn is_flutter_id(id: &str) -> bool {
    id.starts_with(ID_PREFIX)
}

impl FlutterContext {
    pub fn new(cfg: FlutterConfig) -> Self {
        let (mode, reason) = if cfg.enabled {
            (Mode::Unknown, Some("not detected yet".to_string()))
        } else {
            (
                Mode::Disabled,
                Some("disabled in config (flutter.enabled = false)".to_string()),
            )
        };
        Self {
            cfg,
            inner: tokio::sync::Mutex::new(Inner {
                app: None,
                mode,
                reason,
                conn: None,
                forward: Forward::None,
                lost: false,
            }),
            cache: Mutex::new(Cache::default()),
            generation: AtomicU64::new(0),
            detect: tokio::sync::Mutex::new(()),
            reported: Mutex::new(None),
        }
    }

    /// Held for the whole of a detection or a forward teardown.
    pub async fn detect_guard(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.detect.lock().await
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The app the current state belongs to.
    pub async fn app(&self) -> Option<String> {
        self.inner.lock().await.app.clone()
    }

    /// Connected with a widget inspector (Tier 1 usable).
    pub async fn connected(&self) -> bool {
        let mut inner = self.inner.lock().await;
        Self::check_alive(&mut inner);
        inner.conn.as_ref().is_some_and(|c| c.inspector.is_some())
    }

    /// The VM service connection dropped (re-detect on the next chance).
    pub async fn lost(&self) -> bool {
        let mut inner = self.inner.lock().await;
        Self::check_alive(&mut inner);
        inner.lost
    }

    /// Connected at all (frame events usable).
    pub async fn has_vm(&self) -> bool {
        let mut inner = self.inner.lock().await;
        Self::check_alive(&mut inner);
        inner.conn.is_some()
    }

    fn check_alive(inner: &mut Inner) {
        if let Some(c) = inner.conn.as_ref().filter(|c| c.vm.is_stale()) {
            let why = if c.vm.is_closed() {
                "the Dart VM service connection was lost (app killed or relaunched)"
            } else {
                "the Flutter isolate went away (hot restart)"
            };
            inner.conn = None;
            inner.lost = true;
            inner.reason = Some(format!(
                "{why}; it is re-detected on the next launch_app / get_active_app"
            ));
        }
    }

    /// Records a fallback (no VM service). Returns the previous forward for
    /// teardown.
    pub async fn set_unavailable(
        &self,
        app: Option<String>,
        mode: Mode,
        reason: impl Into<String>,
    ) -> Forward {
        let mut inner = self.inner.lock().await;
        inner.app = app;
        inner.mode = mode;
        inner.reason = Some(reason.into());
        inner.conn = None;
        inner.lost = false;
        self.clear_cache();
        std::mem::replace(&mut inner.forward, Forward::None)
    }

    /// Takes the forward (for teardown at session end).
    pub async fn take_forward(&self) -> Forward {
        let mut inner = self.inner.lock().await;
        inner.conn = None;
        std::mem::replace(&mut inner.forward, Forward::None)
    }

    fn clear_cache(&self) {
        *self.cache() = Cache::default();
    }

    /// Connects to the VM service at `ws_url` and probes the isolate. On
    /// failure the state records the reason (silent fallback) and the
    /// forward is handed back for teardown. On success any forward it
    /// replaces is handed back for teardown.
    pub async fn attach(
        &self,
        app: Option<String>,
        ws_url: &str,
        endpoint: String,
        forward: Forward,
        scale: f64,
    ) -> std::result::Result<Forward, Forward> {
        let timeout = Duration::from_millis(self.cfg.rpc_timeout_ms);
        let r = async {
            let vm = VmService::connect(ws_url, timeout).await?;
            let deadline = Instant::now() + Duration::from_millis(self.cfg.discovery_timeout_ms);
            let probe = probe(&vm, deadline).await?;
            // Frame events; "already subscribed" is fine.
            let _ = vm
                .call("streamListen", json!({"streamId": "Extension"}))
                .await;
            Ok::<_, ToolError>((vm, probe))
        }
        .await;
        let mut inner = self.inner.lock().await;
        inner.app = app;
        inner.lost = false;
        self.clear_cache();
        match r {
            Ok((vm, p)) => {
                inner.mode = p.mode;
                inner.reason = match p.mode {
                    Mode::Debug => None,
                    Mode::Profile => Some(
                        "profile build: the widget inspector extensions are debug-only, so the tree and \
                         flutter_* finders use native semantics; frame events still drive wait_for_idle"
                            .into(),
                    ),
                    _ => Some(
                        "the VM service has no Flutter isolate with ext.flutter.* extensions".into(),
                    ),
                };
                let driver = p.driver && self.cfg.driver_extension;
                inner.conn = Some(Conn {
                    vm,
                    isolate: p.isolate,
                    inspector: p.inspector,
                    driver,
                    driver_registered: p.driver,
                    scale,
                    endpoint,
                    inspector_field: Mutex::new(None),
                    rects_note: Mutex::new(None),
                });
                Ok(std::mem::replace(&mut inner.forward, forward))
            }
            Err(e) => {
                inner.mode = Mode::Unknown;
                inner.reason = Some(format!(
                    "found a VM service URI but could not use it: {}",
                    e.message
                ));
                inner.conn = None;
                Err(forward)
            }
        }
    }

    /// `flutter: {available, mode, capabilities}` for start_session /
    /// get_active_app.
    pub async fn status(&self) -> Value {
        let mut inner = self.inner.lock().await;
        Self::check_alive(&mut inner);
        let c = inner.conn.as_ref();
        let tree = c.is_some_and(|c| c.inspector.is_some());
        let mut caps = json!({
            "widget_tree": tree,
            "finders": if tree { json!(["flutter_key", "flutter_type", "flutter_text"]) } else { json!([]) },
            "frame_events": c.is_some(),
            "wait_for_idle": if c.is_some() { "flutter_frames" } else { "native_tree_settle" },
            "actions": "native",
            "rects": tree && c.is_some_and(|c| c.rects_note().is_none()),
        });
        if let Some(n) = c.and_then(Conn::rects_note) {
            caps["rects_note"] = json!(n);
        }
        match c {
            Some(c) => {
                caps["driver_extension"] = json!(c.driver);
                if c.driver_registered && !c.driver {
                    caps["driver_extension_note"] = json!(
                        "ext.flutter.driver is registered but flutter.driver_extension is off"
                    );
                } else if !c.driver_registered && self.cfg.driver_extension {
                    caps["driver_extension_note"] = json!(
                        "flutter.driver_extension is on but the app does not register ext.flutter.driver \
                         (needs enableFlutterDriverExtension() in a test entry point)"
                    );
                }
            }
            None => caps["driver_extension"] = json!(false),
        }
        if !tree {
            caps["fallback"] = json!("native_semantics");
        }
        if let Some(r) = &inner.reason {
            caps["reason"] = json!(r);
        }
        let mut v = json!({
            "available": tree,
            "mode": inner.mode,
            "app": inner.app,
            "capabilities": caps,
        });
        if let Some(c) = c {
            v["vm_service"] = json!(c.endpoint);
            v["isolate"] = json!(c.isolate);
        }
        v
    }

    /// Short state, e.g. `available (debug)`, `unavailable (release)`.
    pub async fn summary(&self) -> String {
        let mut inner = self.inner.lock().await;
        Self::check_alive(&mut inner);
        Self::summary_of(&inner)
    }

    fn summary_of(inner: &Inner) -> String {
        let mode = serde_json::to_value(inner.mode)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default();
        match inner.mode {
            Mode::Disabled => "disabled".into(),
            _ if inner.conn.as_ref().is_some_and(|c| c.inspector.is_some()) => {
                format!("available ({mode})")
            }
            _ => format!("unavailable ({mode})"),
        }
    }

    /// Marks the current fallback state as reported; true if it already was.
    fn mark_reported(&self, inner: &Inner) -> bool {
        let key = format!("{:?}|{:?}|{:?}", inner.mode, inner.app, inner.reason);
        let mut r = self.reported.lock().unwrap_or_else(|p| p.into_inner());
        if r.as_deref() == Some(key.as_str()) {
            return true;
        }
        *r = Some(key);
        false
    }

    /// The `flutter` block for start_session / launch_app / get_active_app:
    /// the full [`status`](Self::status) while the widget tree is available,
    /// or the first time a fallback (with its reason) is reported in this
    /// session; afterwards a compact object of the same shape (`available`,
    /// `mode`, `app`, plus `summary`, e.g. `"unavailable (release)"`) without
    /// the reason and capabilities, until the state changes.
    pub async fn report(&self) -> Value {
        let full = self.status().await;
        if full["available"] == json!(true) {
            return full;
        }
        let inner = self.inner.lock().await;
        if self.mark_reported(&inner) {
            json!({
                "available": false,
                "mode": inner.mode,
                "app": inner.app,
                "summary": Self::summary_of(&inner),
            })
        } else {
            full
        }
    }

    /// The fallback reason the first time it is reported in this session,
    /// afterwards the short summary (for wait_for_idle, finder fallbacks and
    /// tree notes).
    pub async fn note(&self) -> String {
        let mut inner = self.inner.lock().await;
        Self::check_alive(&mut inner);
        if self.mark_reported(&inner) {
            Self::summary_of(&inner)
        } else {
            inner
                .reason
                .clone()
                .unwrap_or_else(|| Self::summary_of(&inner))
        }
    }

    /// Fallback reason for error messages.
    pub async fn reason(&self) -> String {
        let mut inner = self.inner.lock().await;
        Self::check_alive(&mut inner);
        inner
            .reason
            .clone()
            .unwrap_or_else(|| "no Flutter VM service".into())
    }

    /// Reads the widget tree. Rects are resolved for the first
    /// `max_rect_nodes` compact nodes.
    pub async fn tree(&self) -> Result<String> {
        let mut inner = self.inner.lock().await;
        let conn = live(&mut inner)?;
        let mut nodes = fetch_nodes(conn).await?;
        let kept: Vec<usize> = tree::kept(&nodes)
            .into_iter()
            .take(self.cfg.max_rect_nodes)
            .collect();
        resolve_rects(conn, &mut nodes, &kept).await;
        let mut out = tree::render(&nodes);
        if let Some(n) = conn.rects_note() {
            out.push_str(&format!("\n(no rects: {n})"));
        }
        self.store(nodes, HashMap::new());
        Ok(out)
    }

    /// `flutter_key` / `flutter_type` / `flutter_text` against the live tree.
    pub async fn find(&self, by: FlutterBy, value: &str, limit: usize) -> Result<Value> {
        let mut inner = self.inner.lock().await;
        let conn = live(&mut inner)?;
        let mut nodes = fetch_nodes(conn).await?;
        let hits = tree::find(&nodes, by, value);
        let shown: Vec<usize> = hits.iter().copied().take(limit).collect();
        resolve_rects(conn, &mut nodes, &shown).await;
        let mut finders = HashMap::new();
        if hits.len() == 1 {
            finders.insert(hits[0], (by, value.to_string()));
        }
        let generation = self.store(nodes.clone(), finders);
        let elements: Vec<Value> = shown
            .iter()
            .map(|&i| {
                let mut e = serde_json::to_value(&nodes[i]).unwrap_or_default();
                e["id"] = json!(format!("{ID_PREFIX}{generation}:{i}"));
                e
            })
            .collect();
        let mut out = json!({"count": hits.len(), "elements": elements, "source": "flutter"});
        if let Some(n) = conn.rects_note() {
            out["rects_note"] = json!(n);
        }
        Ok(out)
    }

    fn store(&self, nodes: Vec<WidgetNode>, finders: HashMap<usize, (FlutterBy, String)>) -> u64 {
        let generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        *self.cache() = Cache {
            generation,
            nodes,
            finders,
        };
        generation
    }

    /// Resolves a `flutter:` element ID from the last read.
    pub fn widget(&self, id: &str) -> Result<Widget> {
        let stale = || {
            ToolError::app(code::STALE_ELEMENT, format!("stale Flutter element {id}"))
                .with_hint(STALE_HINT)
        };
        let (g, i) = id
            .strip_prefix(ID_PREFIX)
            .and_then(|r| r.split_once(':'))
            .and_then(|(g, i)| Some((g.parse::<u64>().ok()?, i.parse::<usize>().ok()?)))
            .ok_or_else(|| ToolError::invalid(format!("malformed Flutter element id {id}")))?;
        let cache = self.cache();
        if g != cache.generation {
            return Err(stale());
        }
        let node = cache.nodes.get(i).cloned().ok_or_else(stale)?;
        Ok(Widget {
            node,
            finder: cache.finders.get(&i).cloned(),
        })
    }

    /// Tier 2 tap by finder; `Ok(false)` when Tier 2 is off.
    pub async fn driver_tap(&self, finder: &(FlutterBy, String)) -> Result<bool> {
        let inner = self.inner.lock().await;
        let Some(c) = inner.conn.as_ref().filter(|c| c.driver) else {
            return Ok(false);
        };
        let mut p = tree::driver_finder(finder.0, &finder.1);
        p.insert("command".into(), json!("tap"));
        p.insert(
            "timeout".into(),
            json!(self.cfg.idle_timeout_ms.to_string()),
        );
        driver_call(c, p).await?;
        Ok(true)
    }

    /// Waits until no `Flutter.Frame` event arrived for `quiet` (Tier 2:
    /// after `waitUntilNoTransientCallbacks`). `None` when not connected.
    pub async fn wait_for_idle(&self, quiet: Duration, timeout: Duration) -> Result<Option<Value>> {
        let (mut rx, driver) = {
            let mut inner = self.inner.lock().await;
            Self::check_alive(&mut inner);
            let Some(c) = inner.conn.as_ref() else {
                return Ok(None);
            };
            let rx = c.vm.subscribe();
            if c.driver {
                let mut p = Map::new();
                p.insert("command".into(), json!("waitUntilNoTransientCallbacks"));
                p.insert("timeout".into(), json!(timeout.as_millis().to_string()));
                driver_call(c, p).await?;
            }
            (rx, c.driver)
        };
        let mut out = wait_frames(&mut rx, quiet, timeout).await?;
        out["source"] = json!(if driver {
            "flutter_frames+driver"
        } else {
            "flutter_frames"
        });
        Ok(Some(out))
    }

    /// Auto-wait before reads (config `auto_wait_for_idle`); never fails.
    pub async fn auto_wait(&self) {
        if !self.cfg.auto_wait_for_idle {
            return;
        }
        let q = Duration::from_millis(self.cfg.idle_quiet_ms);
        let t = Duration::from_millis(self.cfg.idle_timeout_ms);
        if let Err(e) = self.wait_for_idle(q, t).await {
            tracing::debug!(error = %e, "auto wait_for_idle failed");
        }
    }
}

fn live(inner: &mut Inner) -> Result<&Conn> {
    FlutterContext::check_alive(inner);
    let reason = inner.reason.clone();
    let c = inner.conn.as_ref().ok_or_else(|| {
        ToolError::app(
            code::UNSUPPORTED,
            format!(
                "no Flutter widget inspector: {}",
                reason.as_deref().unwrap_or("not connected")
            ),
        )
        .with_hint("Use the native tree and locators (id / text / accessibility_id) instead.")
    })?;
    if c.inspector.is_none() {
        return Err(ToolError::app(
            code::UNSUPPORTED,
            format!(
                "no Flutter widget inspector: {}",
                reason.as_deref().unwrap_or("profile build")
            ),
        )
        .with_hint("Use the native tree and locators (id / text / accessibility_id) instead."));
    }
    Ok(c)
}

struct Probe {
    isolate: String,
    mode: Mode,
    inspector: Option<&'static str>,
    driver: bool,
}

const TREE_EXTENSIONS: [&str; 3] = [
    "ext.flutter.inspector.getRootWidgetTree",
    "ext.flutter.inspector.getRootWidgetSummaryTreeWithPreviews",
    "ext.flutter.inspector.getRootWidgetSummaryTree",
];

/// Finds the Flutter UI isolate and what it offers. Service extensions are
/// registered during binding init, so a freshly started app is polled until
/// `deadline`.
async fn probe(vm: &VmService, deadline: Instant) -> Result<Probe> {
    loop {
        let v = vm.call("getVM", json!({})).await?;
        let mut best: Option<(bool, String, Vec<String>)> = None;
        for iso in v["isolates"].as_array().into_iter().flatten() {
            let Some(id) = iso["id"].as_str() else {
                continue;
            };
            let i = vm.call("getIsolate", json!({"isolateId": id})).await?;
            let exts: Vec<String> = i["extensionRPCs"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|e| e.as_str().map(str::to_string))
                .collect();
            if !exts.iter().any(|e| e.starts_with("ext.flutter.")) {
                continue;
            }
            let main = iso["name"].as_str() == Some("main");
            let has_tree = exts.iter().any(|e| TREE_EXTENSIONS.contains(&e.as_str()));
            let better = match &best {
                None => true,
                Some((bm, _, bx)) => {
                    let b_tree = bx.iter().any(|e| TREE_EXTENSIONS.contains(&e.as_str()));
                    (has_tree, main) > (b_tree, *bm)
                }
            };
            if better {
                best = Some((main, id.to_string(), exts));
            }
        }
        let ready = best
            .as_ref()
            .is_some_and(|(_, _, exts)| exts.iter().any(|e| TREE_EXTENSIONS.contains(&e.as_str())));
        if ready || Instant::now() >= deadline {
            let Some((_, isolate, exts)) = best else {
                return Ok(Probe {
                    isolate: String::new(),
                    mode: Mode::Unknown,
                    inspector: None,
                    driver: false,
                });
            };
            let inspector = TREE_EXTENSIONS
                .into_iter()
                .find(|t| exts.iter().any(|e| e == t));
            return Ok(Probe {
                isolate,
                mode: if inspector.is_some() {
                    Mode::Debug
                } else {
                    Mode::Profile
                },
                inspector,
                driver: exts.iter().any(|e| e == "ext.flutter.driver"),
            });
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn fetch_nodes(c: &Conn) -> Result<Vec<WidgetNode>> {
    let obj = |p: Value| match p {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    // Frees the previous read's inspector references.
    let _ =
        c.vm.extension(
            &c.isolate,
            "ext.flutter.inspector.disposeGroup",
            obj(json!({"objectGroup": GROUP})),
        )
        .await;
    let inspector = c.inspector.unwrap_or(TREE_EXTENSIONS[2]);
    let params = match inspector {
        "ext.flutter.inspector.getRootWidgetTree" => json!({
            "groupName": GROUP, "isSummaryTree": "true", "withPreviews": "true", "fullDetails": "false"
        }),
        "ext.flutter.inspector.getRootWidgetSummaryTreeWithPreviews" => {
            json!({"groupName": GROUP})
        }
        _ => json!({"objectGroup": GROUP}),
    };
    let v = c.vm.extension(&c.isolate, inspector, obj(params)).await?;
    let root = &v["result"];
    if !root.is_object() {
        return Err(ToolError::app(
            code::FLUTTER_ERROR,
            "the widget tree is not ready yet (no root widget)",
        )
        .with_hint("Wait for the first frame (wait_for_idle) and read again."));
    }
    let nodes = tree::parse(root);
    vm::drop_deep(v);
    Ok(nodes)
}

async fn driver_call(c: &Conn, params: Map<String, Value>) -> Result<Value> {
    let v =
        c.vm.extension(&c.isolate, "ext.flutter.driver", params)
            .await?;
    if v["isError"] == json!(true) {
        return Err(ToolError::app(
            code::FLUTTER_ERROR,
            format!("ext.flutter.driver: {}", v["response"]),
        ));
    }
    Ok(v["response"].clone())
}

/// Waits for `quiet` without a frame event, up to `timeout`.
pub async fn wait_frames(
    rx: &mut tokio::sync::broadcast::Receiver<StreamEvent>,
    quiet: Duration,
    timeout: Duration,
) -> Result<Value> {
    let start = Instant::now();
    let deadline = start + timeout;
    let mut last = start;
    let mut frames = 0u64;
    loop {
        let now = Instant::now();
        let settle_at = last + quiet;
        if now >= settle_at {
            return Ok(
                json!({"idle": true, "frames": frames, "waited_ms": start.elapsed().as_millis() as u64}),
            );
        }
        if now >= deadline {
            return Ok(json!({
                "idle": false, "frames": frames, "waited_ms": start.elapsed().as_millis() as u64,
                "note": "frames kept coming until the timeout (animation running?)",
            }));
        }
        let until = settle_at.min(deadline);
        match tokio::time::timeout(until - now, rx.recv()).await {
            Err(_) => continue,
            Ok(Ok(ev)) if ev.is_frame() => {
                frames += 1;
                last = Instant::now();
            }
            Ok(Ok(_)) => {}
            Ok(Err(RecvError::Lagged(n))) => {
                frames += n;
                last = Instant::now();
            }
            Ok(Err(RecvError::Closed)) => {
                return Err(vm::lost(
                    "the Dart VM service connection closed while waiting",
                ));
            }
        }
    }
}

// ---- global rects ---------------------------------------------------------
//
// The inspector tree has no positions. For each widget we resolve its render
// object through the VM service and ask it for its transform to the root:
//   toObject(inspectorId) → Element; findRenderObject(); getTransformTo(null)
// plus the box size. All calls are public methods except two reads of the
// inspector's own bookkeeping (`WidgetInspectorService._instance` and its
// `_idToReferenceData` map, which turns inspector ids into VM objects).

fn field<'a>(obj: &'a Value, name: &str) -> Option<&'a Value> {
    obj["fields"].as_array()?.iter().find_map(|f| {
        let n = f["decl"]["name"].as_str().or_else(|| f["name"].as_str());
        (n == Some(name)).then_some(&f["value"])
    })
}

fn obj_id(v: &Value) -> Option<&str> {
    if v["kind"] == "Null" || v["type"] == "Sentinel" || v["type"] == "@Error" {
        return None;
    }
    v["id"].as_str()
}

impl Conn {
    async fn get(&self, id: &str, extra: Value) -> Result<Value> {
        let mut p = json!({"isolateId": self.isolate, "objectId": id});
        if let Value::Object(m) = extra {
            p.as_object_mut().expect("object").extend(m);
        }
        self.vm.call("getObject", p).await
    }

    async fn invoke(&self, target: &str, selector: &str, args: &[&str]) -> Result<Value> {
        self.vm
            .call(
                "invoke",
                json!({"isolateId": self.isolate, "targetId": target, "selector": selector,
                       "argumentIds": args, "disableBreakpoints": true}),
            )
            .await
    }

    /// VM id of the `WidgetInspectorService._instance` static field.
    async fn inspector_field(&self) -> Result<Option<String>> {
        let iso = self
            .vm
            .call("getIsolate", json!({"isolateId": self.isolate}))
            .await?;
        let Some(lib) = iso["libraries"].as_array().into_iter().flatten().find(|l| {
            l["uri"].as_str() == Some("package:flutter/src/widgets/widget_inspector.dart")
        }) else {
            return Ok(None);
        };
        let lib = self
            .get(lib["id"].as_str().unwrap_or_default(), json!({}))
            .await?;
        let Some(class) = lib["classes"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|c| c["name"] == "WidgetInspectorService")
        else {
            return Ok(None);
        };
        let class = self
            .get(class["id"].as_str().unwrap_or_default(), json!({}))
            .await?;
        Ok(class["fields"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|f| f["name"] == "_instance")
            .and_then(|f| f["id"].as_str().map(str::to_string)))
    }

    /// The inspector service instance and inspector-id → VM string id map.
    async fn rect_session(
        &self,
        field_id: &str,
    ) -> Result<Option<(String, HashMap<String, String>)>> {
        let f = self.get(field_id, json!({})).await?;
        let Some(svc) = obj_id(&f["staticValue"]).map(str::to_string) else {
            return Ok(None);
        };
        let s = self.get(&svc, json!({})).await?;
        let Some(map) = field(&s, "_idToReferenceData").and_then(obj_id) else {
            return Ok(None);
        };
        let m = self.get(map, json!({"count": 1_000_000})).await?;
        let keys = m["associations"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|a| {
                Some((
                    a["key"]["valueAsString"].as_str()?.to_string(),
                    a["key"]["id"].as_str()?.to_string(),
                ))
            })
            .collect();
        Ok(Some((svc, keys)))
    }

    /// Global logical rect of the element behind an inspector string id.
    async fn rect_of(&self, svc: &str, key_id: &str) -> Result<Option<[f64; 4]>> {
        let el = self.invoke(svc, "toObject", &[key_id]).await?;
        let Some(el) = obj_id(&el) else {
            return Ok(None);
        };
        let ro = self.invoke(el, "findRenderObject", &[]).await?;
        let Some(ro) = obj_id(&ro).map(str::to_string) else {
            return Ok(None);
        };
        let (m, r) = tokio::join!(
            self.invoke(&ro, "getTransformTo", &["objects/null"]),
            self.get(&ro, json!({}))
        );
        let (m, r) = (m?, r?);
        let (Some(m), Some(size)) = (obj_id(&m), field(&r, "_size").and_then(obj_id)) else {
            return Ok(None);
        };
        let (mo, so) = tokio::join!(self.get(m, json!({})), self.get(size, json!({})));
        let (mo, so) = (mo?, so?);
        let Some(storage) = field(&mo, "_m4storage").and_then(obj_id) else {
            return Ok(None);
        };
        let st = self.get(storage, json!({})).await?;
        let Some(bytes) = st["bytes"]
            .as_str()
            .and_then(|b| base64::engine::general_purpose::STANDARD.decode(b).ok())
            .filter(|b| b.len() >= 128)
        else {
            return Ok(None);
        };
        let mut matrix = [0.0; 16];
        for (i, c) in bytes.as_chunks::<8>().0.iter().take(16).enumerate() {
            matrix[i] = f64::from_le_bytes(*c);
        }
        let num = |n: &str| {
            field(&so, n)
                .and_then(|v| v["valueAsString"].as_str())
                .and_then(|s| s.parse::<f64>().ok())
        };
        let (Some(w), Some(h)) = (num("_dx"), num("_dy")) else {
            return Ok(None);
        };
        Ok(Some(tree::transform_rect(&matrix, w, h)))
    }
}

/// Fills `rect` for `which` nodes (best effort: a widget whose render object
/// is not a box, or that went away, keeps `None`). When the lookup itself
/// is broken (private Flutter internals changed), the reason is recorded in
/// `rects_note` for `capabilities` and the tree / find output.
async fn resolve_rects(c: &Conn, nodes: &mut [WidgetNode], which: &[usize]) {
    if which.is_empty() {
        return;
    }
    let note = resolve_rects_inner(c, nodes, which).await.err();
    if let Some(n) = &note {
        tracing::debug!(reason = %n, "no Flutter widget rects");
    }
    *c.rects_note.lock().unwrap_or_else(|p| p.into_inner()) = note;
}

const RECTS_BROKEN: &str =
    "this Flutter version's widget inspector internals are not the expected ones";

async fn resolve_rects_inner(
    c: &Conn,
    nodes: &mut [WidgetNode],
    which: &[usize],
) -> std::result::Result<(), String> {
    let cached = c
        .inspector_field
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    let field = match cached {
        Some(f) => f,
        None => match c.inspector_field().await {
            Ok(Some(f)) => {
                *c.inspector_field.lock().unwrap_or_else(|p| p.into_inner()) = Some(f.clone());
                f
            }
            Ok(None) => {
                return Err(format!(
                    "WidgetInspectorService._instance not found ({RECTS_BROKEN}); taps need native locators"
                ));
            }
            Err(e) => return Err(format!("widget inspector lookup failed: {}", e.message)),
        },
    };
    let (svc, keys) = match c.rect_session(&field).await {
        Ok(Some(s)) => s,
        Ok(None) => {
            return Err(format!(
                "WidgetInspectorService._idToReferenceData not readable ({RECTS_BROKEN}); taps need native locators"
            ));
        }
        Err(e) => return Err(format!("widget inspector lookup failed: {}", e.message)),
    };
    let jobs: Vec<(usize, String)> = which
        .iter()
        .filter_map(|&i| {
            let k = keys.get(nodes[i].value_id.as_deref()?)?;
            Some((i, k.clone()))
        })
        .collect();
    if jobs.is_empty() && which.len() >= 3 {
        return Err(format!(
            "inspector ids do not map to VM objects ({RECTS_BROKEN}); taps need native locators"
        ));
    }
    let results: Vec<(usize, Option<[f64; 4]>)> = futures_util::stream::iter(jobs)
        .map(|(i, k)| {
            let svc = svc.clone();
            async move { (i, c.rect_of(&svc, &k).await.ok().flatten()) }
        })
        .buffer_unordered(RECT_CONCURRENCY)
        .collect()
        .await;
    let total = results.len();
    let mut found = 0;
    for (i, r) in results {
        found += usize::from(r.is_some());
        nodes[i].rect = r.map(|r| tree::to_device(r, c.scale));
    }
    // A few misses are normal (slivers, widgets that went away); none at all
    // over many widgets means the render object fields moved.
    if total >= 3 && found == 0 {
        return Err(format!(
            "no widget rect could be read (RenderBox._size / Matrix4._m4storage: {RECTS_BROKEN}); \
             taps need native locators"
        ));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::vm::mock::{Handler, MockVm};
    use super::*;
    use std::sync::Arc;

    fn cfg() -> FlutterConfig {
        FlutterConfig {
            discovery_timeout_ms: 300,
            rpc_timeout_ms: 2000,
            ..Default::default()
        }
    }

    fn matrix_b64(tx: f64, ty: f64) -> String {
        let mut m = [0.0f64; 16];
        m[0] = 1.0;
        m[5] = 1.0;
        m[10] = 1.0;
        m[15] = 1.0;
        m[12] = tx;
        m[13] = ty;
        let bytes: Vec<u8> = m.iter().flat_map(|v| v.to_le_bytes()).collect();
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    /// A debug-build VM service: one main isolate with inspector extensions,
    /// the sample tree, and render objects for the button and counter.
    pub fn debug_app(extra_ext: &'static [&'static str]) -> Handler {
        Arc::new(move |m, p| {
            let s = |v: &str| json!({"type": "@Instance", "kind": "String", "id": format!("str/{v}"), "valueAsString": v});
            let inst = |id: &str| json!({"type": "@Instance", "kind": "PlainInstance", "id": id});
            let num = |v: f64| json!({"type": "@Instance", "kind": "Double", "valueAsString": v.to_string()});
            Ok(match m {
                "getVM" => json!({"isolates": [
                    {"id": "isolates/bg", "name": "background"},
                    {"id": "isolates/1", "name": "main"}]}),
                "getIsolate" if p["isolateId"] == "isolates/bg" => {
                    json!({"extensionRPCs": ["ext.flutter.debugDumpApp"]})
                }
                "getIsolate" => {
                    let mut ext = vec![
                        "ext.flutter.debugDumpApp",
                        "ext.flutter.inspector.getRootWidgetTree",
                        "ext.flutter.inspector.disposeGroup",
                    ];
                    ext.extend_from_slice(extra_ext);
                    json!({"extensionRPCs": ext, "libraries": [
                        {"id": "libraries/wi", "uri": "package:flutter/src/widgets/widget_inspector.dart"}]})
                }
                "streamListen" | "ext.flutter.inspector.disposeGroup" => json!({"type": "Success"}),
                "ext.flutter.inspector.getRootWidgetTree" => {
                    assert_eq!(p["groupName"], GROUP);
                    assert_eq!(p["fullDetails"], "false");
                    json!({"result": tree::tests::sample_tree(), "type": "_extensionType"})
                }
                "ext.flutter.driver" => match p["command"].as_str() {
                    Some("waitUntilNoTransientCallbacks") | Some("tap") => {
                        json!({"isError": false, "response": null})
                    }
                    _ => json!({"isError": true, "response": "unknown"}),
                },
                "getObject" => match p["objectId"].as_str().unwrap() {
                    "libraries/wi" => {
                        json!({"classes": [{"id": "classes/wis", "name": "WidgetInspectorService"}]})
                    }
                    "classes/wis" => {
                        json!({"fields": [{"id": "classes/wis/fields/_instance", "name": "_instance"}]})
                    }
                    "classes/wis/fields/_instance" => json!({"staticValue": inst("objects/svc")}),
                    "objects/svc" => {
                        json!({"fields": [{"decl": {"name": "_idToReferenceData"}, "value": inst("objects/map")}]})
                    }
                    "objects/map" => json!({"associations": [
                        {"key": s("inspector-9"), "value": inst("objects/rd9")},
                        {"key": s("inspector-8"), "value": inst("objects/rd8")}]}),
                    "objects/ro-inspector-9" => {
                        json!({"fields": [{"decl": {"name": "_size"}, "value": inst("objects/size9")}]})
                    }
                    "objects/ro-inspector-8" => {
                        json!({"fields": [{"decl": {"name": "_size"}, "value": inst("objects/size8")}]})
                    }
                    "objects/size9" => {
                        json!({"fields": [{"decl": {"name": "_dx"}, "value": num(117.0)}, {"decl": {"name": "_dy"}, "value": num(48.0)}]})
                    }
                    "objects/size8" => {
                        json!({"fields": [{"decl": {"name": "_dx"}, "value": num(80.0)}, {"decl": {"name": "_dy"}, "value": num(20.0)}]})
                    }
                    "objects/m-inspector-9" => {
                        json!({"fields": [{"decl": {"name": "_m4storage"}, "value": inst("objects/st9")}]})
                    }
                    "objects/m-inspector-8" => {
                        json!({"fields": [{"decl": {"name": "_m4storage"}, "value": inst("objects/st8")}]})
                    }
                    "objects/st9" => {
                        json!({"kind": "Float64List", "bytes": matrix_b64(142.0, 186.0)})
                    }
                    "objects/st8" => {
                        json!({"kind": "Float64List", "bytes": matrix_b64(24.0, 120.0)})
                    }
                    other => panic!("unexpected getObject {other}"),
                },
                "invoke" => {
                    let t = p["targetId"].as_str().unwrap();
                    match p["selector"].as_str().unwrap() {
                        "toObject" => {
                            let k = p["argumentIds"][0]
                                .as_str()
                                .unwrap()
                                .trim_start_matches("str/");
                            inst(&format!("objects/el-{k}"))
                        }
                        "findRenderObject" => inst(&t.replace("objects/el-", "objects/ro-")),
                        "getTransformTo" => {
                            assert_eq!(p["argumentIds"][0], "objects/null");
                            inst(&t.replace("objects/ro-", "objects/m-"))
                        }
                        other => panic!("unexpected invoke {other}"),
                    }
                }
                other => panic!("unexpected {other}"),
            })
        })
    }

    async fn attached(vm: &MockVm, cfg: FlutterConfig, scale: f64) -> FlutterContext {
        let f = FlutterContext::new(cfg);
        f.attach(
            Some("dev.aat.sample".into()),
            &vm.url(),
            "127.0.0.1:1".into(),
            Forward::None,
            scale,
        )
        .await
        .map_err(|_| "attach failed")
        .unwrap();
        f
    }

    #[tokio::test]
    async fn debug_build_tree_rects_and_finders() {
        let vm = MockVm::start(debug_app(&[])).await;
        let f = attached(&vm, cfg(), 2.0).await;
        let s = f.status().await;
        assert_eq!(s["available"], true);
        assert_eq!(s["mode"], "debug");
        assert_eq!(s["isolate"], "isolates/1", "main isolate preferred");
        assert_eq!(s["capabilities"]["finders"][0], "flutter_key");
        assert_eq!(s["capabilities"]["driver_extension"], false);
        assert!(s["capabilities"].get("reason").is_none());

        let t = f.tree().await.unwrap();
        // Rects are global, scaled by the device pixel ratio.
        assert!(
            t.contains("ElevatedButton key=increment [284,372 234x96]"),
            "{t}"
        );
        assert!(
            t.contains("Text key=counter \"Count: 0\" [48,240 160x40]"),
            "{t}"
        );
        // No VM object for this one: listed without a rect.
        assert!(t.contains("    ListTile key=3\n"), "{t}");

        let r = f.find(FlutterBy::Key, "increment", 20).await.unwrap();
        assert_eq!(r["count"], 1);
        let e = &r["elements"][0];
        assert_eq!(e["type"], "ElevatedButton");
        assert_eq!(e["rect"], json!([284, 372, 234, 96]));
        let w = f.widget(e["id"].as_str().unwrap()).unwrap();
        assert_eq!(w.center().unwrap(), (401.0, 420.0));
        assert_eq!(w.finder, Some((FlutterBy::Key, "increment".into())));

        let r = f.find(FlutterBy::Type, "Text", 2).await.unwrap();
        assert_eq!(r["count"], 4);
        assert_eq!(r["elements"].as_array().unwrap().len(), 2);
        let t = f.find(FlutterBy::Text, "Count: 0", 5).await.unwrap();
        assert_eq!(t["elements"][0]["key"], "counter");
        // Old IDs go stale after another read.
        let err = f.widget(e["id"].as_str().unwrap()).unwrap_err();
        assert_eq!(err.code, code::STALE_ELEMENT);
        assert!(f.find(FlutterBy::Key, "missing", 5).await.unwrap()["count"] == 0);
        // Tier 2 is off: no driver tap.
        assert!(
            !f.driver_tap(&(FlutterBy::Key, "increment".into()))
                .await
                .unwrap()
        );
        assert_eq!(vm.called("ext.flutter.driver"), 0);
    }

    #[tokio::test]
    async fn idle_detection_from_frame_events() {
        let vm = Arc::new(MockVm::start(debug_app(&[])).await);
        let f = attached(&vm, cfg(), 1.0).await;
        // Already idle: returns after the quiet period.
        let r = f
            .wait_for_idle(Duration::from_millis(100), Duration::from_secs(2))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (r["idle"].clone(), r["frames"].clone()),
            (json!(true), json!(0))
        );
        assert_eq!(r["source"], "flutter_frames");

        // Frames for ~300 ms, then quiet: idle after the last frame.
        let pusher = vm.clone();
        let h = tokio::spawn(async move {
            for n in 0..6 {
                pusher.frame(n);
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
        let r = f
            .wait_for_idle(Duration::from_millis(150), Duration::from_secs(3))
            .await
            .unwrap()
            .unwrap();
        h.await.unwrap();
        assert_eq!(r["idle"], true);
        assert!(r["frames"].as_u64().unwrap() >= 5, "{r}");
        assert!(r["waited_ms"].as_u64().unwrap() >= 300, "{r}");

        // Never-ending animation: not idle by the timeout.
        let pusher = vm.clone();
        let h = tokio::spawn(async move {
            for n in 0..20 {
                pusher.frame(n);
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        let r = f
            .wait_for_idle(Duration::from_millis(200), Duration::from_millis(250))
            .await
            .unwrap()
            .unwrap();
        h.abort();
        assert_eq!(r["idle"], false);
    }

    #[tokio::test]
    async fn tier2_driver_is_opt_in() {
        let vm = MockVm::start(debug_app(&["ext.flutter.driver"])).await;
        let off = attached(&vm, cfg(), 1.0).await;
        let s = off.status().await;
        assert_eq!(s["capabilities"]["driver_extension"], false);
        assert!(
            s["capabilities"]["driver_extension_note"]
                .as_str()
                .unwrap()
                .contains("is off")
        );
        let on = attached(
            &vm,
            FlutterConfig {
                driver_extension: true,
                ..cfg()
            },
            1.0,
        )
        .await;
        assert_eq!(on.status().await["capabilities"]["driver_extension"], true);
        assert!(
            on.driver_tap(&(FlutterBy::Key, "increment".into()))
                .await
                .unwrap()
        );
        let r = on
            .wait_for_idle(Duration::from_millis(50), Duration::from_secs(1))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r["source"], "flutter_frames+driver");
        assert_eq!(vm.called("ext.flutter.driver"), 2);
    }

    #[tokio::test]
    async fn profile_build_falls_back_with_reason() {
        let vm = MockVm::start(Arc::new(|m, _| {
            Ok(match m {
                "getVM" => json!({"isolates": [{"id": "isolates/1", "name": "main"}]}),
                "getIsolate" => json!({"extensionRPCs": ["ext.flutter.debugDumpApp"]}),
                _ => json!({"type": "Success"}),
            })
        }))
        .await;
        let f = attached(&vm, cfg(), 1.0).await;
        let s = f.status().await;
        assert_eq!(s["available"], false);
        assert_eq!(s["mode"], "profile");
        assert_eq!(s["capabilities"]["fallback"], "native_semantics");
        assert_eq!(s["capabilities"]["frame_events"], true);
        assert!(
            s["capabilities"]["reason"]
                .as_str()
                .unwrap()
                .contains("debug-only")
        );
        let e = f.tree().await.unwrap_err();
        assert_eq!((e.is_transport(), e.code), (false, code::UNSUPPORTED));
        // Frame-based idle still works.
        assert!(
            f.wait_for_idle(Duration::from_millis(20), Duration::from_secs(1))
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn fallback_reason_is_reported_once_per_state() {
        let f = FlutterContext::new(cfg());
        f.set_unavailable(
            Some("com.x".into()),
            Mode::Release,
            "com.x runs a Flutter engine but printed no Dart VM service URI: a release build",
        )
        .await;
        // First report: the full block with the reason.
        let first = f.report().await;
        assert!(
            first["capabilities"]["reason"]
                .as_str()
                .unwrap()
                .contains("release build"),
            "{first}"
        );
        // Afterwards: the short form, also for notes.
        let short = f.report().await;
        assert_eq!(
            short,
            json!({"available": false, "mode": "release", "app": "com.x",
                   "summary": "unavailable (release)"})
        );
        assert_eq!(f.note().await, "unavailable (release)");
        assert_eq!(f.summary().await, "unavailable (release)");
        // A new state (another app) is reported in full again, once.
        f.set_unavailable(Some("com.y".into()), Mode::NotFlutter, "no Flutter engine")
            .await;
        assert_eq!(f.note().await, "no Flutter engine");
        assert_eq!(f.report().await["summary"], "unavailable (not_flutter)");

        // An available widget tree is always reported in full.
        let vm = MockVm::start(debug_app(&[])).await;
        let f = attached(&vm, cfg(), 1.0).await;
        assert_eq!(f.report().await["available"], true);
        assert_eq!(f.report().await["available"], true);
        assert_eq!(f.summary().await, "available (debug)");
        let mut c = cfg();
        c.enabled = false;
        assert_eq!(FlutterContext::new(c).summary().await, "disabled");
    }

    #[tokio::test]
    async fn release_and_lost_connections_fall_back() {
        let f = FlutterContext::new(cfg());
        f.set_unavailable(
            Some("com.x".into()),
            Mode::Release,
            "no Dart VM service URI in the log",
        )
        .await;
        let s = f.status().await;
        assert_eq!(
            (s["available"].clone(), s["mode"].clone()),
            (json!(false), json!("release"))
        );
        assert_eq!(s["capabilities"]["wait_for_idle"], "native_tree_settle");
        assert!(
            f.wait_for_idle(Duration::ZERO, Duration::ZERO)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(f.tree().await.unwrap_err().code, code::UNSUPPORTED);

        let vm = MockVm::start(debug_app(&[])).await;
        let f = attached(&vm, cfg(), 1.0).await;
        assert!(f.connected().await);
        vm.drop_connections();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!f.connected().await);
        assert!(f.lost().await);
        let s = f.status().await;
        assert_eq!(s["available"], false);
        assert!(
            s["capabilities"]["reason"]
                .as_str()
                .unwrap()
                .contains("lost")
        );

        // A URI that does not answer: attach fails silently, forward returned.
        let f = FlutterContext::new(cfg());
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let back = f
            .attach(
                None,
                &format!("ws://127.0.0.1:{port}/s3cr3t=/ws"),
                String::new(),
                Forward::Adb {
                    serial: "emu".into(),
                    host_port: 8300,
                },
                1.0,
            )
            .await
            .err()
            .unwrap();
        assert_eq!(back.host_port(), Some(8300));
        let s = f.status().await;
        assert!(
            s["capabilities"]["reason"]
                .as_str()
                .unwrap()
                .contains("could not use it")
        );
        // The token in the URL never reaches the reported reason.
        assert!(!s.to_string().contains("s3cr3t"), "{s}");
    }

    #[tokio::test]
    async fn renamed_flutter_internals_are_reported_not_hidden() {
        let app = debug_app(&[]);
        // A Flutter upgrade renamed the inspector's private id map.
        let vm = MockVm::start(Arc::new(move |m, p| {
            if m == "getObject" && p["objectId"] == "objects/svc" {
                return Ok(json!({"fields": [{"decl": {"name": "_idMap"}, "value": null}]}));
            }
            app(m, p)
        }))
        .await;
        let f = attached(&vm, cfg(), 1.0).await;
        assert_eq!(f.status().await["capabilities"]["rects"], true);
        let t = f.tree().await.unwrap();
        assert!(t.contains("ElevatedButton key=increment\n"), "{t}");
        assert!(t.contains("(no rects: "), "{t}");
        let s = f.status().await;
        assert_eq!(s["available"], true, "the tree and finders still work");
        assert_eq!(s["capabilities"]["rects"], false);
        assert!(
            s["capabilities"]["rects_note"]
                .as_str()
                .unwrap()
                .contains("_idToReferenceData"),
            "{s}"
        );
        let r = f.find(FlutterBy::Key, "increment", 5).await.unwrap();
        assert!(r["rects_note"].is_string(), "{r}");
        let w = f.widget(r["elements"][0]["id"].as_str().unwrap()).unwrap();
        let e = w.center().unwrap_err();
        assert!(e.hint.unwrap_or_default().contains("rects_note"));
    }

    #[tokio::test]
    async fn hot_restart_marks_the_connection_lost() {
        use std::sync::atomic::AtomicBool;
        let restarted = Arc::new(AtomicBool::new(false));
        let app = debug_app(&[]);
        let r = restarted.clone();
        let vm = MockVm::start(Arc::new(move |m, p| {
            if r.load(Ordering::SeqCst) && m == "ext.flutter.inspector.getRootWidgetTree" {
                return Err(json!({"code": -32602, "message": "Invalid params",
                    "data": {"details": "invalid 'isolateId' parameter: isolates/1"}}));
            }
            app(m, p)
        }))
        .await;
        let f = attached(&vm, cfg(), 1.0).await;
        f.tree().await.unwrap();
        // The socket stays open across a hot restart; the isolate does not.
        restarted.store(true, Ordering::SeqCst);
        let e = f.tree().await.unwrap_err();
        assert_eq!((e.is_transport(), e.code), (true, code::VM_SERVICE_LOST));
        assert!(f.lost().await, "re-detected on the next get_active_app");
        assert!(!f.connected().await);
        let s = f.status().await;
        assert!(
            s["capabilities"]["reason"]
                .as_str()
                .unwrap()
                .contains("hot restart"),
            "{s}"
        );
    }

    #[test]
    fn disabled_in_config() {
        let f = FlutterContext::new(FlutterConfig {
            enabled: false,
            ..Default::default()
        });
        let s = futures_util::FutureExt::now_or_never(f.status()).unwrap();
        assert_eq!(s["mode"], "disabled");
        assert!(is_flutter_id("flutter:1:2") && !is_flutter_id("abc"));
        assert_eq!(
            f.widget("flutter:x").unwrap_err().code,
            code::INVALID_ARGUMENT
        );
    }
}
