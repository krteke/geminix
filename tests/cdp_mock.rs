use std::io;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use geminix::cdp::{CdpClient, CdpError, validate_loopback_ws};
use geminix::gemini_dom::{DomError, DomSelectors};
use geminix::local_http::validate_loopback_host;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

async fn spawn_mock_cdp() -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        // Send an unsolicited CDP event before any responses to verify filtering.
        let _ = ws
            .send(Message::Text(
                json!({"method": "Page.loadEventFired", "params": {"timestamp": 1.0}})
                    .to_string()
                    .into(),
            ))
            .await;

        while let Some(Ok(msg)) = ws.next().await {
            let Message::Text(text) = msg else { continue };
            let req: Value = serde_json::from_str(&text).unwrap();
            let id = req["id"].as_u64().unwrap();
            let method = req["method"].as_str().unwrap_or("");
            match method {
                "Runtime.evaluate" => {
                    // Emit another noise event first.
                    let _ = ws
                        .send(Message::Text(
                            json!({"method": "Runtime.consoleAPICalled", "params": {}})
                                .to_string()
                                .into(),
                        ))
                        .await;
                    let expr = req["params"]["expression"].as_str().unwrap_or("");
                    let resp = json!({
                        "id": id,
                        "result": { "result": { "type": "object", "value": { "echo": expr } } }
                    });
                    let _ = ws.send(Message::Text(resp.to_string().into())).await;
                }
                "Slow.method" => {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                "Disconnect.now" => {
                    let _ = ws.close(None).await;
                    break;
                }
                _ => {
                    let resp = json!({ "id": id, "result": { "ok": true } });
                    let _ = ws.send(Message::Text(resp.to_string().into())).await;
                }
            }
        }
    });
    (format!("ws://127.0.0.1:{port}/devtools/page/mock"), handle)
}

#[tokio::test]
async fn cdp_correlates_ids_ignores_events_and_handles_timeout_and_disconnect() {
    let (ws_url, _server) = spawn_mock_cdp().await;
    let client = CdpClient::connect(&ws_url, Duration::from_secs(3))
        .await
        .unwrap();

    let val = client.eval_json("1 + 1").await.unwrap();
    assert_eq!(val["echo"], "1 + 1");

    // Concurrent calls should correlate cleanly.
    let (r1, r2) = tokio::join!(client.eval_json("first"), client.eval_json("second"));
    assert_eq!(r1.unwrap()["echo"], "first");
    assert_eq!(r2.unwrap()["echo"], "second");

    // Timeout works cleanly.
    let err = client
        .call("Slow.method", json!({}), Duration::from_millis(80))
        .await
        .unwrap_err();
    assert!(matches!(err, CdpError::Timeout { .. }), "{err:?}");

    // Disconnect fails pending call cleanly.
    let err = client
        .call("Disconnect.now", json!({}), Duration::from_secs(2))
        .await
        .unwrap_err();
    assert!(matches!(err, CdpError::Closed), "{err:?}");
}

#[test]
fn loopback_guards_reject_remote_hosts() {
    assert!(validate_loopback_host("127.0.0.1").is_ok());
    assert!(validate_loopback_host("::1").is_ok());
    assert!(validate_loopback_host("[::1]").is_ok());
    assert!(validate_loopback_host("localhost").is_ok());
    assert!(validate_loopback_host("example.com").is_err());
    assert!(validate_loopback_host("::").is_err());

    assert!(validate_loopback_ws("ws://127.0.0.1:9222/devtools/page/1").is_ok());
    assert!(validate_loopback_ws("ws://[::1]:9222/devtools/page/1").is_ok());
    assert!(validate_loopback_ws("ws://localhost:9222/devtools/page/1").is_ok());
    assert!(validate_loopback_ws("wss://127.0.0.1:9222/devtools/page/1").is_err());
    assert!(validate_loopback_ws("ws://[::]:9222/devtools/page/1").is_err());
    assert!(validate_loopback_ws("ws://192.168.1.5:9222/devtools/page/1").is_err());
    assert!(validate_loopback_ws("ws://127.0.0.1:9222@evil.com/devtools/page/1").is_err());
    assert!(validate_loopback_ws("ws://127.0.0.1@evil.com/devtools/page/1").is_err());
    assert!(validate_loopback_ws("ws://user:pass@127.0.0.1:9222/devtools/page/1").is_err());
}

#[test]
fn javascript_probe_recognizes_real_card_labels_and_hashes_the_reply() {
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/gemini_probe_fixtures.js"
    );
    match Command::new("node").arg(script).output() {
        Ok(output) => assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        ),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            eprintln!("Node.js unavailable. Run the JavaScript probe fixture separately.");
        }
        Err(err) => panic!("could not launch the JavaScript fixture: {err}"),
    }
}

#[derive(Clone, Copy)]
enum AttachMockMode {
    PrimaryMenu,
    FallbackFileInput,
    UploadError,
}

#[derive(Default)]
struct AttachMockTrace {
    intercept_calls: Vec<bool>,
    mouse_clicks: usize,
    backend_node_files: Vec<(i64, Vec<String>)>,
    node_id_files: Vec<(i64, Vec<String>)>,
}

async fn spawn_attach_mock_cdp(
    mode: AttachMockMode,
) -> (
    String,
    Arc<Mutex<AttachMockTrace>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let trace = Arc::new(Mutex::new(AttachMockTrace::default()));
    let trace_srv = trace.clone();
    let handle = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let mut menu_open = false;
        let mut files_set = false;
        let mut status_probes = 0usize;

        while let Some(Ok(msg)) = ws.next().await {
            let Message::Text(text) = msg else { continue };
            let req: Value = serde_json::from_str(&text).unwrap();
            let id = req["id"].as_u64().unwrap();
            let method = req["method"].as_str().unwrap_or("");
            let result = match method {
                "Page.setInterceptFileChooserDialog" => {
                    let enabled = req["params"]["enabled"].as_bool().unwrap_or(false);
                    trace_srv.lock().unwrap().intercept_calls.push(enabled);
                    json!({})
                }
                "Input.dispatchMouseEvent" => {
                    if req["params"]["type"].as_str() == Some("mouseReleased") {
                        let clicks = {
                            let mut g = trace_srv.lock().unwrap();
                            g.mouse_clicks += 1;
                            g.mouse_clicks
                        };
                        if matches!(
                            mode,
                            AttachMockMode::PrimaryMenu | AttachMockMode::UploadError
                        ) {
                            if clicks == 1 {
                                menu_open = true;
                            } else if clicks == 2 {
                                let _ = ws
                                    .send(Message::Text(
                                        json!({"method": "Runtime.consoleAPICalled", "params": {}})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                                let _ = ws
                                    .send(Message::Text(
                                        json!({
                                            "method": "Page.fileChooserOpened",
                                            "params": { "frameId": "F1", "mode": "selectMultiple", "backendNodeId": 4242 }
                                        })
                                        .to_string()
                                        .into(),
                                    ))
                                    .await;
                            }
                        }
                    }
                    json!({})
                }
                "DOM.getDocument" => json!({ "root": { "nodeId": 1 } }),
                "DOM.querySelector" => {
                    if matches!(mode, AttachMockMode::FallbackFileInput) {
                        json!({ "nodeId": 77 })
                    } else {
                        json!({ "nodeId": 0 })
                    }
                }
                "DOM.setFileInputFiles" => {
                    files_set = true;
                    let files: Vec<String> = req["params"]["files"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|v| v.as_str().unwrap().to_owned())
                        .collect();
                    if let Some(bn) = req["params"]["backendNodeId"].as_i64() {
                        trace_srv
                            .lock()
                            .unwrap()
                            .backend_node_files
                            .push((bn, files));
                    } else if let Some(nid) = req["params"]["nodeId"].as_i64() {
                        trace_srv.lock().unwrap().node_id_files.push((nid, files));
                    }
                    json!({})
                }
                "Runtime.evaluate" => {
                    let expr = req["params"]["expression"].as_str().unwrap_or("");
                    let val = if expr.contains("loginRedirect") {
                        json!({
                            "url": "https://gemini.google.com/app",
                            "ready_state": "complete",
                            "logged_in": true,
                            "login_redirect": false,
                            "captcha_or_rate_limit": false,
                            "input_ready": true,
                            "send_enabled": true,
                            "generating": false,
                            "approval_card_visible": false,
                            "reply_count": 0,
                            "last_reply_len": 0,
                            "last_reply_fingerprint": 0,
                            "last_reply_preview": "",
                            "ui_mode": null,
                            "web_model": null
                        })
                    } else if expr.contains("previewSelectors") {
                        if !files_set {
                            json!({ "preview_count": 0, "loading": false, "images_ready": true, "upload_error": "" })
                        } else if matches!(mode, AttachMockMode::UploadError) {
                            json!({ "preview_count": 0, "loading": false, "images_ready": true, "upload_error": "Upload failed: unsupported file" })
                        } else {
                            status_probes += 1;
                            if status_probes == 1 {
                                json!({ "preview_count": 1, "loading": true, "images_ready": false, "upload_error": "" })
                            } else {
                                json!({ "preview_count": 1, "loading": false, "images_ready": true, "upload_error": "" })
                            }
                        }
                    } else if expr.contains("r.width > 10 && r.height > 10") {
                        if matches!(mode, AttachMockMode::FallbackFileInput) {
                            Value::Null
                        } else {
                            json!({ "x": 100.0, "y": 200.0, "w": 36.0, "h": 36.0 })
                        }
                    } else if expr.contains("isLocalUpload") {
                        if menu_open {
                            json!({ "x": 150.0, "y": 250.0, "w": 180.0, "h": 40.0 })
                        } else {
                            Value::Null
                        }
                    } else {
                        json!({})
                    };
                    json!({ "result": { "value": val } })
                }
                _ => json!({}),
            };
            let resp = json!({ "id": id, "result": result }).to_string();
            let _ = ws.send(Message::Text(resp.into())).await;
        }
    });
    (
        format!("ws://127.0.0.1:{port}/devtools/page/attach"),
        trace,
        handle,
    )
}

#[tokio::test]
async fn cdp_events_and_attach_files_cover_primary_fallback_and_error_paths() {
    // 1. Primary path: FileChooser interception + menu click + loading -> ready transition.
    let (ws_url, trace, _srv) = spawn_attach_mock_cdp(AttachMockMode::PrimaryMenu).await;
    let client = CdpClient::connect(&ws_url, Duration::from_secs(3))
        .await
        .unwrap();
    let selectors = DomSelectors::default();
    let files = vec![PathBuf::from("/tmp/sample.png")];
    selectors.attach_files(&client, &files).await.unwrap();
    {
        let t = trace.lock().unwrap();
        assert_eq!(t.intercept_calls, vec![true, false]);
        assert_eq!(t.mouse_clicks, 2);
        assert_eq!(
            t.backend_node_files,
            vec![(4242, vec!["/tmp/sample.png".to_owned()])]
        );
        assert!(t.node_id_files.is_empty());
    }

    // 2. Fallback path: no upload button -> DOM.querySelector -> DOM.setFileInputFiles(nodeId).
    let (ws_url2, trace2, _srv2) = spawn_attach_mock_cdp(AttachMockMode::FallbackFileInput).await;
    let client2 = CdpClient::connect(&ws_url2, Duration::from_secs(3))
        .await
        .unwrap();
    selectors.attach_files(&client2, &files).await.unwrap();
    {
        let t = trace2.lock().unwrap();
        assert_eq!(t.intercept_calls, vec![true, false]);
        assert!(t.backend_node_files.is_empty());
        assert_eq!(
            t.node_id_files,
            vec![(77, vec!["/tmp/sample.png".to_owned()])]
        );
    }

    // 3. Upload error path: toast error returns AttachmentFailed.
    let (ws_url3, trace3, _srv3) = spawn_attach_mock_cdp(AttachMockMode::UploadError).await;
    let client3 = CdpClient::connect(&ws_url3, Duration::from_secs(3))
        .await
        .unwrap();
    let err = selectors.attach_files(&client3, &files).await.unwrap_err();
    assert!(
        matches!(err, DomError::AttachmentFailed(ref msg) if msg.contains("unsupported file")),
        "{err:?}"
    );
    assert_eq!(trace3.lock().unwrap().intercept_calls, vec![true, false]);
}

#[derive(Default)]
struct InterceptRejectTrace {
    intercept_calls: Vec<bool>,
    mouse_events: usize,
    set_files_nodes: Vec<i64>,
}

async fn spawn_intercept_reject_mock_cdp(
    has_file_input: bool,
    disconnect_on_intercept: bool,
) -> (
    String,
    std::sync::Arc<std::sync::Mutex<InterceptRejectTrace>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let ws_url = format!("ws://{addr}/devtools/page/intercept-reject");
    let trace = std::sync::Arc::new(std::sync::Mutex::new(InterceptRejectTrace::default()));
    let trace_clone = trace.clone();

    let handle = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
            return;
        };
        let mut attached = false;
        while let Some(Ok(msg)) = futures_util::StreamExt::next(&mut ws).await {
            let tokio_tungstenite::tungstenite::Message::Text(text) = msg else {
                continue;
            };
            let req: serde_json::Value = serde_json::from_str(&text).unwrap();
            let id = req["id"].as_u64().unwrap();
            let method = req["method"].as_str().unwrap_or("");
            let params = &req["params"];

            let resp = match method {
                "Page.bringToFront" | "Page.enable" | "DOM.enable" => {
                    serde_json::json!({ "id": id, "result": {} })
                }
                "Page.setInterceptFileChooserDialog" => {
                    let enabled = params
                        .get("enabled")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false);
                    trace_clone.lock().unwrap().intercept_calls.push(enabled);
                    if disconnect_on_intercept {
                        let _ = futures_util::SinkExt::close(&mut ws).await;
                        return;
                    }
                    serde_json::json!({
                        "id": id,
                        "error": {
                            "code": -32000,
                            "message": "file chooser interception unsupported"
                        }
                    })
                }
                "Input.dispatchMouseEvent" => {
                    trace_clone.lock().unwrap().mouse_events += 1;
                    serde_json::json!({ "id": id, "result": {} })
                }
                "DOM.getDocument" => {
                    serde_json::json!({ "id": id, "result": { "root": { "nodeId": 1 } } })
                }
                "DOM.querySelector" => {
                    let node_id = if has_file_input { 77 } else { 0 };
                    serde_json::json!({ "id": id, "result": { "nodeId": node_id } })
                }
                "DOM.setFileInputFiles" => {
                    if let Some(node_id) = params.get("nodeId").and_then(serde_json::Value::as_i64)
                    {
                        trace_clone.lock().unwrap().set_files_nodes.push(node_id);
                    }
                    attached = true;
                    serde_json::json!({ "id": id, "result": {} })
                }
                "Runtime.evaluate" => {
                    let expr = params
                        .get("expression")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("");
                    let value = if expr.contains("approval_card_visible") {
                        serde_json::json!({
                            "url": "https://gemini.google.com/app",
                            "page_lang": "en-US",
                            "ready_state": "complete",
                            "logged_in": true,
                            "login_redirect": false,
                            "captcha_required": false,
                            "rate_limited": false,
                            "retry_after_sec": null,
                            "input_ready": true,
                            "send_enabled": true,
                            "generating": false,
                            "approval_card_visible": false,
                            "reply_count": 0,
                            "last_reply_len": 0,
                            "last_reply_fingerprint": 0,
                            "last_reply_preview": "",
                            "last_reply": "",
                            "ui_mode": null,
                            "web_model": null
                        })
                    } else if expr.contains("preview_count") {
                        serde_json::json!({
                            "preview_count": if attached { 1 } else { 0 },
                            "loading": false,
                            "images_ready": true,
                            "upload_error": ""
                        })
                    } else {
                        serde_json::json!({ "x": 120.0, "y": 240.0, "w": 36.0, "h": 36.0 })
                    };
                    serde_json::json!({ "id": id, "result": { "result": { "value": value } } })
                }
                _ => serde_json::json!({ "id": id, "result": {} }),
            };

            if futures_util::SinkExt::send(
                &mut ws,
                tokio_tungstenite::tungstenite::Message::Text(resp.to_string().into()),
            )
            .await
            .is_err()
            {
                return;
            }
        }
    });

    (ws_url, trace, handle)
}

#[tokio::test]
async fn attach_files_skips_upload_click_when_intercept_protocol_fails() {
    let selectors = geminix::gemini_dom::DomSelectors::default();
    let files = vec![std::path::PathBuf::from("/tmp/sample.txt")];

    // 1. Protocol error on setInterceptFileChooserDialog(true) skips upload clicks and uses DOM fallback.
    let (ws_url, trace, server) = spawn_intercept_reject_mock_cdp(true, false).await;
    let client = geminix::cdp::CdpClient::connect(&ws_url, std::time::Duration::from_secs(2))
        .await
        .unwrap();
    selectors.attach_files(&client, &files).await.unwrap();
    {
        let recorded = trace.lock().unwrap();
        assert_eq!(recorded.intercept_calls, vec![true]);
        assert_eq!(recorded.mouse_events, 0);
        assert_eq!(recorded.set_files_nodes, vec![77]);
    }
    drop(client);
    let _ = server.await;

    // 2. Protocol error with no fallback file input skips clicks and surfaces the intercept error.
    let (ws_url, trace, server) = spawn_intercept_reject_mock_cdp(false, false).await;
    let client = geminix::cdp::CdpClient::connect(&ws_url, std::time::Duration::from_secs(2))
        .await
        .unwrap();
    let err = selectors.attach_files(&client, &files).await.unwrap_err();
    let msg = err.to_string();
    assert!(
        matches!(err, geminix::gemini_dom::DomError::AttachmentFailed(_)),
        "unexpected error variant: {msg}"
    );
    assert!(
        msg.contains("Page.setInterceptFileChooserDialog")
            && msg.contains("file chooser interception unsupported"),
        "expected intercept detail in error: {msg}"
    );
    {
        let recorded = trace.lock().unwrap();
        assert_eq!(recorded.intercept_calls, vec![true]);
        assert_eq!(recorded.mouse_events, 0);
        assert!(recorded.set_files_nodes.is_empty());
    }
    drop(client);
    let _ = server.await;

    // 3. Connection fault on setInterceptFileChooserDialog(true) propagates DomError::Cdp immediately.
    let (ws_url, trace, server) = spawn_intercept_reject_mock_cdp(true, true).await;
    let client = geminix::cdp::CdpClient::connect(&ws_url, std::time::Duration::from_secs(2))
        .await
        .unwrap();
    let err = selectors.attach_files(&client, &files).await.unwrap_err();
    assert!(
        matches!(err, geminix::gemini_dom::DomError::Cdp(_)),
        "expected Cdp connection fault, got: {err}"
    );
    {
        let recorded = trace.lock().unwrap();
        assert_eq!(recorded.intercept_calls, vec![true]);
        assert_eq!(recorded.mouse_events, 0);
        assert!(recorded.set_files_nodes.is_empty());
    }
    drop(client);
    let _ = server.await;
}

#[tokio::test]
async fn mouse_click_retries_only_transient_mouse_moved_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let events_srv = events.clone();
    let _server = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let mut moved_seen = 0usize;
        while let Some(Ok(msg)) = ws.next().await {
            let Message::Text(text) = msg else { continue };
            let req: Value = serde_json::from_str(&text).unwrap();
            let id = req["id"].as_u64().unwrap();
            if req["method"].as_str() == Some("Input.dispatchMouseEvent") {
                let kind = req["params"]["type"].as_str().unwrap_or("").to_owned();
                events_srv.lock().unwrap().push(kind.clone());
                if kind == "mouseMoved" {
                    moved_seen += 1;
                    if moved_seen == 1 {
                        // Drop/delay the first mouseMoved beyond the test timeout to simulate hydration stall.
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        continue;
                    }
                }
            }
            let resp = json!({ "id": id, "result": {} });
            let _ = ws.send(Message::Text(resp.to_string().into())).await;
        }
    });

    let ws_url = format!("ws://127.0.0.1:{port}/devtools/page/click-retry");
    let client = CdpClient::connect(&ws_url, Duration::from_secs(3))
        .await
        .unwrap();
    client
        .mouse_click_with_timeout(12.0, 34.0, Duration::from_millis(80))
        .await
        .unwrap();
    assert_eq!(
        *events.lock().unwrap(),
        vec!["mouseMoved", "mouseMoved", "mousePressed", "mouseReleased"]
    );
}

mod dom_v2_control_tests {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    use std::time::Duration;

    use futures_util::{SinkExt, StreamExt};
    use geminix::cdp::CdpClient;
    use geminix::gemini_dom::{ApprovalDecision, DomError, DomSelectors};
    use serde_json::{Value, json};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    async fn spawn_eval_mock<F>(handler: F) -> String
    where
        F: Fn(&str, &Value) -> Value + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    while let Some(Ok(msg)) = ws.next().await {
                        let Message::Text(text) = msg else { continue };
                        let req: Value = serde_json::from_str(&text).unwrap();
                        let id = req["id"].clone();
                        let method = req["method"].as_str().unwrap_or("");
                        let result = handler(method, &req["params"]);
                        let resp = json!({ "id": id, "result": result }).to_string();
                        if ws.send(Message::Text(resp.into())).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        format!("ws://{addr}")
    }

    fn v2_probe_value(
        generating: bool,
        user_turns: usize,
        reply_count: usize,
        approval_card: Value,
        continue_prompt: Value,
    ) -> Value {
        json!({
            "url": "https://gemini.google.com/app/test",
            "ready_state": "complete",
            "logged_in": true,
            "login_redirect": false,
            "captcha_required": false,
            "rate_limited": false,
            "retry_after_sec": null,
            "input_ready": true,
            "send_enabled": true,
            "generating": generating,
            "approval_card_visible": !approval_card.is_null(),
            "reply_count": reply_count,
            "last_reply_len": 0,
            "last_reply_fingerprint": 0,
            "last_reply_preview": "",
            "approval_card": approval_card,
            "continue_prompt": continue_prompt,
            "thinking": false,
            "tool_running": false,
            "user_turn_count": user_turns,
            "assistant_turn_count": reply_count,
            "last_turn_id": null,
            "input_text_len": 0
        })
    }

    #[tokio::test]
    async fn stop_generation_clicks_stop_button_and_returns_false_when_idle() {
        let generating = Arc::new(AtomicBool::new(true));
        let mouse_pressed = Arc::new(AtomicBool::new(false));
        let gen_srv = Arc::clone(&generating);
        let pressed_srv = Arc::clone(&mouse_pressed);

        let url = spawn_eval_mock(move |method, params| match method {
            "Runtime.evaluate" => {
                let expr = params["expression"].as_str().unwrap_or("");
                let val = if expr.contains("loginRedirect") {
                    v2_probe_value(
                        gen_srv.load(Ordering::SeqCst),
                        1,
                        1,
                        Value::Null,
                        Value::Null,
                    )
                } else if expr.contains("stopAction") {
                    json!({ "x": 120.0, "y": 240.0, "w": 36.0, "h": 36.0 })
                } else {
                    json!(true)
                };
                json!({ "result": { "value": val } })
            }
            "Input.dispatchMouseEvent" => {
                if params["type"].as_str() == Some("mouseReleased") {
                    pressed_srv.store(true, Ordering::SeqCst);
                    gen_srv.store(false, Ordering::SeqCst);
                }
                json!({})
            }
            _ => json!({}),
        })
        .await;

        let cdp = CdpClient::connect(&url, Duration::from_secs(5))
            .await
            .unwrap();
        let selectors = DomSelectors::default();

        assert!(selectors.stop_generation(&cdp).await.unwrap());
        assert!(mouse_pressed.load(Ordering::SeqCst));
        assert!(!selectors.stop_generation(&cdp).await.unwrap());
    }

    #[tokio::test]
    async fn clear_input_selects_and_deletes_residual_draft() {
        let has_draft = Arc::new(AtomicBool::new(true));
        let selected_all = Arc::new(AtomicBool::new(false));
        let draft_srv = Arc::clone(&has_draft);
        let sel_srv = Arc::clone(&selected_all);

        let url = spawn_eval_mock(move |method, params| match method {
            "Runtime.evaluate" => {
                let expr = params["expression"].as_str().unwrap_or("");
                let val = if expr.contains("clearInputSelectAll") {
                    sel_srv.store(true, Ordering::SeqCst);
                    json!(true)
                } else if expr.contains("trim().length === 0") {
                    json!(!draft_srv.load(Ordering::SeqCst))
                } else {
                    json!(true)
                };
                json!({ "result": { "value": val } })
            }
            "Input.dispatchKeyEvent" => {
                if params["key"].as_str() == Some("Backspace") && sel_srv.load(Ordering::SeqCst) {
                    draft_srv.store(false, Ordering::SeqCst);
                }
                json!({})
            }
            _ => json!({}),
        })
        .await;

        let cdp = CdpClient::connect(&url, Duration::from_secs(5))
            .await
            .unwrap();
        let selectors = DomSelectors::default();

        selectors.clear_input(&cdp).await.unwrap();
        assert!(!has_draft.load(Ordering::SeqCst));
        assert!(selected_all.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn click_approval_decision_validates_fingerprint_and_dismisses_card() {
        let card_visible = Arc::new(AtomicBool::new(true));
        let vis_srv = Arc::clone(&card_visible);

        let url = spawn_eval_mock(move |method, params| match method {
            "Runtime.evaluate" => {
                let expr = params["expression"].as_str().unwrap_or("");
                let val = if expr.contains("loginRedirect") {
                    let card = if vis_srv.load(Ordering::SeqCst) {
                        json!({
                            "title": "Allow tool call",
                            "details": "Run cargo check",
                            "fingerprint": 123456,
                            "scope": "overlay",
                            "allow_once": { "label": "Allow once", "point": { "x": 300.0, "y": 400.0, "w": 80.0, "h": 32.0 } },
                            "always_allow": { "label": "Always allow", "point": { "x": 400.0, "y": 400.0, "w": 90.0, "h": 32.0 } },
                            "deny": { "label": "Deny", "point": { "x": 200.0, "y": 400.0, "w": 60.0, "h": 32.0 } }
                        })
                    } else {
                        Value::Null
                    };
                    v2_probe_value(false, 1, 1, card, Value::Null)
                } else if expr.contains("approvalActionDecision") {
                    json!({ "x": 300.0, "y": 400.0, "w": 80.0, "h": 32.0 })
                } else {
                    json!(true)
                };
                json!({ "result": { "value": val } })
            }
            "Input.dispatchMouseEvent" => {
                if params["type"].as_str() == Some("mouseReleased") {
                    vis_srv.store(false, Ordering::SeqCst);
                }
                json!({})
            }
            _ => json!({}),
        })
        .await;

        let cdp = CdpClient::connect(&url, Duration::from_secs(5))
            .await
            .unwrap();
        let selectors = DomSelectors::default();

        let mismatch = selectors
            .click_approval_decision(&cdp, ApprovalDecision::AllowOnce, Some(999999))
            .await;
        assert!(matches!(
            mismatch,
            Err(DomError::ApprovalCardChanged {
                expected: 999999,
                observed: Some(123456)
            })
        ));
        assert!(card_visible.load(Ordering::SeqCst));

        let clicked = selectors
            .click_approval_decision(&cdp, ApprovalDecision::AllowOnce, Some(123456))
            .await
            .unwrap();
        assert_eq!(clicked.fingerprint, 123456);
        assert!(!card_visible.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn click_continue_button_confirms_transition_and_handles_missing_prompt() {
        let prompt_visible = Arc::new(AtomicBool::new(true));
        let generating = Arc::new(AtomicBool::new(false));
        let vis_srv = Arc::clone(&prompt_visible);
        let gen_srv = Arc::clone(&generating);

        let url = spawn_eval_mock(move |method, params| match method {
            "Runtime.evaluate" => {
                let expr = params["expression"].as_str().unwrap_or("");
                let val = if expr.contains("loginRedirect") {
                    let prompt = if vis_srv.load(Ordering::SeqCst) {
                        json!({
                            "label": "Continue generating",
                            "prompt_text": "Paused",
                            "fingerprint": 777,
                            "point": { "x": 150.0, "y": 260.0, "w": 120.0, "h": 32.0 }
                        })
                    } else {
                        Value::Null
                    };
                    v2_probe_value(gen_srv.load(Ordering::SeqCst), 1, 1, Value::Null, prompt)
                } else if expr.contains("continueAction") {
                    json!({ "x": 150.0, "y": 260.0, "w": 120.0, "h": 32.0 })
                } else {
                    json!(true)
                };
                json!({ "result": { "value": val } })
            }
            "Input.dispatchMouseEvent" => {
                if params["type"].as_str() == Some("mouseReleased") {
                    vis_srv.store(false, Ordering::SeqCst);
                    gen_srv.store(true, Ordering::SeqCst);
                }
                json!({})
            }
            _ => json!({}),
        })
        .await;

        let cdp = CdpClient::connect(&url, Duration::from_secs(5))
            .await
            .unwrap();
        let selectors = DomSelectors::default();

        assert!(
            selectors
                .click_continue_button(&cdp, Some(777))
                .await
                .unwrap()
        );
        assert!(generating.load(Ordering::SeqCst));
        assert!(matches!(
            selectors.click_continue_button(&cdp, None).await,
            Err(DomError::ContinuePromptNotFound)
        ));
    }

    #[tokio::test]
    async fn send_prompt_v2_rejects_wiped_input_false_success_and_retries_refill() {
        let user_turns = Arc::new(AtomicUsize::new(1));
        let send_clicks = Arc::new(AtomicUsize::new(0));
        let insert_count = Arc::new(AtomicUsize::new(0));
        let input_has_text = Arc::new(AtomicBool::new(false));

        let turns_srv = Arc::clone(&user_turns);
        let clicks_srv = Arc::clone(&send_clicks);
        let inserts_srv = Arc::clone(&insert_count);
        let text_srv = Arc::clone(&input_has_text);

        let url = spawn_eval_mock(move |method, params| match method {
            "Input.insertText" => {
                inserts_srv.fetch_add(1, Ordering::SeqCst);
                text_srv.store(true, Ordering::SeqCst);
                json!({})
            }
            "Runtime.evaluate" => {
                let expr = params["expression"].as_str().unwrap_or("");
                let val = if expr.contains("loginRedirect") {
                    v2_probe_value(
                        false,
                        turns_srv.load(Ordering::SeqCst),
                        1,
                        Value::Null,
                        Value::Null,
                    )
                } else if expr.contains("btn.click()") {
                    let click_n = clicks_srv.fetch_add(1, Ordering::SeqCst) + 1;
                    // First click simulates SPA hydration wiping the input without creating a user turn.
                    text_srv.store(false, Ordering::SeqCst);
                    if click_n >= 2 {
                        turns_srv.store(2, Ordering::SeqCst);
                    }
                    json!(true)
                } else if expr.contains("trim().length === 0") {
                    json!(!text_srv.load(Ordering::SeqCst))
                } else {
                    json!(true)
                };
                json!({ "result": { "value": val } })
            }
            _ => json!({}),
        })
        .await;

        let cdp = CdpClient::connect(&url, Duration::from_secs(5))
            .await
            .unwrap();
        let selectors = DomSelectors::default();

        selectors
            .send_prompt(&cdp, None, "Hello resilient send")
            .await
            .unwrap();
        assert_eq!(send_clicks.load(Ordering::SeqCst), 2);
        assert_eq!(insert_count.load(Ordering::SeqCst), 2);
        assert_eq!(user_turns.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn ensure_web_model_candidates_returns_model_unverifiable_when_picker_missing() {
        let url = spawn_eval_mock(move |method, params| match method {
            "Runtime.evaluate" => {
                let expr = params["expression"].as_str().unwrap_or("");
                let val = if expr.contains("loginRedirect") {
                    let mut probe = v2_probe_value(false, 0, 0, Value::Null, Value::Null);
                    probe["ui_mode"] = json!("task");
                    probe["web_model"] = Value::Null;
                    probe
                } else if expr.contains("const out = [];") && expr.contains("seen.add(label)") {
                    json!([])
                } else {
                    Value::Null
                };
                json!({ "result": { "value": val } })
            }
            _ => json!({}),
        })
        .await;

        let cdp = CdpClient::connect(&url, Duration::from_secs(5))
            .await
            .unwrap();
        let selectors = DomSelectors::default();

        let err = selectors
            .ensure_web_model_candidates(&cdp, &["Helium".into(), "Hydrogen".into()])
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                DomError::ModelUnverifiable {
                    ref requested,
                    ref ui_mode
                } if requested == &["Helium", "Hydrogen"] && ui_mode.as_deref() == Some("task")
            ),
            "expected ModelUnverifiable, got {err:?}"
        );
    }

    #[tokio::test]
    async fn send_prompt_accepts_cold_start_auto_chipped_mention_without_popup() {
        let user_turns = Arc::new(AtomicUsize::new(0));
        let mouse_clicks = Arc::new(AtomicUsize::new(0));
        let inserted = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));

        let turns_srv = Arc::clone(&user_turns);
        let clicks_srv = Arc::clone(&mouse_clicks);
        let inserted_srv = Arc::clone(&inserted);

        let url = spawn_eval_mock(move |method, params| match method {
            "Input.insertText" => {
                if let Some(text) = params["text"].as_str() {
                    inserted_srv.lock().unwrap().push(text.to_owned());
                }
                json!({})
            }
            "Input.dispatchMouseEvent" => {
                clicks_srv.fetch_add(1, Ordering::SeqCst);
                json!({})
            }
            "Runtime.evaluate" => {
                let expr = params["expression"].as_str().unwrap_or("");
                let val = if expr.contains("loginRedirect") {
                    v2_probe_value(
                        false,
                        turns_srv.load(Ordering::SeqCst),
                        0,
                        Value::Null,
                        Value::Null,
                    )
                } else if expr.contains("return isMentionChipSelected(") {
                    // Editor auto-converted @Geminix into a real inline-chip.
                    json!(true)
                } else if expr.contains("const res = findMentionOption(") {
                    // No popup opened on cold start.
                    json!({ "found": false, "menuVisible": false, "candidates": [] })
                } else if expr.contains("btn.click()") {
                    turns_srv.store(1, Ordering::SeqCst);
                    json!(true)
                } else {
                    json!(true)
                };
                json!({ "result": { "value": val } })
            }
            _ => json!({}),
        })
        .await;

        let cdp = CdpClient::connect(&url, Duration::from_secs(5))
            .await
            .unwrap();
        let selectors = DomSelectors::default();

        selectors
            .send_prompt(&cdp, Some("Geminix"), "Run recon")
            .await
            .unwrap();
        assert_eq!(mouse_clicks.load(Ordering::SeqCst), 0);
        let texts = inserted.lock().unwrap();
        assert_eq!(texts.as_slice(), &["@", "Geminix", " ", "Run recon"]);
    }
}
