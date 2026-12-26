use super::*;
use axum::http::{HeaderMap, header::HOST};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use tempfile::tempdir;

#[tokio::test]
async fn explicit_empty_root_reaches_exit_one_validation() {
    let cli = Cli::try_parse_from(["geminix", "--root", ""]).unwrap();
    assert_eq!(cli.roots, vec![""]);
    assert!(run(cli).await.is_err());
}

#[test]
fn key_is_256_bit_canonical_persistent_and_rotatable() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("secret.key");
    let first = load_key(&path, false).unwrap();
    let saved = fs::read_to_string(&path).unwrap();
    assert_eq!(saved.trim().len(), 43);
    assert_eq!(URL_SAFE_NO_PAD.decode(saved.trim()).unwrap().len(), 32);
    assert!(load_key(&path, false).unwrap().matches(saved.trim()));
    assert!(!first.matches("wrong-key"));
    assert!(!first.matches(&format!("{}extra", saved.trim())));
    for index in 0..KEY_LENGTH {
        let mut different = first.0;
        different[index] = if different[index] == b'A' { b'B' } else { b'A' };
        assert!(!first.matches(std::str::from_utf8(&different).unwrap()));
    }
    let rotated = load_key(&path, true).unwrap();
    assert!(!rotated.matches(saved.trim()));
    assert!(
        load_key(&path, false)
            .unwrap()
            .matches(fs::read_to_string(&path).unwrap().trim())
    );
}

#[test]
fn invalid_keys_fail_closed_without_overwriting() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("secret.key");
    for bad in [
        "",
        "password",
        &"!".repeat(43),
        &"A".repeat(44),
        &format!("{}B", "A".repeat(42)),
    ] {
        fs::write(&path, bad).unwrap();
        assert!(load_key(&path, false).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), bad);
    }
    assert!(load_key(directory.path(), false).is_err());
}

#[test]
fn local_ops_reject_even_empty_forwarding_headers_and_public_host() {
    let mut headers = HeaderMap::new();
    headers.insert(HOST, "127.0.0.1:3007".parse().unwrap());
    assert!(local_headers(&headers));
    headers.insert(HOST, "[::1]:3007".parse().unwrap());
    assert!(local_headers(&headers));
    headers.insert(HOST, "localhost:3007".parse().unwrap());
    assert!(local_headers(&headers));
    headers.insert(HOST, "127.0.0.1:3007".parse().unwrap());
    for name in [
        "CF-Connecting-IP",
        "X-Forwarded-For",
        "X-Forwarded-Host",
        "X-Real-IP",
        "True-Client-IP",
        "Via",
        "Forwarded",
        "Origin",
    ] {
        let mut forwarded = headers.clone();
        forwarded.insert(
            axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            "".parse().unwrap(),
        );
        assert!(!local_headers(&forwarded));
    }
    headers.insert(HOST, "tunnel.example".parse().unwrap());
    assert!(!local_headers(&headers));
}

#[test]
fn version_flag_outputs_package_version() {
    for flag in ["--version", "-V"] {
        let err = Cli::try_parse_from(["geminix", flag]).err().unwrap();
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayVersion);
        let text = err.to_string();
        assert!(
            text.contains(env!("CARGO_PKG_VERSION")),
            "unexpected version output for {flag}: {text}"
        );
    }
}

async fn send_raw_http(addr: SocketAddr, request: &str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    String::from_utf8_lossy(&buf).into_owned()
}

#[tokio::test]
async fn http_auth_body_limit_and_local_isolation_enforce_policies() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("root");
    fs::create_dir(&root).unwrap();
    let config_path = dir.path().join("config.toml");
    fs::write(&config_path, include_str!("../../config.toml")).unwrap();
    let config = AppConfig::load(&config_path).unwrap();
    let key_file = dir.path().join("secret.key");
    let key = load_key(&key_file, false).unwrap();
    let key_str = std::str::from_utf8(&key.0).unwrap().to_owned();
    let protected = vec![config_path.clone(), key_file.clone()];

    let tools = AgentTools::new_with_options(&root, &config_path, false, protected.clone())
        .unwrap()
        .with_shell_exec(false)
        .with_delegate(false)
        .unwrap();
    let guard = ExecutionGuard::new();
    let registry = WorkspaceRegistry::from_single(tools);
    let manager = Arc::new(WorkspaceManager {
        registry: registry.clone(),
        switch_lock: tokio::sync::Mutex::new(()),
        config_path,
        config,
        key_file_path: key_file,
        allow_shell_exec: false,
        enable_delegate: false,
        allow_read_image: false,
        unrestricted_fs: false,
        protected_paths: protected,
        cli_read_roots: Vec::new(),
        allow_broad_read_root: false,
        no_redact: false,
        redaction_key: None,
        runtime: None,
        paths: AppPaths {
            config_dir: dir.path().join("cfg"),
            data_dir: dir.path().join("data"),
            state_dir: dir.path().join("state"),
            cache_dir: dir.path().join("cache"),
            runtime_dir: dir.path().join("run"),
        },
    });
    let server = McpServer::from_registry(registry, guard, ToolOptions::default());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let shutdown = CancellationToken::new();
    let router = app_with_max_mcp_body(server, manager, key, addr.port(), shutdown.clone(), 2048);
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });

    let port = addr.port();

    // 1. POST /mcp/wrong-key -> 404
    let resp1 = send_raw_http(
            addr,
            &format!(
                "POST /mcp/wrong-key HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nContent-Length: 2\r\n\r\n{{}}"
            ),
        )
        .await;
    assert!(resp1.starts_with("HTTP/1.1 404"), "resp1: {resp1}");

    // 2. GET / and GET /mcp -> 404
    let resp2a = send_raw_http(
        addr,
        &format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert!(resp2a.starts_with("HTTP/1.1 404"), "resp2a: {resp2a}");
    let resp2b = send_raw_http(
        addr,
        &format!("GET /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert!(resp2b.starts_with("HTTP/1.1 404"), "resp2b: {resp2b}");

    // 3. Valid key + invalid MCP-Protocol-Version -> 400
    let resp3 = send_raw_http(
            addr,
            &format!(
                "POST /mcp/{key_str} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nMCP-Protocol-Version: 1999-01-01\r\nContent-Length: 2\r\n\r\n{{}}"
            ),
        )
        .await;
    assert!(resp3.starts_with("HTTP/1.1 400"), "resp3: {resp3}");

    // 4a. Valid key + oversized Content-Length -> 413
    let oversized = "a".repeat(3000);
    let resp4a = send_raw_http(
            addr,
            &format!(
                "POST /mcp/{key_str} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nMCP-Protocol-Version: 2025-11-25\r\nContent-Length: {}\r\n\r\n{oversized}",
                oversized.len()
            ),
        )
        .await;
    assert!(resp4a.starts_with("HTTP/1.1 413"), "resp4a: {resp4a}");

    // 4b. Valid key + oversized chunked body -> 413
    let chunk_hex = format!("{:x}", oversized.len());
    let resp4b = send_raw_http(
            addr,
            &format!(
                "POST /mcp/{key_str} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nMCP-Protocol-Version: 2025-11-25\r\nTransfer-Encoding: chunked\r\n\r\n{chunk_hex}\r\n{oversized}\r\n0\r\n\r\n"
            ),
        )
        .await;
    assert!(resp4b.starts_with("HTTP/1.1 413"), "resp4b: {resp4b}");

    // 5. Valid key + valid initialize -> 200
    let init_body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1.0"}}}"#;
    let resp5 = send_raw_http(
            addr,
            &format!(
                "POST /mcp/{key_str} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nMCP-Protocol-Version: 2025-11-25\r\nContent-Length: {}\r\n\r\n{init_body}",
                init_body.len()
            ),
        )
        .await;
    assert!(resp5.starts_with("HTTP/1.1 200"), "resp5: {resp5}");

    // 6. GET /health isolation checks
    let resp6a = send_raw_http(
            addr,
            &format!(
                "GET /health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Forwarded-For: 1.2.3.4\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
    assert!(resp6a.starts_with("HTTP/1.1 403"), "resp6a: {resp6a}");

    let resp6b = send_raw_http(
        addr,
        "GET /health HTTP/1.1\r\nHost: evil.example\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(resp6b.starts_with("HTTP/1.1 403"), "resp6b: {resp6b}");

    let resp6c = send_raw_http(
        addr,
        &format!("GET /health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert!(resp6c.starts_with("HTTP/1.1 200"), "resp6c: {resp6c}");
    assert!(
        resp6c.contains("\"read_image\":false") && resp6c.contains("\"extra_read_roots_count\":0"),
        "expected read_image and extra_read_roots_count in health: {resp6c}"
    );

    shutdown.cancel();
    server_task.abort();
}

#[test]
fn cli_parses_read_image_and_repeatable_read_roots() {
    let cli = Cli::try_parse_from([
        "geminix",
        "--root",
        ".",
        "--enable-read-image",
        "--allow-broad-read-root",
        "--read-root",
        r"D:\Shots",
        "--read-root",
        r"refs=E:\Refs\UI",
    ])
    .unwrap();
    assert!(cli.enable_read_image);
    assert!(cli.allow_broad_read_root);
    assert_eq!(cli.read_roots, vec![r"D:\Shots", r"refs=E:\Refs\UI"]);
    assert_eq!(
        parse_read_root_arg(&cli.read_roots[0]).unwrap(),
        geminix::sandbox::ReadRootSpec {
            alias: None,
            path: PathBuf::from(r"D:\Shots"),
        }
    );
    assert_eq!(
        parse_read_root_arg(&cli.read_roots[1]).unwrap(),
        geminix::sandbox::ReadRootSpec {
            alias: Some("refs".into()),
            path: PathBuf::from(r"E:\Refs\UI"),
        }
    );
}

#[test]
fn cli_parses_browser_start_options() {
    let cli = Cli::try_parse_from([
        "geminix",
        "browser",
        "start",
        "--cdp-port",
        "9333",
        "--profile-dir",
        "/tmp/custom-profile",
        "--browser",
        "/usr/bin/chromium",
        "--url",
        "https://gemini.google.com/app",
        "--wait-timeout-sec",
        "20",
        "--format",
        "json",
    ])
    .unwrap();
    let Some(Commands::Browser {
        action: BrowserAction::Start(args),
    }) = cli.command
    else {
        panic!("expected browser start subcommand");
    };
    assert_eq!(args.cdp_port, Some(9333));
    assert_eq!(args.profile_dir, Some(PathBuf::from("/tmp/custom-profile")));
    assert_eq!(args.browser, Some(PathBuf::from("/usr/bin/chromium")));
    assert_eq!(args.url.as_deref(), Some("https://gemini.google.com/app"));
    assert_eq!(args.wait_timeout_sec, Some(20));
    assert!(matches!(args.format, BrowserCliFormat::Json));
}

#[tokio::test]
async fn workspace_hot_switch_preserves_cli_read_roots_and_read_image_flags() {
    let dir = tempdir().unwrap();
    let root1 = dir.path().join("root1");
    let root2 = dir.path().join("root2");
    let shots = dir.path().join("shots");
    fs::create_dir_all(&root1).unwrap();
    fs::create_dir_all(&root2).unwrap();
    fs::create_dir_all(&shots).unwrap();
    let config_path = dir.path().join("config.toml");
    fs::write(&config_path, include_str!("../../config.toml")).unwrap();
    let config = AppConfig::load(&config_path).unwrap();
    let key_file = dir.path().join("secret.key");
    let protected = vec![config_path.clone(), key_file.clone()];
    let cli_read_roots = vec![geminix::sandbox::ReadRootSpec {
        alias: Some("shots".into()),
        path: shots,
    }];

    let tools = AgentTools::new_with_read_options(
        &root1,
        &config_path,
        false,
        protected.clone(),
        cli_read_roots.clone(),
        false,
    )
    .unwrap()
    .with_read_image(true);
    assert_eq!(tools.read_root_aliases(), vec!["@shots"]);
    assert!(tools.allow_read_image());

    let registry = WorkspaceRegistry::from_single(tools);
    let manager = WorkspaceManager {
        registry,
        switch_lock: tokio::sync::Mutex::new(()),
        config_path,
        config,
        key_file_path: key_file,
        allow_shell_exec: false,
        enable_delegate: false,
        allow_read_image: true,
        unrestricted_fs: false,
        protected_paths: protected,
        cli_read_roots,
        allow_broad_read_root: false,
        no_redact: false,
        redaction_key: None,
        runtime: None,
        paths: AppPaths {
            config_dir: dir.path().join("cfg"),
            data_dir: dir.path().join("data"),
            state_dir: dir.path().join("state"),
            cache_dir: dir.path().join("cache"),
            runtime_dir: dir.path().join("run"),
        },
    };

    manager.switch_root(&root2).await.unwrap();
    let switched = manager.current_tools();
    assert!(switched.allow_read_image());
    assert_eq!(switched.read_root_aliases(), vec!["@shots"]);
}

#[tokio::test]
async fn suspended_tasks_block_workspace_switch() {
    use geminix::task_bus::{SubmitTaskRequest, TaskStatus};

    let dir = tempdir().unwrap();
    let root1 = dir.path().join("root1");
    let root2 = dir.path().join("root2");
    fs::create_dir_all(&root1).unwrap();
    fs::create_dir_all(&root2).unwrap();
    let config_path = dir.path().join("config.toml");
    fs::write(&config_path, include_str!("../../config.toml")).unwrap();
    let config = AppConfig::load(&config_path).unwrap();
    let key_file = dir.path().join("secret.key");
    let protected = vec![config_path.clone(), key_file.clone()];
    let paths = AppPaths {
        config_dir: dir.path().join("cfg"),
        data_dir: dir.path().join("data"),
        state_dir: dir.path().join("state"),
        cache_dir: dir.path().join("cache"),
        runtime_dir: dir.path().join("run"),
    };
    let tools = AgentTools::new_with_paths(
        &root1,
        &config_path,
        false,
        protected.clone(),
        Vec::new(),
        false,
        &paths,
    )
    .unwrap()
    .with_delegate(true)
    .unwrap();
    let bus = tools.task_bus().unwrap();
    let task = bus
        .submit_task(
            serde_json::from_value::<SubmitTaskRequest>(serde_json::json!({
                "prompt": "Hold workspace while suspended"
            }))
            .unwrap(),
        )
        .unwrap();
    bus.claim_pending_task(Some(&task.task_id)).unwrap();

    let registry = WorkspaceRegistry::from_single(tools);
    let manager = WorkspaceManager {
        registry,
        switch_lock: tokio::sync::Mutex::new(()),
        config_path,
        config,
        key_file_path: key_file,
        allow_shell_exec: false,
        enable_delegate: true,
        allow_read_image: false,
        unrestricted_fs: false,
        protected_paths: protected,
        cli_read_roots: Vec::new(),
        allow_broad_read_root: false,
        no_redact: false,
        redaction_key: None,
        runtime: None,
        paths,
    };

    for suspended in [TaskStatus::AwaitingHuman, TaskStatus::ToolBudgetPaused] {
        bus.transition_task(&task.task_id, suspended, Some("paused".into()))
            .unwrap();
        let (status, _) = manager.switch_root(&root2).await.unwrap_err();
        assert_eq!(status, axum::http::StatusCode::CONFLICT);
    }
}

#[test]
fn cli_parses_repeatable_roots_and_workspace_subcommands() {
    let cli =
        Cli::try_parse_from(["geminix", "--root", "/tmp/main", "--root", "lib=/tmp/lib"]).unwrap();
    assert_eq!(cli.roots, vec!["/tmp/main", "lib=/tmp/lib"]);

    let add = Cli::try_parse_from([
        "geminix",
        "workspace",
        "add",
        "/tmp/extra",
        "--name",
        "extra",
        "--default",
        "--port",
        "3010",
    ])
    .unwrap();
    match add.command {
        Some(Commands::Workspace {
            action:
                WorkspaceAction::Add {
                    path,
                    name,
                    set_default,
                    port,
                },
        }) => {
            assert_eq!(path, PathBuf::from("/tmp/extra"));
            assert_eq!(name.as_deref(), Some("extra"));
            assert!(set_default);
            assert_eq!(port, Some(3010));
        }
        _ => panic!("expected workspace add command"),
    }

    let list = Cli::try_parse_from(["geminix", "workspace", "list"]).unwrap();
    assert!(matches!(
        list.command,
        Some(Commands::Workspace {
            action: WorkspaceAction::List { port: None }
        })
    ));

    let rm = Cli::try_parse_from(["geminix", "workspace", "remove", "extra"]).unwrap();
    assert!(matches!(
        rm.command,
        Some(Commands::Workspace {
            action: WorkspaceAction::Remove { ref name, port: None }
        }) if name == "extra"
    ));

    let def = Cli::try_parse_from(["geminix", "workspace", "default", "lib"]).unwrap();
    assert!(matches!(
        def.command,
        Some(Commands::Workspace {
            action: WorkspaceAction::Default { ref name, port: None }
        }) if name == "lib"
    ));

    let with_cfg = Cli::try_parse_from([
        "geminix",
        "delegate",
        "--config",
        "/tmp/custom.toml",
        "--prompt",
        "hi",
    ])
    .unwrap();
    assert_eq!(with_cfg.config, Some(PathBuf::from("/tmp/custom.toml")));
}

#[tokio::test]
async fn bind_loopback_listener_honors_host_and_rejects_non_loopback() {
    let v4 = bind_loopback_listener("127.0.0.1", 0).await.unwrap();
    assert!(v4.local_addr().unwrap().is_ipv4());

    let local = bind_loopback_listener("localhost", 0).await.unwrap();
    assert!(local.local_addr().unwrap().ip().is_loopback());

    if let Ok(v6) = bind_loopback_listener("::1", 0).await {
        assert!(v6.local_addr().unwrap().is_ipv6());
        assert!(v6.local_addr().unwrap().ip().is_loopback());
    }

    assert!(bind_loopback_listener("0.0.0.0", 0).await.is_err());
    assert!(bind_loopback_listener("::", 0).await.is_err());
}

fn app_with_max_mcp_body(
    server: McpServer,
    manager: Arc<WorkspaceManager>,
    key: SecretKey,
    port: u16,
    shutdown: CancellationToken,
    max_body_bytes: usize,
) -> axum::Router {
    app_with_max_mcp_body_and_supervisor(server, manager, None, key, port, shutdown, max_body_bytes)
}

#[test]
fn control_plane_exposes_only_five_safe_tools_and_never_approve_or_data_tools() {
    let names: Vec<String> = mcp_control::control_tool_definitions()
        .into_iter()
        .map(|t| t.name.into_owned())
        .collect();
    assert_eq!(
        names,
        vec![
            "delegate_start",
            "delegate_wait",
            "delegate_status",
            "delegate_nudge",
            "delegate_cancel",
        ]
    );
    assert!(
        !names
            .iter()
            .any(|n| n.contains("approve") || n.contains("patch"))
    );
}

#[test]
fn cli_task_reasoning_parses_and_conflicts_with_web_model() {
    let cli = Cli::try_parse_from([
        "geminix",
        "delegate",
        "--prompt",
        "Check bug",
        "--task-reasoning",
        "deep",
    ])
    .unwrap();
    let Some(Commands::Delegate(args)) = cli.command else {
        panic!("expected delegate subcommand");
    };
    let reasoning = args.task_reasoning.unwrap();
    assert_eq!(reasoning, geminix::delegate::TaskReasoning::Deep);
    assert_eq!(reasoning.web_model(), "Neon");
    assert_eq!(reasoning.web_model_candidates(), &["Neon"]);
    assert_eq!(
        geminix::delegate::TaskReasoning::Everyday.web_model(),
        "Helium"
    );
    assert_eq!(
        geminix::delegate::TaskReasoning::Everyday.web_model_candidates(),
        &["Helium", "Hydrogen"]
    );

    let conflict = Cli::try_parse_from([
        "geminix",
        "delegate",
        "--prompt",
        "Check bug",
        "--task-reasoning",
        "everyday",
        "--web-model",
        "Neon",
    ]);
    assert!(conflict.is_err());
}
