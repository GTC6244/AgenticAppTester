//! Minimal Dart VM Service Protocol client (JSON-RPC 2.0 over WebSocket).
//!
//! Requests are multiplexed by id; `streamNotify` events are broadcast to
//! subscribers. A dropped connection (hot restart, app killed, forward gone)
//! fails pending and later requests with a `transport` error.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

use crate::error::{Result, ToolError, code};

/// One `streamNotify` event.
#[derive(Debug, Clone)]
pub struct StreamEvent {
    pub stream: String,
    pub event: Value,
}

impl StreamEvent {
    /// `Flutter.Frame` on the Extension stream (posted once per frame in
    /// debug and profile builds).
    pub fn is_frame(&self) -> bool {
        self.event.get("extensionKind").and_then(Value::as_str) == Some("Flutter.Frame")
    }
}

type Reply = std::result::Result<Value, Value>;
type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Reply>>>>;

pub struct VmService {
    out: mpsc::UnboundedSender<Message>,
    pending: Pending,
    events: broadcast::Sender<StreamEvent>,
    next: AtomicU64,
    closed: Arc<AtomicBool>,
    /// A request found the isolate gone (hot restart) while the socket
    /// stayed open: the connection is useless and must be re-detected.
    isolate_gone: AtomicBool,
    timeout: Duration,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for VmService {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

pub fn lost(message: impl Into<String>) -> ToolError {
    ToolError::transport(code::VM_SERVICE_LOST, message).with_hint(
        "The Dart VM service connection is gone (hot restart, app killed or relaunched). \
         Call get_active_app or launch_app to reconnect; the native tools keep working.",
    )
}

fn lock(p: &Pending) -> std::sync::MutexGuard<'_, HashMap<u64, oneshot::Sender<Reply>>> {
    p.lock().unwrap_or_else(|e| e.into_inner())
}

impl VmService {
    /// Connects to `ws://127.0.0.1:<port>/<token>/ws`.
    pub async fn connect(url: &str, timeout: Duration) -> Result<Self> {
        // The path's first segment is the auth token: keep it out of errors.
        let token = url
            .strip_prefix("ws://")
            .and_then(|r| r.split('/').nth(1))
            .filter(|t| !t.is_empty() && *t != "ws");
        let unreachable = |m: String| {
            let m = match token {
                Some(t) => m.replace(t, "<token>"),
                None => m,
            };
            ToolError::transport(code::VM_SERVICE_UNREACHABLE, m)
                .with_hint("Check the VM service forward; relaunch the app to get a fresh URI.")
        };
        let (ws, _) = tokio::time::timeout(timeout, tokio_tungstenite::connect_async(url))
            .await
            .map_err(|_| {
                unreachable(format!(
                    "timed out connecting to the Dart VM service after {timeout:?}"
                ))
            })?
            .map_err(|e| unreachable(format!("connecting to the Dart VM service: {e}")))?;
        let (mut sink, mut stream) = ws.split();
        let (out, mut rx) = mpsc::unbounded_channel::<Message>();
        let writer = tokio::spawn(async move {
            while let Some(m) = rx.recv().await {
                if sink.send(m).await.is_err() {
                    break;
                }
            }
        });
        let pending: Pending = Arc::default();
        let closed = Arc::new(AtomicBool::new(false));
        let (events, _) = broadcast::channel(1024);
        let reader = {
            let (pending, closed, events) = (pending.clone(), closed.clone(), events.clone());
            tokio::spawn(async move {
                while let Some(Ok(msg)) = stream.next().await {
                    let text = match msg {
                        Message::Text(t) => t.to_string(),
                        Message::Close(_) => break,
                        _ => continue,
                    };
                    let Some(mut v) = parse_deep(&text) else {
                        continue;
                    };
                    if v.get("method").and_then(Value::as_str) == Some("streamNotify") {
                        let p = &v["params"];
                        let _ = events.send(StreamEvent {
                            stream: p["streamId"].as_str().unwrap_or_default().to_string(),
                            event: p["event"].clone(),
                        });
                        continue;
                    }
                    let id = match v.get("id") {
                        Some(Value::String(s)) => s.parse().ok(),
                        Some(Value::Number(n)) => n.as_u64(),
                        _ => None,
                    };
                    if let Some(tx) = id.and_then(|id| lock(&pending).remove(&id)) {
                        let m = v.as_object_mut();
                        let r = match m.and_then(|m| {
                            m.remove("error")
                                .map(Err)
                                .or_else(|| m.remove("result").map(Ok))
                        }) {
                            Some(r) => r,
                            None => Ok(Value::Null),
                        };
                        if let Err(Ok(late)) = tx.send(r) {
                            drop_deep(late);
                        }
                    } else {
                        drop_deep(v);
                    }
                }
                closed.store(true, Ordering::SeqCst);
                // Dropping the senders fails every pending request.
                lock(&pending).clear();
            })
        };
        Ok(Self {
            out,
            pending,
            events,
            next: AtomicU64::new(1),
            closed,
            isolate_gone: AtomicBool::new(false),
            timeout,
            tasks: vec![reader, writer],
        })
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Closed, or the isolate it was attached to is gone (hot restart).
    pub fn is_stale(&self) -> bool {
        self.is_closed() || self.isolate_gone.load(Ordering::SeqCst)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<StreamEvent> {
        self.events.subscribe()
    }

    /// Sends a request and waits for its result.
    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        if self.is_closed() {
            return Err(lost("the Dart VM service connection is closed"));
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        lock(&self.pending).insert(id, tx);
        let msg =
            json!({"jsonrpc": "2.0", "id": id.to_string(), "method": method, "params": params});
        if self.out.send(Message::text(msg.to_string())).is_err() || self.is_closed() {
            lock(&self.pending).remove(&id);
            return Err(lost("the Dart VM service connection is closed"));
        }
        match tokio::time::timeout(self.timeout, rx).await {
            Err(_) => {
                lock(&self.pending).remove(&id);
                Err(lost(format!(
                    "Dart VM service request {method} timed out after {:?}",
                    self.timeout
                )))
            }
            Ok(Err(_)) => Err(lost(format!(
                "the Dart VM service connection closed during {method}"
            ))),
            Ok(Ok(Ok(v))) => {
                if v.get("type").and_then(Value::as_str) == Some("Sentinel")
                    && method == "getIsolate"
                {
                    self.isolate_gone.store(true, Ordering::SeqCst);
                    return Err(lost("the Flutter isolate is gone (hot restart?)"));
                }
                Ok(v)
            }
            Ok(Ok(Err(e))) => {
                if isolate_vanished(&e) {
                    self.isolate_gone.store(true, Ordering::SeqCst);
                }
                Err(rpc_error(method, &e))
            }
        }
    }

    /// Calls a service extension on an isolate; returns the extension's
    /// own JSON (`ext.flutter.*` replies are `{"result": …, "type": …}`).
    pub async fn extension(
        &self,
        isolate: &str,
        method: &str,
        mut params: serde_json::Map<String, Value>,
    ) -> Result<Value> {
        params.insert("isolateId".into(), json!(isolate));
        self.call(method, Value::Object(params)).await
    }
}

/// Parses a reply without serde_json's 128-level recursion limit: widget
/// trees nest far deeper. The stack grows on demand while parsing.
fn parse_deep(text: &str) -> Option<Value> {
    use serde::Deserialize;
    let mut de = serde_json::Deserializer::from_str(text);
    de.disable_recursion_limit();
    Value::deserialize(serde_stacker::Deserializer::new(&mut de)).ok()
}

/// Drops a (possibly very deep) value without recursing.
pub fn drop_deep(v: Value) {
    let mut stack = vec![v];
    while let Some(v) = stack.pop() {
        match v {
            Value::Array(a) => stack.extend(a),
            Value::Object(m) => stack.extend(m.into_iter().map(|(_, v)| v)),
            _ => {}
        }
    }
}

/// Maps a JSON-RPC error. A request against a vanished isolate is a lost
/// connection (transport); anything else is the app refusing (app).
/// The request named an isolate that no longer exists.
fn isolate_vanished(e: &Value) -> bool {
    e["data"]["details"]
        .as_str()
        .is_some_and(|d| d.contains("isolateId"))
}

fn rpc_error(method: &str, e: &Value) -> ToolError {
    let msg = e["message"].as_str().unwrap_or("error");
    let details = e["data"]["details"].as_str().unwrap_or_default();
    let text = if details.is_empty() {
        format!("{method}: {msg}")
    } else {
        format!("{method}: {msg}: {details}")
    };
    if details.contains("isolateId") || e["code"] == json!(105) {
        return lost(text);
    }
    ToolError::app(code::FLUTTER_ERROR, text)
}

#[cfg(test)]
pub(crate) mod mock {
    //! In-process fake VM service: a WebSocket server that answers JSON-RPC
    //! with a handler and can push stream events.

    use super::*;
    use tokio::net::TcpListener;

    pub type Handler = Arc<dyn Fn(&str, &Value) -> Reply + Send + Sync>;

    pub struct MockVm {
        pub port: u16,
        push: broadcast::Sender<Option<Value>>,
        pub calls: Arc<Mutex<Vec<(String, Value)>>>,
    }

    impl MockVm {
        pub async fn start(handler: Handler) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let (push, _) = broadcast::channel::<Option<Value>>(256);
            let calls: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
            let (push2, calls2) = (push.clone(), calls.clone());
            tokio::spawn(async move {
                while let Ok((tcp, _)) = listener.accept().await {
                    let (handler, mut events, calls) =
                        (handler.clone(), push2.subscribe(), calls2.clone());
                    tokio::spawn(async move {
                        let Ok(ws) = tokio_tungstenite::accept_async(tcp).await else {
                            return;
                        };
                        let (mut sink, mut stream) = ws.split();
                        loop {
                            tokio::select! {
                                m = stream.next() => {
                                    let Some(Ok(Message::Text(t))) = m else { break };
                                    let v: Value = serde_json::from_str(&t).unwrap();
                                    let method = v["method"].as_str().unwrap().to_string();
                                    calls.lock().unwrap().push((method.clone(), v["params"].clone()));
                                    let reply = match handler(&method, &v["params"]) {
                                        Ok(r) => json!({"jsonrpc": "2.0", "id": v["id"], "result": r}),
                                        Err(e) => json!({"jsonrpc": "2.0", "id": v["id"], "error": e}),
                                    };
                                    if sink.send(Message::text(reply.to_string())).await.is_err() { break }
                                }
                                ev = events.recv() => match ev {
                                    Ok(Some(e)) => { let _ = sink.send(Message::text(e.to_string())).await; }
                                    _ => { let _ = sink.close().await; break }
                                }
                            }
                        }
                    });
                }
            });
            Self { port, push, calls }
        }

        pub fn url(&self) -> String {
            format!("ws://127.0.0.1:{}/tok=/ws", self.port)
        }

        /// Pushes a `Flutter.Frame` event on the Extension stream.
        pub fn frame(&self, n: u64) {
            let _ = self.push.send(Some(json!({
                "jsonrpc": "2.0", "method": "streamNotify",
                "params": {"streamId": "Extension", "event": {
                    "kind": "Extension", "extensionKind": "Flutter.Frame",
                    "extensionData": {"number": n}}}
            })));
        }

        /// Closes every connection (like a hot restart / app kill).
        pub fn drop_connections(&self) {
            let _ = self.push.send(None);
        }

        pub fn called(&self, method: &str) -> usize {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(m, _)| m == method)
                .count()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::mock::MockVm;
    use super::*;

    #[tokio::test]
    async fn requests_events_and_errors() {
        let vm = MockVm::start(Arc::new(|m, p| match m {
            "getVersion" => Ok(json!({"major": 4})),
            "ext.flutter.boom" => Err(json!({"code": -32000, "message": "Server error", "data": {"details": "kaboom"}})),
            "getIsolate" => Err(json!({"code": -32602, "message": "Invalid params", "data": {"details": "getIsolate: invalid 'isolateId' parameter: isolates/1"}})),
            _ => Ok(json!({"echo": p})),
        }))
        .await;
        let c = VmService::connect(&vm.url(), Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(c.call("getVersion", json!({})).await.unwrap()["major"], 4);
        // Concurrent requests are matched by id.
        let (a, b) = tokio::join!(c.call("x", json!({"n": 1})), c.call("y", json!({"n": 2})));
        assert_eq!(a.unwrap()["echo"]["n"], 1);
        assert_eq!(b.unwrap()["echo"]["n"], 2);
        let e = c
            .extension("isolates/1", "ext.flutter.boom", Default::default())
            .await
            .unwrap_err();
        assert_eq!((e.is_transport(), e.code), (false, code::FLUTTER_ERROR));
        assert!(e.message.contains("kaboom"));
        assert!(!c.is_stale());
        let e = c.call("getIsolate", json!({})).await.unwrap_err();
        assert_eq!(e.code, code::VM_SERVICE_LOST);
        // Socket still open, but the isolate is gone: stale.
        assert!(!c.is_closed() && c.is_stale());

        let mut rx = c.subscribe();
        vm.frame(7);
        let ev = rx.recv().await.unwrap();
        assert!(ev.is_frame());
        assert_eq!(ev.stream, "Extension");

        // Losing the connection is a transport error.
        vm.drop_connections();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(c.is_closed());
        let e = c.call("getVersion", json!({})).await.unwrap_err();
        assert!(e.is_transport());
        assert_eq!(e.code, code::VM_SERVICE_LOST);
    }

    #[test]
    fn deeply_nested_replies_parse() {
        // Real element trees nest far beyond serde_json's default limit.
        let depth = 2000;
        let text = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":\"1\",\"result\":{}{{\"leaf\":true}}{}}}",
            "{\"children\":[".repeat(depth),
            "]}".repeat(depth)
        );
        // Parsing and dropping on a default-sized (2 MiB) thread stack.
        let ok = std::thread::spawn(move || {
            let v = parse_deep(&text).unwrap();
            let r = &v["result"];
            let ok = r["children"][0]["children"].is_array();
            drop_deep(v);
            ok
        })
        .join()
        .unwrap();
        assert!(ok);
    }

    #[tokio::test]
    async fn unreachable_service_is_transport() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let e = VmService::connect(
            &format!("ws://127.0.0.1:{port}/x=/ws"),
            Duration::from_secs(1),
        )
        .await
        .err()
        .unwrap();
        assert_eq!(
            (e.is_transport(), e.code),
            (true, code::VM_SERVICE_UNREACHABLE)
        );
    }
}
