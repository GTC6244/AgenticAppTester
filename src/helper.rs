//! HTTP client for the W3C / JSONWP API shared by UiAutomator2 server and
//! WebDriverAgent. Returns the response's `value` and classifies failures.

use std::time::Duration;

use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

use crate::error::{Result, ToolError, classify_jsonwp, classify_w3c, code};

/// W3C element reference key.
pub const W3C_ELEMENT_KEY: &str = "element-6066-11e4-a52e-4f735466cecf";

#[derive(Debug, Clone)]
pub struct HelperClient {
    base: String,
    http: reqwest::Client,
    probe: reqwest::Client,
}

impl HelperClient {
    /// `base` like `http://127.0.0.1:8200` (no trailing slash).
    pub fn new(base: impl Into<String>) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(90))
            .build()
            .expect("reqwest client");
        let probe = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(3))
            .build()
            .expect("reqwest client");
        Self {
            base: base.into().trim_end_matches('/').to_string(),
            http,
            probe,
        }
    }

    pub fn for_port(port: u16) -> Self {
        Self::new(format!("http://127.0.0.1:{port}"))
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    pub async fn get(&self, path: &str) -> Result<Value> {
        self.request(Method::GET, path, None).await
    }

    pub async fn post(&self, path: &str, body: Value) -> Result<Value> {
        self.request(Method::POST, path, Some(body)).await
    }

    pub async fn delete(&self, path: &str) -> Result<Value> {
        self.request(Method::DELETE, path, None).await
    }

    /// Quick readiness probe of `GET /status`; true if the helper answered 2xx.
    pub async fn is_ready(&self) -> bool {
        match self.probe.get(format!("{}/status", self.base)).send().await {
            Ok(r) => r.status().is_success(),
            Err(_) => false,
        }
    }

    /// Creates a session and returns `(session_id, capabilities)`.
    pub async fn create_session(&self, caps: Value) -> Result<(String, Value)> {
        let raw = self
            .raw(
                Method::POST,
                "/session",
                Some(json!({ "capabilities": caps, "desiredCapabilities": caps["alwaysMatch"] })),
            )
            .await?;
        let id = raw
            .get("sessionId")
            .and_then(Value::as_str)
            .or_else(|| raw["value"].get("sessionId").and_then(Value::as_str))
            .ok_or_else(|| {
                ToolError::transport(code::HELPER_PROTOCOL, format!("no sessionId in {raw}"))
            })?
            .to_string();
        Ok((id, raw["value"].clone()))
    }

    async fn request(&self, method: Method, path: &str, body: Option<Value>) -> Result<Value> {
        let raw = self.raw(method, path, body).await?;
        Ok(match raw {
            Value::Object(mut m) if m.contains_key("value") => {
                m.remove("value").unwrap_or_default()
            }
            other => other,
        })
    }

    async fn raw(&self, method: Method, path: &str, body: Option<Value>) -> Result<Value> {
        let url = format!("{}{}", self.base, path);
        tracing::debug!(%method, %url, "helper request");
        let mut req = self.http.request(method, &url);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| unreachable_error(&self.base, &e))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| unreachable_error(&self.base, &e))?;
        parse_response(status, &text)
    }
}

fn unreachable_error(base: &str, e: &reqwest::Error) -> ToolError {
    let what = if e.is_timeout() {
        "timed out"
    } else {
        "unreachable"
    };
    ToolError::transport(code::HELPER_UNREACHABLE, format!("helper at {base} {what}: {e}"))
        .with_hint(
            "The port forward dropped or the on-device helper crashed. Call end_session, then start_session to re-establish it.",
        )
}

/// Turns an HTTP status + body into the JSON payload or a classified error.
pub fn parse_response(status: StatusCode, text: &str) -> Result<Value> {
    let parsed: Option<Value> = serde_json::from_str(text).ok();
    if let Some(v) = &parsed {
        // W3C error shape: {"value": {"error": "...", "message": "..."}}
        if let Some(err) = v["value"].get("error").and_then(Value::as_str) {
            let msg = v["value"]["message"].as_str().unwrap_or("");
            return Err(classify_w3c(err, msg));
        }
        // JSONWP shape: {"status": 7, "value": {"message": ...}}
        if let Some(s) = v.get("status").and_then(Value::as_i64)
            && s != 0
        {
            let msg = v["value"]["message"]
                .as_str()
                .or_else(|| v["value"].as_str())
                .unwrap_or("");
            return Err(classify_jsonwp(s, msg));
        }
    }
    if status.is_success() {
        return parsed.ok_or_else(|| {
            ToolError::transport(
                code::HELPER_PROTOCOL,
                format!("helper returned non-JSON body: {}", truncate(text, 200)),
            )
        });
    }
    if status == StatusCode::NOT_FOUND || status == StatusCode::METHOD_NOT_ALLOWED {
        return Err(ToolError::transport(
            code::UNSUPPORTED_ROUTE,
            format!("helper returned HTTP {status}: {}", truncate(text, 200)),
        ));
    }
    // 5xx without a WebDriver error body: helper (or the proxy in front of it) died.
    Err(ToolError::transport(
        code::HELPER_PROTOCOL,
        format!("helper returned HTTP {status}: {}", truncate(text, 200)),
    )
    .with_hint("The helper may have crashed; restart the session."))
}

fn truncate(s: &str, n: usize) -> String {
    if s.len() <= n {
        s.to_string()
    } else {
        let mut end = n;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &s[..end])
    }
}

/// Extracts an element id from `{"ELEMENT": id}` / W3C element references.
pub fn element_id(v: &Value) -> Option<String> {
    v.get(W3C_ELEMENT_KEY)
        .or_else(|| v.get("ELEMENT"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorKind;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn parse_response_classifies() {
        let ok = parse_response(StatusCode::OK, r#"{"value": {"a": 1}}"#).unwrap();
        assert_eq!(ok["value"]["a"], 1);

        let e = parse_response(
            StatusCode::NOT_FOUND,
            r#"{"value":{"error":"no such element","message":"nope"}}"#,
        )
        .unwrap_err();
        assert_eq!((e.kind, e.code), (ErrorKind::App, code::NO_SUCH_ELEMENT));

        let e =
            parse_response(StatusCode::OK, r#"{"status":10,"value":{"message":"x"}}"#).unwrap_err();
        assert_eq!(e.code, code::STALE_ELEMENT);

        let e = parse_response(StatusCode::NOT_FOUND, "Cannot GET /x").unwrap_err();
        assert_eq!(
            (e.kind, e.code),
            (ErrorKind::Transport, code::UNSUPPORTED_ROUTE)
        );

        let e = parse_response(StatusCode::BAD_GATEWAY, "upstream died").unwrap_err();
        assert!(e.is_transport());

        let e = parse_response(StatusCode::OK, "<html>").unwrap_err();
        assert_eq!(e.code, code::HELPER_PROTOCOL);
    }

    #[test]
    fn element_ids_from_both_shapes() {
        assert_eq!(element_id(&json!({"ELEMENT": "a"})).as_deref(), Some("a"));
        assert_eq!(
            element_id(&json!({W3C_ELEMENT_KEY: "b"})).as_deref(),
            Some("b")
        );
        assert_eq!(element_id(&json!({})), None);
    }

    #[tokio::test]
    async fn unreachable_helper_is_a_transport_error() {
        // Bind then drop a listener to get a port nobody listens on.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let c = HelperClient::for_port(port);
        assert!(!c.is_ready().await);
        let e = c.get("/status").await.unwrap_err();
        assert_eq!(
            (e.kind, e.code),
            (ErrorKind::Transport, code::HELPER_UNREACHABLE)
        );
    }

    #[tokio::test]
    async fn create_session_reads_both_id_locations() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/session"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"value": {"sessionId": "S1", "capabilities": {}}})),
            )
            .mount(&server)
            .await;
        let c = HelperClient::new(server.uri());
        let (id, _) = c.create_session(json!({"alwaysMatch": {}})).await.unwrap();
        assert_eq!(id, "S1");
    }
}
