//! Minimal pure-Rust Chrome DevTools Protocol (CDP) loopback client (no TLS).
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

use crate::local_http::{LocalHttpError, get_json, put_json, request_raw};

#[derive(Debug, Error)]
pub enum CdpError {
    #[error("non-loopback WebSocket URL is forbidden: {0}")]
    NonLoopbackWs(String),
    #[error("HTTP discovery error: {0}")]
    Http(#[from] LocalHttpError),
    #[error("WebSocket error: {0}")]
    Ws(#[from] tokio_tungstenite::tungstenite::Error),
    #[error("CDP connection closed")]
    Closed,
    #[error("CDP call '{method}' timed out after {timeout_ms} ms")]
    Timeout { method: String, timeout_ms: u64 },
    #[error("CDP protocol error: {0}")]
    Protocol(String),
    #[error("CDP JS exception: {0}")]
    JsException(String),
}

impl CdpError {
    pub(crate) fn is_connection_fault(&self) -> bool {
        matches!(self, Self::Closed | Self::Ws(_) | Self::Timeout { .. })
            || matches!(
                self,
                Self::Protocol(detail)
                    if detail.contains("Cannot find default execution context")
                        || detail.contains("Execution context was destroyed")
            )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CdpTarget {
    pub id: String,
    #[serde(rename = "type")]
    pub target_type: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub url: String,
    #[serde(rename = "webSocketDebuggerUrl")]
    pub web_socket_debugger_url: Option<String>,
}

pub async fn list_targets(cdp_port: u16, timeout: Duration) -> Result<Vec<CdpTarget>, CdpError> {
    Ok(get_json(cdp_port, "/json/list", timeout).await?)
}

pub fn open_tab(
    cdp_port: u16,
    url: &str,
    timeout: Duration,
) -> impl std::future::Future<Output = Result<CdpTarget, CdpError>> + Send + 'static {
    let path = format!("/json/new?{url}");
    async move {
        match put_json(cdp_port, &path, timeout).await {
            Ok(target) => Ok(target),
            Err(LocalHttpError::HttpStatus { status: 405, .. }) => {
                Ok(get_json(cdp_port, &path, timeout).await?)
            }
            Err(error) => Err(error.into()),
        }
    }
}

pub fn activate_tab(
    cdp_port: u16,
    target_id: &str,
    timeout: Duration,
) -> impl std::future::Future<Output = Result<(), CdpError>> + Send + 'static {
    let target_id = target_id.to_owned();
    async move {
        if target_id.is_empty() || target_id.contains(['/', '?', '#', ' ']) {
            return Err(CdpError::Protocol(format!(
                "invalid target_id: {target_id}"
            )));
        }
        let resp = request_raw(
            cdp_port,
            "GET",
            &format!("/json/activate/{target_id}"),
            None,
            timeout,
        )
        .await?;
        if (200..300).contains(&resp.status) {
            Ok(())
        } else {
            Err(LocalHttpError::HttpStatus {
                status: resp.status,
                body: resp.body,
            }
            .into())
        }
    }
}

pub fn close_tab(
    cdp_port: u16,
    target_id: &str,
    timeout: Duration,
) -> impl std::future::Future<Output = Result<(), CdpError>> + Send + 'static {
    let target_id = target_id.to_owned();
    async move {
        if target_id.is_empty() || target_id.contains(['/', '?', '#', ' ']) {
            return Err(CdpError::Protocol(format!(
                "invalid target_id: {target_id}"
            )));
        }
        let resp = request_raw(
            cdp_port,
            "GET",
            &format!("/json/close/{target_id}"),
            None,
            timeout,
        )
        .await?;
        if (200..300).contains(&resp.status) {
            Ok(())
        } else {
            Err(LocalHttpError::HttpStatus {
                status: resp.status,
                body: resp.body,
            }
            .into())
        }
    }
}

pub fn validate_loopback_ws(ws_url: &str) -> Result<(), CdpError> {
    let uri: axum::http::Uri = ws_url
        .parse()
        .map_err(|_| CdpError::NonLoopbackWs(ws_url.to_owned()))?;
    if uri.scheme_str() != Some("ws") {
        return Err(CdpError::NonLoopbackWs(ws_url.to_owned()));
    }
    let Some(authority) = uri.authority() else {
        return Err(CdpError::NonLoopbackWs(ws_url.to_owned()));
    };
    // Explicitly reject userinfo (e.g. ws://127.0.0.1:9222@evil.com/path).
    if authority.as_str().contains('@') {
        return Err(CdpError::NonLoopbackWs(ws_url.to_owned()));
    }
    if crate::local_http::validate_loopback_host(authority.host()).is_ok() {
        Ok(())
    } else {
        Err(CdpError::NonLoopbackWs(ws_url.to_owned()))
    }
}

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, CdpError>>>>>;

struct PendingRequest<'a> {
    id: u64,
    pending: &'a PendingMap,
}

impl Drop for PendingRequest<'_> {
    fn drop(&mut self) {
        if let Ok(mut map) = self.pending.lock() {
            map.remove(&self.id);
        }
    }
}

#[derive(Clone, Debug)]
pub struct CdpEvent {
    pub method: String,
    pub params: Value,
}

pub struct CdpClient {
    ws_url: String,
    next_id: AtomicU64,
    tx: mpsc::UnboundedSender<String>,
    pending: PendingMap,
    events_tx: broadcast::Sender<CdpEvent>,
    closed: CancellationToken,
    _reader: tokio::task::JoinHandle<()>,
    _writer: tokio::task::JoinHandle<()>,
}

impl CdpClient {
    pub async fn connect(ws_url: &str, connect_timeout: Duration) -> Result<Self, CdpError> {
        validate_loopback_ws(ws_url)?;
        tracing::debug!(ws_url, "connecting to Chrome DevTools Protocol target");
        let (ws_stream, _) =
            tokio::time::timeout(connect_timeout, tokio_tungstenite::connect_async(ws_url))
                .await
                .map_err(|_| {
                    tracing::warn!(
                        ws_url,
                        timeout_ms = connect_timeout.as_millis() as u64,
                        "CDP WebSocket connect timed out"
                    );
                    CdpError::Timeout {
                        method: "connect".into(),
                        timeout_ms: connect_timeout.as_millis() as u64,
                    }
                })??;

        let (mut ws_sink, mut ws_source) = ws_stream.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let (events_tx, _) = broadcast::channel::<CdpEvent>(64);
        let closed = CancellationToken::new();

        let writer_pending = pending.clone();
        let writer_closed = closed.clone();
        let writer = tokio::spawn(async move {
            let write_requests = async {
                while let Some(text) = rx.recv().await {
                    if ws_sink.send(Message::Text(text.into())).await.is_err() {
                        break;
                    }
                }
            };
            tokio::select! {
                biased;
                _ = writer_closed.cancelled() => {}
                _ = write_requests => {}
            }
            writer_closed.cancel();
            fail_all_pending(&writer_pending);
        });

        let reader_pending = pending.clone();
        let reader_events_tx = events_tx.clone();
        let reader_closed = closed.clone();
        let reader = tokio::spawn(async move {
            let read_responses = async {
                while let Some(item) = ws_source.next().await {
                    let Ok(msg) = item else {
                        break;
                    };
                    let text = match msg {
                        Message::Text(t) => t.to_string(),
                        Message::Close(_) => break,
                        _ => continue,
                    };
                    let Ok(val) = serde_json::from_str::<Value>(&text) else {
                        continue;
                    };
                    let Some(id) = val.get("id").and_then(Value::as_u64) else {
                        if let Some(method) = val.get("method").and_then(Value::as_str) {
                            let _ = reader_events_tx.send(CdpEvent {
                                method: method.to_owned(),
                                params: val.get("params").cloned().unwrap_or(Value::Null),
                            });
                        }
                        continue;
                    };
                    let waiter = reader_pending
                        .lock()
                        .ok()
                        .and_then(|mut map| map.remove(&id));
                    if let Some(waiter) = waiter {
                        if let Some(err) = val.get("error") {
                            let _ = waiter.send(Err(CdpError::Protocol(err.to_string())));
                        } else {
                            let result = val.get("result").cloned().unwrap_or(Value::Null);
                            let _ = waiter.send(Ok(result));
                        }
                    }
                }
            };
            tokio::select! {
                biased;
                _ = reader_closed.cancelled() => {}
                _ = read_responses => {}
            }
            reader_closed.cancel();
            fail_all_pending(&reader_pending);
        });

        Ok(Self {
            ws_url: ws_url.to_owned(),
            next_id: AtomicU64::new(1),
            tx,
            pending,
            events_tx,
            closed,
            _reader: reader,
            _writer: writer,
        })
    }

    pub(crate) async fn reconnect_for_observation(
        &mut self,
        timeout: Duration,
    ) -> Result<(), CdpError> {
        tracing::debug!(ws_url = %self.ws_url, "reconnecting CDP target for observation");
        // Reuse the original page endpoint. Pending calls and queued frames belong
        // to the old connection and never transfer to the replacement.
        *self = Box::pin(Self::connect(&self.ws_url, timeout)).await?;
        Ok(())
    }

    pub fn call<'a>(
        &'a self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> impl std::future::Future<Output = Result<Value, CdpError>> + Send + 'a {
        let method_name = method.to_owned();
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let payload = json!({ "id": id, "method": method_name, "params": params }).to_string();
        async move {
            let (resp_tx, resp_rx) = oneshot::channel();
            {
                let mut map = self.pending.lock().map_err(|_| CdpError::Closed)?;
                if self.closed.is_cancelled() {
                    return Err(CdpError::Closed);
                }
                map.insert(id, resp_tx);
            }
            let _request = PendingRequest {
                id,
                pending: &self.pending,
            };
            if self.tx.send(payload).is_err() {
                return Err(CdpError::Closed);
            }
            match tokio::time::timeout(timeout, resp_rx).await {
                Ok(Ok(result)) => result,
                Ok(Err(_)) => Err(CdpError::Closed),
                Err(_) => Err(CdpError::Timeout {
                    method: method_name,
                    timeout_ms: timeout.as_millis() as u64,
                }),
            }
        }
    }

    pub fn navigate<'a>(
        &'a self,
        url: &str,
    ) -> impl std::future::Future<Output = Result<Value, CdpError>> + Send + 'a {
        let params = json!({ "url": url });
        async move {
            self.call("Page.navigate", params, Duration::from_secs(10))
                .await
        }
    }

    pub async fn bring_to_front(&self) -> Result<(), CdpError> {
        let _ = self
            .call("Page.bringToFront", json!({}), Duration::from_secs(5))
            .await?;
        Ok(())
    }

    pub fn eval_json<'a>(
        &'a self,
        expression: &str,
    ) -> impl std::future::Future<Output = Result<Value, CdpError>> + Send + 'a {
        let params = json!({
            "expression": expression,
            "returnByValue": true,
            "awaitPromise": true,
        });
        async move {
            let res = self
                .call("Runtime.evaluate", params, Duration::from_secs(10))
                .await?;
            if let Some(details) = res.get("exceptionDetails") {
                return Err(CdpError::JsException(details.to_string()));
            }
            Ok(res
                .get("result")
                .and_then(|r| r.get("value"))
                .cloned()
                .unwrap_or(Value::Null))
        }
    }

    pub fn insert_text<'a>(
        &'a self,
        text: &str,
    ) -> impl std::future::Future<Output = Result<(), CdpError>> + Send + 'a {
        let params = json!({ "text": text });
        async move {
            let _ = self
                .call("Input.insertText", params, Duration::from_secs(10))
                .await?;
            Ok(())
        }
    }

    pub async fn press_key(&self, key: &str, code: &str, key_code: i64) -> Result<(), CdpError> {
        let _ = self
            .call(
                "Input.dispatchKeyEvent",
                json!({
                    "type": "rawKeyDown",
                    "key": key,
                    "code": code,
                    "windowsVirtualKeyCode": key_code,
                    "nativeVirtualKeyCode": key_code,
                }),
                Duration::from_secs(5),
            )
            .await?;
        if key == "Enter" {
            let _ = self
                .call(
                    "Input.dispatchKeyEvent",
                    json!({
                        "type": "char",
                        "text": "\r",
                        "unmodifiedText": "\r",
                        "key": key,
                        "code": code,
                        "windowsVirtualKeyCode": key_code,
                        "nativeVirtualKeyCode": key_code,
                    }),
                    Duration::from_secs(5),
                )
                .await?;
        }
        let _ = self
            .call(
                "Input.dispatchKeyEvent",
                json!({
                    "type": "keyUp",
                    "key": key,
                    "code": code,
                    "windowsVirtualKeyCode": key_code,
                    "nativeVirtualKeyCode": key_code,
                }),
                Duration::from_secs(5),
            )
            .await?;
        Ok(())
    }

    async fn dispatch_mouse_event(
        &self,
        payload: Value,
        timeout: Duration,
    ) -> Result<(), CdpError> {
        let _ = self
            .call("Input.dispatchMouseEvent", payload, timeout)
            .await?;
        Ok(())
    }

    #[doc(hidden)]
    pub async fn mouse_click_with_timeout(
        &self,
        x: f64,
        y: f64,
        timeout: Duration,
    ) -> Result<(), CdpError> {
        let move_payload = json!({
            "type": "mouseMoved",
            "x": x,
            "y": y,
        });
        if let Err(CdpError::Timeout { .. }) = self
            .dispatch_mouse_event(move_payload.clone(), timeout)
            .await
        {
            tokio::time::sleep(Duration::from_millis(150)).await;
            self.dispatch_mouse_event(move_payload, timeout).await?;
        }
        self.dispatch_mouse_event(
            json!({
                "type": "mousePressed",
                "x": x,
                "y": y,
                "button": "left",
                "clickCount": 1,
            }),
            timeout,
        )
        .await?;
        self.dispatch_mouse_event(
            json!({
                "type": "mouseReleased",
                "x": x,
                "y": y,
                "button": "left",
                "clickCount": 1,
            }),
            timeout,
        )
        .await?;
        Ok(())
    }

    pub async fn mouse_click(&self, x: f64, y: f64) -> Result<(), CdpError> {
        self.mouse_click_with_timeout(x, y, Duration::from_secs(10))
            .await
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<CdpEvent> {
        self.events_tx.subscribe()
    }

    pub async fn wait_for_event(
        &self,
        rx: &mut broadcast::Receiver<CdpEvent>,
        method: &str,
        timeout: Duration,
    ) -> Result<Value, CdpError> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err(CdpError::Timeout {
                    method: method.to_owned(),
                    timeout_ms: timeout.as_millis() as u64,
                });
            }
            let remaining = deadline - now;
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Ok(ev)) => {
                    if ev.method == method {
                        return Ok(ev.params);
                    }
                }
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(broadcast::error::RecvError::Closed)) => return Err(CdpError::Closed),
                Err(_) => {
                    return Err(CdpError::Timeout {
                        method: method.to_owned(),
                        timeout_ms: timeout.as_millis() as u64,
                    });
                }
            }
        }
    }

    pub async fn click_point(&self, x: f64, y: f64) -> Result<(), CdpError> {
        let timeout = Duration::from_secs(10);
        self.dispatch_mouse_event(
            json!({
                "type": "mousePressed",
                "x": x,
                "y": y,
                "button": "left",
                "clickCount": 1,
            }),
            timeout,
        )
        .await?;
        self.dispatch_mouse_event(
            json!({
                "type": "mouseReleased",
                "x": x,
                "y": y,
                "button": "left",
                "clickCount": 1,
            }),
            timeout,
        )
        .await?;
        Ok(())
    }

    pub async fn set_intercept_file_chooser_dialog(&self, enabled: bool) -> Result<(), CdpError> {
        let _ = self
            .call(
                "Page.setInterceptFileChooserDialog",
                json!({ "enabled": enabled }),
                Duration::from_secs(5),
            )
            .await?;
        Ok(())
    }

    pub async fn set_file_input_files_by_backend_node(
        &self,
        backend_node_id: i64,
        files: &[String],
    ) -> Result<(), CdpError> {
        let _ = self
            .call(
                "DOM.setFileInputFiles",
                json!({ "backendNodeId": backend_node_id, "files": files }),
                Duration::from_secs(10),
            )
            .await?;
        Ok(())
    }

    pub async fn set_file_input_files_by_node(
        &self,
        node_id: i64,
        files: &[String],
    ) -> Result<(), CdpError> {
        let _ = self
            .call(
                "DOM.setFileInputFiles",
                json!({ "nodeId": node_id, "files": files }),
                Duration::from_secs(10),
            )
            .await?;
        Ok(())
    }

    pub async fn query_selector_node_id(&self, selector: &str) -> Result<Option<i64>, CdpError> {
        let doc = self
            .call(
                "DOM.getDocument",
                json!({ "depth": 0 }),
                Duration::from_secs(5),
            )
            .await?;
        let root_node_id = doc
            .get("root")
            .and_then(|r| r.get("nodeId"))
            .and_then(Value::as_i64)
            .ok_or_else(|| CdpError::Protocol("DOM.getDocument missing root.nodeId".into()))?;
        let queried = self
            .call(
                "DOM.querySelector",
                json!({ "nodeId": root_node_id, "selector": selector }),
                Duration::from_secs(5),
            )
            .await?;
        let node_id = queried.get("nodeId").and_then(Value::as_i64).unwrap_or(0);
        if node_id > 0 {
            Ok(Some(node_id))
        } else {
            Ok(None)
        }
    }
}

impl Drop for CdpClient {
    fn drop(&mut self) {
        self.closed.cancel();
        self._reader.abort();
        self._writer.abort();
    }
}

fn fail_all_pending(pending: &PendingMap) {
    if let Ok(mut map) = pending.lock() {
        for (_, waiter) in map.drain() {
            let _ = waiter.send(Err(CdpError::Closed));
        }
    }
}
