use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use geminix::paths::AppPaths;
use geminix::task_bus::TaskBus;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct TestServer {
    _dir: TempDir,
    child: Child,
    port: u16,
    key: String,
}

impl TestServer {
    fn spawn(enable_delegate: bool, enable_shell: bool) -> Self {
        let dir = tempdir().unwrap();
        let root = dir.path().join("root");
        fs::create_dir(&root).unwrap();
        let allowlist = dir.path().join("config.toml");
        fs::write(&allowlist, include_str!("../config.toml")).unwrap();
        let key_file = dir.path().join("secret.key");
        let paths = AppPaths::from_base(&dir.path().join("xdg"));
        let port = free_port();

        let mut cmd = Command::new(env!("CARGO_BIN_EXE_geminix"));
        cmd.args([
            "--root",
            root.to_str().unwrap(),
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
            "--config",
            allowlist.to_str().unwrap(),
            "--key-file",
            key_file.to_str().unwrap(),
        ])
        .env("GEMINIX_CONFIG_DIR", &paths.config_dir)
        .env("GEMINIX_DATA_DIR", &paths.data_dir)
        .env("GEMINIX_STATE_DIR", &paths.state_dir)
        .env("GEMINIX_CACHE_DIR", &paths.cache_dir)
        .env("GEMINIX_RUNTIME_DIR", &paths.runtime_dir);
        if enable_delegate {
            cmd.arg("--enable-delegate");
        }
        if enable_shell {
            cmd.arg("--enable-shell-exec");
        }
        let mut child = cmd
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("geminix exited early with {status}");
            }
            if let Ok((200, _)) = http_request(port, "GET", "/health", &[], None) {
                break;
            }
            assert!(Instant::now() < deadline, "server did not become healthy");
            std::thread::sleep(Duration::from_millis(50));
        }
        let key = fs::read_to_string(&key_file).unwrap().trim().to_owned();
        Self {
            _dir: dir,
            child,
            port,
            key,
        }
    }

    fn rpc(&self, method: &str, params: Option<Value>) -> Value {
        let mut payload = json!({ "jsonrpc": "2.0", "id": 1, "method": method });
        if let Some(params) = params {
            payload["params"] = params;
        }
        let body = serde_json::to_string(&payload).unwrap();
        let (status, resp) = http_request(
            self.port,
            "POST",
            &format!("/mcp/{}", self.key),
            &[
                ("Content-Type", "application/json"),
                ("Accept", "application/json, text/event-stream"),
                ("MCP-Protocol-Version", "2025-11-25"),
            ],
            Some(&body),
        )
        .unwrap();
        assert_eq!(status, 200, "{resp}");
        serde_json::from_str(&resp).unwrap()
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn http_request(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> std::io::Result<(u16, String)> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut req = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
    if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")) {
        req.push_str(&format!("Host: 127.0.0.1:{port}\r\n"));
    }
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some(body) = body {
        req.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    } else {
        req.push_str("\r\n");
    }
    stream.write_all(req.as_bytes())?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, rest) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    let body = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        decode_chunked(rest)
    } else {
        rest.to_owned()
    };
    Ok((status, body))
}

fn decode_chunked(mut input: &str) -> String {
    let mut out = String::new();
    while let Some((size_hex, rest)) = input.split_once("\r\n") {
        let size = usize::from_str_radix(size_hex.trim(), 16).unwrap_or(0);
        if size == 0 || rest.len() < size {
            break;
        }
        out.push_str(&rest[..size]);
        input = rest[size..].strip_prefix("\r\n").unwrap_or("");
    }
    out
}
#[test]
fn delegate_flag_controls_tool_count_and_rejects_when_disabled() {
    let safe = TestServer::spawn(false, false);
    let (_, health_body) = http_request(safe.port, "GET", "/health", &[], None).unwrap();
    let health: Value = serde_json::from_str(&health_body).unwrap();
    assert_eq!(health["tools"], 9);
    assert_eq!(health["delegate"], false);
    let tools = safe.rpc("tools/list", None)["result"]["tools"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(tools.len(), 9);
    let denied = safe.rpc(
        "tools/call",
        Some(json!({"name": "get_pending_task", "arguments": {}})),
    );
    assert_eq!(denied["error"]["code"], -32601);

    let full_delegate = TestServer::spawn(true, true);
    let (_, health_body) = http_request(full_delegate.port, "GET", "/health", &[], None).unwrap();
    let health: Value = serde_json::from_str(&health_body).unwrap();
    assert_eq!(health["tools"], 12);
    assert_eq!(health["delegate"], true);
    let tools = full_delegate.rpc("tools/list", None)["result"]["tools"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(tools.len(), 12);
    let get_tool = tools
        .iter()
        .find(|t| t["name"] == "get_pending_task")
        .unwrap();
    assert_eq!(get_tool["annotations"]["readOnlyHint"], true);
    assert_eq!(get_tool["annotations"]["destructiveHint"], false);
    let report_tool = tools
        .iter()
        .find(|t| t["name"] == "report_task_done")
        .unwrap();
    assert_eq!(report_tool["annotations"]["readOnlyHint"], false);
    assert_eq!(report_tool["annotations"]["destructiveHint"], false);
    assert_eq!(report_tool["annotations"]["idempotentHint"], true);
}

#[test]
fn local_tasks_are_protected_by_local_only_and_support_full_lifecycle() {
    let srv = TestServer::spawn(true, false);
    for (k, v) in [
        ("X-Forwarded-For", "1.2.3.4"),
        ("CF-Connecting-IP", "1.2.3.4"),
        ("Origin", "https://evil.example"),
        ("Host", "tunnel.example"),
    ] {
        let (status, _) = http_request(
            srv.port,
            "POST",
            "/local/tasks",
            &[("Content-Type", "application/json"), (k, v)],
            Some(r#"{"prompt":"hi"}"#),
        )
        .unwrap();
        assert_eq!(status, 403, "header {k} must be rejected");
    }

    let (status, body) = http_request(
        srv.port,
        "POST",
        "/local/tasks",
        &[("Content-Type", "application/json")],
        Some(r#"{"prompt":"Build v0.3","constraints":["pure rust"]}"#),
    )
    .unwrap();
    assert_eq!(status, 200, "{body}");
    let task_id = serde_json::from_str::<Value>(&body).unwrap()["task_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let (conflict_status, _) = http_request(
        srv.port,
        "POST",
        "/local/tasks",
        &[("Content-Type", "application/json")],
        Some(r#"{"prompt":"Second task"}"#),
    )
    .unwrap();
    assert_eq!(conflict_status, 409);

    let claimed = srv.rpc(
        "tools/call",
        Some(json!({"name": "get_pending_task", "arguments": {"task_id": task_id}})),
    );
    let claimed_json: Value =
        serde_json::from_str(claimed["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(claimed_json["has_task"], true);
    assert_eq!(claimed_json["task_id"], task_id);

    let (_, snap_body) = http_request(
        srv.port,
        "GET",
        &format!("/local/tasks/{task_id}"),
        &[],
        None,
    )
    .unwrap();
    let snap: Value = serde_json::from_str(&snap_body).unwrap();
    assert_eq!(snap["task"]["status"], "claimed");
    let seq = snap["seq"].as_u64().unwrap();

    let port = srv.port;
    let wait_id = task_id.clone();
    let waiter = std::thread::spawn(move || {
        http_request(
            port,
            "GET",
            &format!("/local/tasks/{wait_id}/wait?timeout_ms=5000&after_seq={seq}"),
            &[],
            None,
        )
        .unwrap()
    });
    std::thread::sleep(Duration::from_millis(60));
    let started = Instant::now();
    let reported = srv.rpc("tools/call", Some(json!({
        "name": "report_task_done",
        "arguments": { "task_id": task_id, "status": "completed", "summary": "Implemented successfully", "changed_files": ["src/task_bus.rs"] }
    })));
    assert!(reported.get("error").is_none(), "{reported}");
    let (wait_status, wait_body) = waiter.join().unwrap();
    assert!(started.elapsed() < Duration::from_millis(500));
    assert_eq!(wait_status, 200);
    let waited: Value = serde_json::from_str(&wait_body).unwrap();
    assert_eq!(waited["task"]["status"], "completed");
    assert_eq!(
        waited["task"]["report"]["summary"],
        "Implemented successfully"
    );

    let (s1, _) = http_request(
        srv.port,
        "POST",
        "/local/tasks",
        &[("Content-Type", "application/json")],
        Some(r#"{"prompt":"Task A"}"#),
    )
    .unwrap();
    assert_eq!(s1, 200);
    let (s2, b2) = http_request(
        srv.port,
        "POST",
        "/local/tasks",
        &[("Content-Type", "application/json")],
        Some(r#"{"prompt":"Task B","force":true}"#),
    )
    .unwrap();
    assert_eq!(s2, 200, "{b2}");
    let task_b = serde_json::from_str::<Value>(&b2).unwrap()["task_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (sc, _) = http_request(
        srv.port,
        "POST",
        &format!("/local/tasks/{task_b}/cancel"),
        &[("Content-Type", "application/json")],
        Some(r#"{"abort_inflight":true}"#),
    )
    .unwrap();
    assert_eq!(sc, 200);
}

#[test]
fn corrupt_tasks_file_fails_closed() {
    let dir = tempdir().unwrap();
    let tasks_dir = dir.path().join("xdg-state");
    fs::create_dir_all(&tasks_dir).unwrap();
    let tasks_file = tasks_dir.join("tasks.json");
    fs::write(&tasks_file, "not-json").unwrap();
    assert!(TaskBus::load_at(dir.path(), &tasks_file).is_err());
}

#[test]
fn local_tasks_are_rejected_when_delegate_disabled_and_finalize_prevents_overwrite() {
    let safe = TestServer::spawn(false, false);
    let (st, _) = http_request(
        safe.port,
        "POST",
        "/local/tasks",
        &[("Content-Type", "application/json")],
        Some(r#"{"prompt":"should be blocked"}"#),
    )
    .unwrap();
    assert_eq!(st, 403);

    let srv = TestServer::spawn(true, false);
    let (s1, b1) = http_request(
        srv.port,
        "POST",
        "/local/tasks",
        &[("Content-Type", "application/json")],
        Some(r#"{"prompt":"Will cancel"}"#),
    )
    .unwrap();
    assert_eq!(s1, 200);
    let tid = serde_json::from_str::<Value>(&b1).unwrap()["task_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (sc, _) = http_request(
        srv.port,
        "POST",
        &format!("/local/tasks/{tid}/cancel"),
        &[("Content-Type", "application/json")],
        Some(r#"{"abort_inflight":false}"#),
    )
    .unwrap();
    assert_eq!(sc, 200);

    // Late report_task_done must NOT overwrite Cancelled task.
    let late = srv.rpc(
        "tools/call",
        Some(json!({
            "name": "report_task_done",
            "arguments": {"task_id": tid, "status": "completed", "summary": "too late"}
        })),
    );
    assert_eq!(late["result"]["isError"], true, "{late}");
    let (_, snap_body) =
        http_request(srv.port, "GET", &format!("/local/tasks/{tid}"), &[], None).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&snap_body).unwrap()["task"]["status"],
        "cancelled"
    );

    // Finalize endpoint transitions to needs_human and clears active_task_id.
    let (s2, b2) = http_request(
        srv.port,
        "POST",
        "/local/tasks",
        &[("Content-Type", "application/json")],
        Some(r#"{"prompt":"Needs human"}"#),
    )
    .unwrap();
    assert_eq!(s2, 200);
    let tid2 = serde_json::from_str::<Value>(&b2).unwrap()["task_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (sf, _) = http_request(
        srv.port,
        "POST",
        &format!("/local/tasks/{tid2}/finalize"),
        &[("Content-Type", "application/json")],
        Some(r#"{"status":"needs_human","summary":"login expired"}"#),
    )
    .unwrap();
    assert_eq!(sf, 200);
    let (_, h_body) = http_request(srv.port, "GET", "/health", &[], None).unwrap();
    assert!(serde_json::from_str::<Value>(&h_body).unwrap()["active_task_id"].is_null());
}

#[test]
fn allowlist_enable_delegate_true_exposes_ten_tools() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("root");
    fs::create_dir(&root).unwrap();
    let allowlist = dir.path().join("config.toml");
    let src =
        include_str!("../config.toml").replace("enable_delegate = false", "enable_delegate = true");
    fs::write(&allowlist, src).unwrap();
    let tools = geminix::tools::AgentTools::new(&root, &allowlist).unwrap();
    assert!(tools.enable_delegate());
    let defs = geminix::tools::ToolOptions {
        allow_shell_exec: false,
        enable_delegate: tools.enable_delegate(),
        allow_read_image: false,
    }
    .definitions();
    assert_eq!(defs.len(), 11);
}

#[test]
fn local_workspace_hot_switch_and_guards() {
    let srv = TestServer::spawn(true, false);
    let (status, get_body) = http_request(srv.port, "GET", "/local/workspace", &[], None).unwrap();
    assert_eq!(status, 200);
    let ws: Value = serde_json::from_str(&get_body).unwrap();
    assert_eq!(ws["fs_mode"], "sandbox");
    assert_eq!(ws["unrestricted_fs"], false);

    // Forwarding header rejected with 403
    let (s_fwd, _) = http_request(
        srv.port,
        "POST",
        "/local/workspace",
        &[
            ("Content-Type", "application/json"),
            ("X-Forwarded-For", "1.2.3.4"),
        ],
        Some("{}"),
    )
    .unwrap();
    assert_eq!(s_fwd, 403);

    // Safe mode rejects switching into directory containing allowlist.toml
    let allowlist_dir = srv._dir.path();
    let payload_bad =
        serde_json::json!({ "root": allowlist_dir.display().to_string() }).to_string();
    let (s_bad, bad_body) = http_request(
        srv.port,
        "POST",
        "/local/workspace",
        &[("Content-Type", "application/json")],
        Some(&payload_bad),
    )
    .unwrap();
    assert_eq!(s_bad, 400, "{bad_body}");

    // Switch to a clean new workspace directory
    let next_root = srv._dir.path().join("root2");
    fs::create_dir_all(&next_root).unwrap();
    fs::write(next_root.join("hello.txt"), "from-root2").unwrap();
    let payload_ok = serde_json::json!({ "root": next_root.display().to_string() }).to_string();
    let (s_ok, ok_body) = http_request(
        srv.port,
        "POST",
        "/local/workspace",
        &[("Content-Type", "application/json")],
        Some(&payload_ok),
    )
    .unwrap();
    assert_eq!(s_ok, 200, "{ok_body}");
    let switched: Value = serde_json::from_str(&ok_body).unwrap();
    assert_eq!(switched["status"], "ok");

    let (_, h_body) = http_request(srv.port, "GET", "/health", &[], None).unwrap();
    let health: Value = serde_json::from_str(&h_body).unwrap();
    assert!(
        health["root"].as_str().unwrap().ends_with("root2"),
        "{health}"
    );
    assert_eq!(health["fs_mode"], "sandbox");

    // Busy guard: active task blocks hot-switching with 409 Conflict
    let (s_sub, _) = http_request(
        srv.port,
        "POST",
        "/local/tasks",
        &[("Content-Type", "application/json")],
        Some(r#"{"prompt":"busy task"}"#),
    )
    .unwrap();
    assert_eq!(s_sub, 200);
    let (s_busy, busy_body) = http_request(
        srv.port,
        "POST",
        "/local/workspace",
        &[("Content-Type", "application/json")],
        Some(&payload_ok),
    )
    .unwrap();
    assert_eq!(s_busy, 409, "{busy_body}");
}

#[test]
fn templates_inject_standardized_instructions_into_get_pending_task() {
    let srv = TestServer::spawn(true, false);
    for (tpl, expected_snippet) in [
        ("recon", "TEMPLATE [recon]"),
        ("build", "TEMPLATE [build]"),
        ("test", "TEMPLATE [test]"),
        ("review", "TEMPLATE [review]"),
    ] {
        let (st, body) = http_request(
            srv.port,
            "POST",
            "/local/tasks",
            &[("Content-Type", "application/json")],
            Some(
                &json!({
                    "prompt": format!("Run {tpl}"),
                    "template": tpl,
                    "acceptance_commands": ["preset:git_readonly"],
                    "force": true
                })
                .to_string(),
            ),
        )
        .unwrap();
        assert_eq!(st, 200, "{body}");
        let tid = serde_json::from_str::<Value>(&body).unwrap()["task_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let claimed = srv.rpc(
            "tools/call",
            Some(json!({"name": "get_pending_task", "arguments": {"task_id": tid}})),
        );
        let payload: Value =
            serde_json::from_str(claimed["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(payload["template"], tpl);
        assert!(
            payload["template_instructions"]
                .as_str()
                .unwrap()
                .contains(expected_snippet),
            "{payload}"
        );
        let reminder = payload["protocol_reminder"].as_str().unwrap();
        assert!(reminder.contains(expected_snippet), "{payload}");
        if matches!(tpl, "recon" | "review") {
            let nonce = payload["nonce"].as_str().unwrap();
            assert_eq!(nonce.len(), 16);
            for delimiter in [
                format!("[[[GL_RESULT_{nonce}]]]"),
                format!("[[[END_GL_RESULT_{nonce}]]]"),
            ] {
                assert!(reminder.contains(&delimiter), "{payload}");
                assert!(
                    payload["template_instructions"]
                        .as_str()
                        .unwrap()
                        .contains(&delimiter)
                );
            }
            assert!(
                !payload.to_string().contains("report_task_done"),
                "{payload}"
            );
            assert!(payload["acceptance_gate_notice"].is_null(), "{payload}");
            let unsolicited = srv.rpc(
                "tools/call",
                Some(json!({
                    "name": "report_task_done",
                    "arguments": {"task_id": tid, "status": "completed", "summary": "attempt"}
                })),
            );
            assert!(
                unsolicited["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("Use the final response format")
            );
        } else {
            assert!(payload.get("nonce").is_none(), "{payload}");
            assert!(reminder.contains("report_task_done"), "{payload}");
            assert!(
                payload["acceptance_gate_notice"]
                    .as_str()
                    .unwrap()
                    .contains("acceptance_commands"),
                "{payload}"
            );
        }
    }
}

#[test]
fn acceptance_gate_rejects_bad_cwd_and_skips_for_failed_or_needs_input() {
    let srv = TestServer::spawn(true, false);
    let (bad_st, _) = http_request(
        srv.port,
        "POST",
        "/local/tasks",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "prompt": "bad cwd",
                "acceptance_cwd": "../escape"
            })
            .to_string(),
        ),
    )
    .unwrap();
    assert_eq!(bad_st, 400);

    for terminal in ["failed", "needs_input"] {
        let (st, body) = http_request(
            srv.port,
            "POST",
            "/local/tasks",
            &[("Content-Type", "application/json")],
            Some(
                &json!({
                    "prompt": format!("skip for {terminal}"),
                    "acceptance_commands": ["preset:nonexistent_preset"],
                    "force": true
                })
                .to_string(),
            ),
        )
        .unwrap();
        assert_eq!(st, 200, "{body}");
        let tid = serde_json::from_str::<Value>(&body).unwrap()["task_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let rep = srv.rpc(
            "tools/call",
            Some(json!({
                "name": "report_task_done",
                "arguments": {
                    "task_id": tid,
                    "status": terminal,
                    "summary": "Skipped gate"
                }
            })),
        );
        assert_ne!(rep["result"]["isError"], true, "{rep}");
        let (_, snap_body) =
            http_request(srv.port, "GET", &format!("/local/tasks/{tid}"), &[], None).unwrap();
        let snap: Value = serde_json::from_str(&snap_body).unwrap();
        assert_eq!(snap["task"]["status"], terminal);
        assert_eq!(snap["task"]["acceptance_attempts"], 0);
    }
}

#[test]
fn acceptance_gate_handles_retry_pass_exhaustion_and_preset_commands() {
    let srv = TestServer::spawn(true, false);
    let root = srv._dir.path().join("root");
    let sub = root.join("sub");
    fs::create_dir_all(&sub).unwrap();
    let git_ok = Command::new("git")
        .arg("init")
        .current_dir(&root)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    assert!(git_ok, "git init failed in test tempdir");

    // 1. Fail once -> remains Running -> fix -> pass on 2nd attempt
    let fail_then_pass_cmd = "test -f ok.txt";
    let (st, body) = http_request(
        srv.port,
        "POST",
        "/local/tasks",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "prompt": "Retry then pass",
                "acceptance_commands": ["preset:git_readonly", fail_then_pass_cmd],
                "acceptance_cwd": "sub",
                "max_acceptance_retries": 3
            })
            .to_string(),
        ),
    )
    .unwrap();
    assert_eq!(st, 200, "{body}");
    let tid = serde_json::from_str::<Value>(&body).unwrap()["task_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let _ = srv.rpc(
        "tools/call",
        Some(json!({"name": "get_pending_task", "arguments": {"task_id": tid}})),
    );

    let first_try = srv.rpc(
        "tools/call",
        Some(json!({
            "name": "report_task_done",
            "arguments": {
                "task_id": tid,
                "status": "completed",
                "summary": "First attempt"
            }
        })),
    );
    assert_eq!(first_try["result"]["isError"], true, "{first_try}");
    let err_text = first_try["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        err_text.contains("ACCEPTANCE GATE FAILED (attempt 1/3)"),
        "{err_text}"
    );
    let (_, snap_body) =
        http_request(srv.port, "GET", &format!("/local/tasks/{tid}"), &[], None).unwrap();
    let snap: Value = serde_json::from_str(&snap_body).unwrap();
    assert_eq!(snap["task"]["status"], "running");
    assert_eq!(snap["task"]["acceptance_attempts"], 1);

    fs::write(sub.join("ok.txt"), "fixed").unwrap();
    let second_try = srv.rpc(
        "tools/call",
        Some(json!({
            "name": "report_task_done",
            "arguments": {
                "task_id": tid,
                "status": "completed",
                "acceptance_attempt": 2,
                "summary": "Fixed and passing",
                "risk_points": ["none"]
            }
        })),
    );
    assert_ne!(second_try["result"]["isError"], true, "{second_try}");
    let (_, snap_body2) =
        http_request(srv.port, "GET", &format!("/local/tasks/{tid}"), &[], None).unwrap();
    let snap2: Value = serde_json::from_str(&snap_body2).unwrap();
    assert_eq!(snap2["task"]["status"], "completed");
    assert_eq!(snap2["task"]["acceptance_attempts"], 2);
    assert_eq!(snap2["task"]["report"]["acceptance_passed"], true);
    assert_eq!(snap2["task"]["report"]["risk_points"][0], "none");

    // 2. Exhaust max_acceptance_retries = 2 -> transitions to Failed
    let always_fail_cmd = "echo boom; exit 2";
    let (st2, body2) = http_request(
        srv.port,
        "POST",
        "/local/tasks",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "prompt": "Exhaust retries",
                "acceptance_commands": [always_fail_cmd],
                "max_acceptance_retries": 2
            })
            .to_string(),
        ),
    )
    .unwrap();
    assert_eq!(st2, 200, "{body2}");
    let tid2 = serde_json::from_str::<Value>(&body2).unwrap()["task_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let r1 = srv.rpc(
        "tools/call",
        Some(json!({
            "name": "report_task_done",
            "arguments": {"task_id": tid2, "status": "completed", "summary": "try 1"}
        })),
    );
    assert_eq!(r1["result"]["isError"], true);
    let r2 = srv.rpc(
        "tools/call",
        Some(json!({
            "name": "report_task_done",
            "arguments": {
                "task_id": tid2,
                "status": "completed",
                "acceptance_attempt": 2,
                "summary": "try 2"
            }
        })),
    );
    assert_eq!(r2["result"]["isError"], true);
    assert!(
        r2["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("ACCEPTANCE GATE EXHAUSTED (2/2)"),
        "{r2}"
    );
    let (_, snap_ex) =
        http_request(srv.port, "GET", &format!("/local/tasks/{tid2}"), &[], None).unwrap();
    let snap_ex: Value = serde_json::from_str(&snap_ex).unwrap();
    assert_eq!(snap_ex["task"]["status"], "failed");
    assert_eq!(snap_ex["task"]["report"]["acceptance_passed"], false);
}

#[test]
fn acceptance_gate_deduplicates_repeated_attempt_without_rerunning_command() {
    let srv = TestServer::spawn(true, false);
    let root = srv._dir.path().join("root");
    let count_file = root.join("runs.log");
    let cmd = "echo run >> runs.log; test -f ok.txt";

    let (st, body) = http_request(
        srv.port,
        "POST",
        "/local/tasks",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "prompt": "Dedup acceptance",
                "acceptance_commands": [cmd],
                "max_acceptance_retries": 2
            })
            .to_string(),
        ),
    )
    .unwrap();
    assert_eq!(st, 200, "{body}");
    let tid = serde_json::from_str::<Value>(&body).unwrap()["task_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // First call (omitted acceptance_attempt defaults to 1) runs command once and fails.
    let first = srv.rpc(
        "tools/call",
        Some(json!({
            "name": "report_task_done",
            "arguments": {"task_id": tid, "status": "completed", "summary": "try 1"}
        })),
    );
    assert_eq!(first["result"]["isError"], true, "{first}");
    let first_payload: Value =
        serde_json::from_str(first["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(first_payload["acceptance_attempt"], 1);
    assert_eq!(first_payload["next_acceptance_attempt"], 2);
    assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 1);

    // Repeating attempt 1 (omitted or explicit 1) replays recorded failure without re-running.
    for extra_args in [
        json!({"task_id": tid, "status": "completed", "summary": "dup omitted"}),
        json!({"task_id": tid, "status": "completed", "acceptance_attempt": 1, "summary": "dup 1"}),
    ] {
        let dup = srv.rpc(
            "tools/call",
            Some(json!({"name": "report_task_done", "arguments": extra_args})),
        );
        assert_eq!(dup["result"]["isError"], true, "{dup}");
        let dup_payload: Value =
            serde_json::from_str(dup["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(dup_payload["acceptance_attempt"], 1);
        assert_eq!(dup_payload["next_acceptance_attempt"], 2);
    }
    assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 1);

    // Fix and submit attempt 2 -> runs command a second time and completes.
    fs::write(root.join("ok.txt"), "ok").unwrap();
    let pass = srv.rpc(
        "tools/call",
        Some(json!({
            "name": "report_task_done",
            "arguments": {
                "task_id": tid,
                "status": "completed",
                "acceptance_attempt": 2,
                "summary": "try 2"
            }
        })),
    );
    assert_ne!(pass["result"]["isError"], true, "{pass}");
    let pass_payload: Value =
        serde_json::from_str(pass["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(pass_payload["acceptance_attempt"], 2);
    assert_eq!(pass_payload["acceptance_passed"], true);
    assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 2);

    // Repeating completed attempt 2 replays success without re-running.
    let dup_pass = srv.rpc(
        "tools/call",
        Some(json!({
            "name": "report_task_done",
            "arguments": {
                "task_id": tid,
                "status": "completed",
                "acceptance_attempt": 2,
                "summary": "dup pass"
            }
        })),
    );
    assert_ne!(dup_pass["result"]["isError"], true, "{dup_pass}");
    assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 2);
}

#[test]
fn acceptance_gate_rejects_zero_and_skipped_attempt_without_running() {
    let srv = TestServer::spawn(true, false);
    let root = srv._dir.path().join("root");
    let marker = root.join("ran.txt");

    let (st, body) = http_request(
        srv.port,
        "POST",
        "/local/tasks",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "prompt": "Invalid attempts",
                "acceptance_commands": ["echo ran > ran.txt"],
                "max_acceptance_retries": 2
            })
            .to_string(),
        ),
    )
    .unwrap();
    assert_eq!(st, 200, "{body}");
    let tid = serde_json::from_str::<Value>(&body).unwrap()["task_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let zero = srv.rpc(
        "tools/call",
        Some(json!({
            "name": "report_task_done",
            "arguments": {
                "task_id": tid,
                "status": "completed",
                "acceptance_attempt": 0,
                "summary": "zero"
            }
        })),
    );
    assert_eq!(zero["result"]["isError"], true, "{zero}");

    let skipped = srv.rpc(
        "tools/call",
        Some(json!({
            "name": "report_task_done",
            "arguments": {
                "task_id": tid,
                "status": "completed",
                "acceptance_attempt": 2,
                "summary": "skip 1"
            }
        })),
    );
    assert_eq!(skipped["result"]["isError"], true, "{skipped}");
    assert!(
        !marker.exists(),
        "invalid attempt must not run acceptance command"
    );
}

#[test]
fn acceptance_gate_replays_exhausted_failure_for_recorded_attempt() {
    let srv = TestServer::spawn(true, false);
    let root = srv._dir.path().join("root");
    let count_file = root.join("exhaust.log");

    let (st, body) = http_request(
        srv.port,
        "POST",
        "/local/tasks",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "prompt": "Exhaust replay",
                "acceptance_commands": ["echo hit >> exhaust.log; exit 3"],
                "max_acceptance_retries": 1
            })
            .to_string(),
        ),
    )
    .unwrap();
    assert_eq!(st, 200, "{body}");
    let tid = serde_json::from_str::<Value>(&body).unwrap()["task_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let first = srv.rpc(
        "tools/call",
        Some(json!({
            "name": "report_task_done",
            "arguments": {"task_id": tid, "status": "completed", "summary": "try 1"}
        })),
    );
    assert_eq!(first["result"]["isError"], true, "{first}");
    assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 1);

    let replay = srv.rpc(
        "tools/call",
        Some(json!({
            "name": "report_task_done",
            "arguments": {
                "task_id": tid,
                "status": "completed",
                "acceptance_attempt": 1,
                "summary": "dup 1"
            }
        })),
    );
    assert_eq!(replay["result"]["isError"], true, "{replay}");
    let replay_payload: Value =
        serde_json::from_str(replay["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(replay_payload["acceptance_attempt"], 1);
    assert!(replay_payload["next_acceptance_attempt"].is_null());
    assert!(
        replay_payload["error"]
            .as_str()
            .unwrap()
            .contains("ACCEPTANCE GATE EXHAUSTED (1/1)"),
        "{replay_payload}"
    );
    assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 1);
}

#[test]
fn multi_workspace_startup_http_management_and_mcp_routing() {
    let dir = tempdir().unwrap();
    let ws_app = dir.path().join("app");
    let ws_lib = dir.path().join("lib");
    let ws_docs = dir.path().join("docs");
    fs::create_dir_all(&ws_app).unwrap();
    fs::create_dir_all(&ws_lib).unwrap();
    fs::create_dir_all(&ws_docs).unwrap();
    fs::write(ws_app.join("tag.txt"), "from-app\n").unwrap();
    fs::write(ws_lib.join("tag.txt"), "from-lib\n").unwrap();
    fs::write(ws_docs.join("tag.txt"), "from-docs\n").unwrap();

    let allowlist = dir.path().join("config.toml");
    fs::write(&allowlist, include_str!("../config.toml")).unwrap();
    let key_file = dir.path().join("secret.key");
    let paths = AppPaths::from_base(&dir.path().join("xdg"));
    let port = free_port();

    let mut child = Command::new(env!("CARGO_BIN_EXE_geminix"))
        .args([
            "--root",
            &format!("app={}", ws_app.display()),
            "--root",
            &format!("lib={}", ws_lib.display()),
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
            "--config",
            allowlist.to_str().unwrap(),
            "--key-file",
            key_file.to_str().unwrap(),
        ])
        .env("GEMINIX_CONFIG_DIR", &paths.config_dir)
        .env("GEMINIX_DATA_DIR", &paths.data_dir)
        .env("GEMINIX_STATE_DIR", &paths.state_dir)
        .env("GEMINIX_CACHE_DIR", &paths.cache_dir)
        .env("GEMINIX_RUNTIME_DIR", &paths.runtime_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("geminix exited early with {status}");
        }
        if let Ok((200, _)) = http_request(port, "GET", "/health", &[], None) {
            break;
        }
        assert!(Instant::now() < deadline, "server did not become healthy");
        std::thread::sleep(Duration::from_millis(50));
    }
    let key = fs::read_to_string(&key_file).unwrap().trim().to_owned();
    let srv = TestServer {
        _dir: dir,
        child,
        port,
        key,
    };

    // 1. /local/workspaces reports both startup workspaces.
    let (st, list_body) = http_request(srv.port, "GET", "/local/workspaces", &[], None).unwrap();
    assert_eq!(st, 200, "{list_body}");
    let list_json: Value = serde_json::from_str(&list_body).unwrap();
    assert_eq!(list_json["default_workspace"], "app");
    assert_eq!(list_json["workspaces"].as_array().unwrap().len(), 2);

    // 2. MCP tools/call routes to `app` by default and `lib` when workspace="lib".
    let read_default = srv.rpc(
        "tools/call",
        Some(json!({
            "name": "batch_read",
            "arguments": { "items": [{ "path": "tag.txt" }] }
        })),
    );
    assert!(
        read_default["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("from-app"),
        "{read_default}"
    );
    let read_lib = srv.rpc(
        "tools/call",
        Some(json!({
            "name": "batch_read",
            "arguments": { "workspace": "lib", "items": [{ "path": "tag.txt" }] }
        })),
    );
    assert!(
        read_lib["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("from-lib"),
        "{read_lib}"
    );

    // 3. Dynamically add a third workspace (`docs`), reject duplicates, and read from it via MCP.
    let add_payload = json!({
        "root": ws_docs.display().to_string(),
        "name": "docs"
    })
    .to_string();
    let (st_add, add_body) = http_request(
        srv.port,
        "POST",
        "/local/workspaces",
        &[("Content-Type", "application/json")],
        Some(&add_payload),
    )
    .unwrap();
    assert_eq!(st_add, 200, "{add_body}");
    let (st_dup, _) = http_request(
        srv.port,
        "POST",
        "/local/workspaces",
        &[("Content-Type", "application/json")],
        Some(&add_payload),
    )
    .unwrap();
    assert_eq!(st_dup, 409);

    let read_docs = srv.rpc(
        "tools/call",
        Some(json!({
            "name": "batch_read",
            "arguments": { "workspace": "docs", "items": [{ "path": "tag.txt" }] }
        })),
    );
    assert!(
        read_docs["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("from-docs"),
        "{read_docs}"
    );

    // 4. POST /local/workspace with an already-registered root promotes it without dropping others.
    let switch_payload = json!({ "root": ws_lib.display().to_string() }).to_string();
    let (st_sw, sw_body) = http_request(
        srv.port,
        "POST",
        "/local/workspace",
        &[("Content-Type", "application/json")],
        Some(&switch_payload),
    )
    .unwrap();
    assert_eq!(st_sw, 200, "{sw_body}");
    let sw_json: Value = serde_json::from_str(&sw_body).unwrap();
    assert_eq!(sw_json["default_workspace"], "lib");
    assert_eq!(sw_json["workspaces"].as_array().unwrap().len(), 3);

    // 5. Switch default via /local/workspaces/default and remove a workspace.
    let (st_def, def_body) = http_request(
        srv.port,
        "POST",
        "/local/workspaces/default",
        &[("Content-Type", "application/json")],
        Some(r#"{"name":"docs"}"#),
    )
    .unwrap();
    assert_eq!(st_def, 200, "{def_body}");
    let read_new_default = srv.rpc(
        "tools/call",
        Some(json!({
            "name": "batch_read",
            "arguments": { "items": [{ "path": "tag.txt" }] }
        })),
    );
    assert!(
        read_new_default["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("from-docs"),
        "{read_new_default}"
    );

    let (st_rm, rm_body) =
        http_request(srv.port, "DELETE", "/local/workspaces/docs", &[], None).unwrap();
    assert_eq!(st_rm, 200, "{rm_body}");
    let rm_json: Value = serde_json::from_str(&rm_body).unwrap();
    assert_eq!(rm_json["default_workspace"], "app");
    assert_eq!(rm_json["workspaces"].as_array().unwrap().len(), 2);

    // Removing the last remaining workspace fails with 400.
    let (st_rm2, _) = http_request(srv.port, "DELETE", "/local/workspaces/lib", &[], None).unwrap();
    assert_eq!(st_rm2, 200);
    let (st_rm_last, _) =
        http_request(srv.port, "DELETE", "/local/workspaces/app", &[], None).unwrap();
    assert_eq!(st_rm_last, 400);
}

#[test]
fn gateway_starts_from_config_workspaces_and_port_without_root_flag() {
    let dir = tempdir().unwrap();
    let ws_app = dir.path().join("app");
    let ws_docs = dir.path().join("docs");
    fs::create_dir_all(&ws_app).unwrap();
    fs::create_dir_all(&ws_docs).unwrap();
    fs::write(ws_app.join("tag.txt"), "from-config-app\n").unwrap();
    fs::write(ws_docs.join("tag.txt"), "from-config-docs\n").unwrap();

    let port = free_port();
    let cfg_path = dir.path().join("config.toml");
    let cfg_src = format!(
        r#"
[gateway]
host = "127.0.0.1"
port = {port}
workspaces = ["app={}", "docs={}"]
"#,
        ws_app.display(),
        ws_docs.display()
    );
    fs::write(&cfg_path, cfg_src).unwrap();
    let key_file = dir.path().join("secret.key");
    let paths = AppPaths::from_base(&dir.path().join("xdg"));

    let mut child = Command::new(env!("CARGO_BIN_EXE_geminix"))
        .args([
            "--config",
            &cfg_path.display().to_string(),
            "--key-file",
            &key_file.display().to_string(),
            "--state-dir",
            &paths.state_dir.display().to_string(),
            "--cache-dir",
            &paths.cache_dir.display().to_string(),
            "--runtime-dir",
            &paths.runtime_dir.display().to_string(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn geminix from config workspaces");

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut ready = None;
    while Instant::now() < deadline {
        if let Ok((200, body)) = http_request(port, "GET", "/health", &[], None) {
            ready = Some(body);
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();

    let body = ready.expect("gateway started from config.toml should become healthy");
    let health: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(health["default_workspace"], "app");
    let names: Vec<&str> = health["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|w| w["name"].as_str())
        .collect();
    assert_eq!(names, vec!["app", "docs"]);
}
