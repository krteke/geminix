use super::helpers::walk;
use crate::guard::{ExecutionGuard, HARD_TIMEOUT_MS};
use crate::task_bus::{SubmitTaskRequest, TaskBus, TaskTemplate};
use crate::tools::{
    AgentTools, CodeSearchArgs, McpServer, TaskBinding, ToolOptions, acceptance_guard_timeout_ms,
};
use rmcp::ServerHandler;
use rmcp::model::*;
use std::fs;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tempfile::{TempDir, tempdir};
use tokio_util::sync::CancellationToken;

fn server() -> (TempDir, McpServer) {
    let directory = tempdir().unwrap();
    // The allowlist must live outside --root; the sandbox root is a subdirectory.
    let root = directory.path().join("root");
    fs::create_dir(&root).unwrap();
    let allowlist = directory.path().join("allowlist.toml");
    fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();
    let paths = crate::paths::AppPaths::from_base(&directory.path().join("xdg"));
    let core = AgentTools::new_with_paths(
        &root,
        allowlist,
        false,
        Vec::new(),
        Vec::new(),
        false,
        &paths,
    )
    .unwrap();
    (directory, McpServer::new(core, ExecutionGuard::new()))
}

fn server_with_shell() -> (TempDir, McpServer) {
    let directory = tempdir().unwrap();
    let root = directory.path().join("root");
    fs::create_dir(&root).unwrap();
    let allowlist = directory.path().join("allowlist.toml");
    fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();
    let paths = crate::paths::AppPaths::from_base(&directory.path().join("xdg"));
    let core = AgentTools::new_with_paths(
        &root,
        allowlist,
        false,
        Vec::new(),
        Vec::new(),
        false,
        &paths,
    )
    .unwrap()
    .with_shell_exec(true);
    (directory, McpServer::new(core, ExecutionGuard::new()))
}

#[tokio::test]
async fn non_isolated_readonly_task_blocks_mutation_tools_but_keeps_reads_available() {
    use crate::task_bus::{FinalizeTaskRequest, TaskStatus};
    use crate::tools::{PatchEdit, RollbackLastArgs, SafePatchArgs, ScopedExecArgs, ShellExecArgs};

    let directory = tempdir().unwrap();
    let root = directory.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("note.txt"), "Inspect this read-only content").unwrap();
    let allowlist = directory.path().join("allowlist.toml");
    fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();
    let paths = crate::paths::AppPaths::from_base(&directory.path().join("xdg"));
    let bus = std::sync::Arc::new(
        TaskBus::load_at(&root, directory.path().join("xdg/state/tasks.json")).unwrap(),
    );
    let core = AgentTools::new_with_paths(
        &root,
        allowlist,
        false,
        Vec::new(),
        Vec::new(),
        false,
        &paths,
    )
    .unwrap()
    .with_shell_exec(true)
    .with_task_bus(bus.clone());
    let cancel = CancellationToken::new();

    for (template, label) in [
        (TaskTemplate::Recon, "recon"),
        (TaskTemplate::Review, "review"),
    ] {
        let mut request: SubmitTaskRequest = serde_json::from_value(serde_json::json!({
            "prompt": "Inspect only",
            "template": label
        }))
        .unwrap();
        request.template = Some(template);
        let task = bus.submit_task(request).unwrap();

        assert!(
            core.check_mutation_for_binding(&TaskBinding::default())
                .is_err()
        );

        let patch_err = core
            .safe_patch(
                SafePatchArgs {
                    edits: vec![
                        PatchEdit {
                            path: "note.txt".into(),
                            old_str: "Inspect".into(),
                            new_str: "Mutated".into(),
                            expect: None,
                            expected_sha256: None,
                            create: false,
                        },
                        PatchEdit {
                            path: "new.txt".into(),
                            old_str: String::new(),
                            new_str: "created".into(),
                            expect: None,
                            expected_sha256: None,
                            create: true,
                        },
                    ],
                    verify: None,
                },
                cancel.clone(),
            )
            .await;
        assert!(patch_err.starts_with("[ERROR]"), "{patch_err}");
        assert_eq!(
            fs::read_to_string(root.join("note.txt")).unwrap(),
            "Inspect this read-only content"
        );
        assert!(!root.join("new.txt").exists());

        let rollback_err = core.rollback_last(RollbackLastArgs::default()).await;
        assert!(rollback_err.starts_with("[ERROR]"), "{rollback_err}");

        let scoped_err = core
            .scoped_exec(
                ScopedExecArgs {
                    preset: "cargo_check".into(),
                    args: None,
                    subpath: None,
                    timeout_ms: None,
                },
                cancel.clone(),
            )
            .await;
        assert!(scoped_err.starts_with("[ERROR]"), "{scoped_err}");

        let shell_err = core
            .shell_exec(
                ShellExecArgs {
                    command: "echo should_not_run > ran.txt".into(),
                    subpath: None,
                    shell: None,
                    timeout_ms: None,
                },
                cancel.clone(),
            )
            .await;
        let shell_json: serde_json::Value = serde_json::from_str(&shell_err).unwrap();
        assert!(shell_json["error"].as_str().is_some(), "{shell_err}");
        assert!(!root.join("ran.txt").exists());

        assert!(
            core.code_search(CodeSearchArgs {
                pattern: "Inspect".into(),
                subpath: None,
                glob: None,
                context: Some(0),
                max_hits: Some(1),
            })
            .contains("Inspect")
        );

        bus.finalize_task(
            &task.task_id,
            FinalizeTaskRequest {
                status: TaskStatus::Completed,
                summary: None,
                changed_files: vec![],
                verification: None,
                blockers: vec![],
                questions: vec![],
                risk_points: vec![],
                abort_inflight: false,
                approval_card: false,
            },
        )
        .unwrap();
    }

    let after_done = core
        .safe_patch(
            SafePatchArgs {
                edits: vec![PatchEdit {
                    path: "note.txt".into(),
                    old_str: "Inspect".into(),
                    new_str: "Updated".into(),
                    expect: None,
                    expected_sha256: None,
                    create: false,
                }],
                verify: None,
            },
            cancel,
        )
        .await;
    assert!(after_done.starts_with("[SNAPSHOT]"), "{after_done}");
}

#[test]
fn safe_mode_hides_shell_exec_and_full_mode_exposes_it() {
    let (_directory, safe) = server();
    assert!(!safe.allow_shell_exec());
    let safe_info = safe.get_info();
    assert_eq!(safe_info.protocol_version, ProtocolVersion::V_2025_11_25);
    assert!(
        safe_info
            .instructions
            .as_deref()
            .unwrap()
            .contains("safe mode")
    );
    assert_eq!(safe.supported_protocol_versions().len(), 2);
    let safe_defs = ToolOptions::with_shell_exec(false).definitions();
    assert_eq!(safe_defs.len(), 9);
    assert_eq!(
        safe_defs
            .iter()
            .map(|t| t.name.as_ref())
            .collect::<Vec<_>>(),
        [
            "workspace_snapshot",
            "code_outline",
            "code_search",
            "batch_read",
            "git_diff",
            "safe_patch",
            "file_ops",
            "scoped_exec",
            "rollback_last",
        ]
    );
    assert!(safe.get_tool("shell_exec").is_none());

    let (_directory, full) = server_with_shell();
    assert!(full.allow_shell_exec());
    assert!(
        full.get_info()
            .instructions
            .as_deref()
            .unwrap()
            .contains("full mode")
    );
    let full_defs = ToolOptions::with_shell_exec(true).definitions();
    assert_eq!(full_defs.len(), 10);
    assert_eq!(
        full_defs
            .iter()
            .map(|t| t.name.as_ref())
            .collect::<Vec<_>>(),
        [
            "workspace_snapshot",
            "code_outline",
            "code_search",
            "batch_read",
            "git_diff",
            "safe_patch",
            "file_ops",
            "scoped_exec",
            "shell_exec",
            "rollback_last",
        ]
    );
    assert!(full.get_tool("shell_exec").is_some());

    for (index, tool) in full_defs.iter().enumerate() {
        let wire = serde_json::to_value(tool).unwrap();
        assert_eq!(wire["annotations"]["readOnlyHint"], index < 5);
        assert_eq!(wire["annotations"]["destructiveHint"], index >= 5);
        assert_eq!(wire["inputSchema"]["type"], "object");
        assert_eq!(wire["inputSchema"]["additionalProperties"], false);
    }
}

#[tokio::test]
async fn safe_mode_rejects_direct_shell_exec_without_executing() {
    let (_directory, server) = server();
    let request = CallToolRequestParams::new("shell_exec");
    let error = server
        .guarded_call(request, CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::METHOD_NOT_FOUND);
    assert!(
        error.message.contains("shell_exec is disabled"),
        "{error:?}"
    );
    assert_eq!(server.guard.cancel_all(), 0);
}

#[tokio::test]
async fn abort_cancels_guarded_calls_and_cleans_registry() {
    let (_directory, server) = server();
    let core = server.core();
    let lock = core.mutation.lock().await;
    let running = server.clone();
    let call = tokio::spawn(async move {
        running
            .guarded_call(
                CallToolRequestParams::new("workspace_snapshot"),
                CancellationToken::new(),
            )
            .await
    });
    while server.guard.cancel_all() == 0 {
        tokio::task::yield_now().await;
    }
    let output = serde_json::to_value(ServerResult::from(call.await.unwrap().unwrap())).unwrap();
    assert_eq!(output["isError"], true);
    assert!(
        output["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("cancelled")
    );
    assert_eq!(server.guard.cancel_all(), 0);
    drop(lock);
}

#[tokio::test]
async fn dropped_handler_does_not_leak_guard_registration() {
    let (_directory, server) = server();
    let core = server.core();
    let lock = core.mutation.lock().await;
    let running = server.clone();
    let call = tokio::spawn(async move {
        running
            .guarded_call(
                CallToolRequestParams::new("workspace_snapshot"),
                CancellationToken::new(),
            )
            .await
    });
    while server.next_call.load(Ordering::Relaxed) == 1 {
        tokio::task::yield_now().await;
    }
    tokio::task::yield_now().await;
    call.abort();
    assert!(call.await.unwrap_err().is_cancelled());
    assert_eq!(server.guard.cancel_all(), 0);
    drop(lock);
}

#[tokio::test]
async fn shell_mcp_call_can_run_longer_than_the_ordinary_twenty_second_guard() {
    let (_directory, server) = server_with_shell();
    let mut request = CallToolRequestParams::new("shell_exec");
    request.arguments = Some(
        serde_json::from_value(serde_json::json!({
            "command": "sleep 21; printf 'completed after 20s'",
            "timeout_ms": 25_000,
        }))
        .unwrap(),
    );
    let result = server
        .guarded_call(request, CancellationToken::new())
        .await
        .unwrap();
    let wire = serde_json::to_value(ServerResult::from(result)).unwrap();
    assert_ne!(wire["isError"], true, "{wire}");
    let text = wire["content"][0]["text"].as_str().unwrap();
    let result: serde_json::Value = serde_json::from_str(text).unwrap();
    assert_eq!(result["timed_out"], false, "{text}");
    assert_eq!(result["exit_code"], 0, "{text}");
    assert!(
        result["stdout"]
            .as_str()
            .unwrap()
            .contains("completed after 20s")
    );
    assert_eq!(server.guard.cancel_all(), 0);
}

#[tokio::test]
async fn queued_tool_really_times_out_at_twenty_seconds() {
    let (_directory, server) = server();
    let core = server.core();
    let lock = core.mutation.lock().await;
    let start = Instant::now();
    let output = tokio::time::timeout(
        Duration::from_secs(25),
        server.guarded_call(
            CallToolRequestParams::new("workspace_snapshot"),
            CancellationToken::new(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(start.elapsed() >= Duration::from_millis(HARD_TIMEOUT_MS));
    let wire = serde_json::to_value(ServerResult::from(output)).unwrap();
    assert_eq!(wire["isError"], true);
    assert!(
        wire["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("20000")
    );
    assert_eq!(server.guard.cancel_all(), 0);
    drop(lock);
}

#[test]
fn acceptance_guard_timeout_scales_across_multiple_commands_up_to_one_hour() {
    assert_eq!(acceptance_guard_timeout_ms(180, 1), 210_000);
    assert_eq!(acceptance_guard_timeout_ms(300, 3), 930_000);
    assert_eq!(acceptance_guard_timeout_ms(600, 10), 3_600_000);
}

#[test]
fn code_search_unrestricted_applies_relative_glob_outside_sandbox_root() {
    let directory = tempdir().unwrap();
    let root = directory.path().join("root");
    let external = directory.path().join("external");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(external.join("nested")).unwrap();
    fs::write(
        external.join("nested/hit.rs"),
        "const TARGET_TOKEN: i32 = 42;\n",
    )
    .unwrap();
    fs::write(
        external.join("nested/skip.txt"),
        "const TARGET_TOKEN: i32 = 99;\n",
    )
    .unwrap();

    let allowlist = directory.path().join("allowlist.toml");
    fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();
    let core = AgentTools::new_with_options(&root, allowlist, true, Vec::new()).unwrap();

    let output = core.code_search(CodeSearchArgs {
        pattern: "TARGET_TOKEN".into(),
        subpath: Some(external.to_string_lossy().into_owned()),
        glob: Some("*.rs".into()),
        context: Some(0),
        max_hits: Some(10),
    });
    assert!(output.contains("hit.rs"), "expected hit.rs in: {output}");
    assert!(
        !output.contains("skip.txt"),
        "unexpected skip.txt in: {output}"
    );
}

fn minimal_png(width: u32, height: u32) -> Vec<u8> {
    let mut out = Vec::from(*b"\x89PNG\r\n\x1a\n");
    out.extend_from_slice(&13u32.to_be_bytes());
    out.extend_from_slice(b"IHDR");
    out.extend_from_slice(&width.to_be_bytes());
    out.extend_from_slice(&height.to_be_bytes());
    out.extend_from_slice(&[8, 2, 0, 0, 0]);
    out.extend_from_slice(&[0; 4]);
    out
}

fn minimal_jpeg(sof_marker: u8, width: u16, height: u16) -> Vec<u8> {
    let mut out = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00];
    out.extend_from_slice(&[0xFF, sof_marker, 0x00, 0x0B, 0x08]);
    out.extend_from_slice(&height.to_be_bytes());
    out.extend_from_slice(&width.to_be_bytes());
    out.extend_from_slice(&[0x01, 0x01, 0x11, 0x00, 0xFF, 0xD9]);
    out
}

fn minimal_webp_vp8(width: u16, height: u16) -> Vec<u8> {
    let mut out = vec![0u8; 30];
    out[0..4].copy_from_slice(b"RIFF");
    out[8..12].copy_from_slice(b"WEBP");
    out[12..16].copy_from_slice(b"VP8 ");
    out[23..26].copy_from_slice(&[0x9D, 0x01, 0x2A]);
    out[26..28].copy_from_slice(&(width & 0x3FFF).to_le_bytes());
    out[28..30].copy_from_slice(&(height & 0x3FFF).to_le_bytes());
    out
}

fn minimal_webp_vp8l(width: u32, height: u32) -> Vec<u8> {
    let mut out = vec![0u8; 25];
    out[0..4].copy_from_slice(b"RIFF");
    out[8..12].copy_from_slice(b"WEBP");
    out[12..16].copy_from_slice(b"VP8L");
    out[20] = 0x2F;
    let bits = ((width - 1) & 0x3FFF) | (((height - 1) & 0x3FFF) << 14);
    out[21..25].copy_from_slice(&bits.to_le_bytes());
    out
}

fn minimal_webp_vp8x(width: u32, height: u32) -> Vec<u8> {
    let mut out = vec![0u8; 30];
    out[0..4].copy_from_slice(b"RIFF");
    out[8..12].copy_from_slice(b"WEBP");
    out[12..16].copy_from_slice(b"VP8X");
    let w = width - 1;
    let h = height - 1;
    out[24] = (w & 0xFF) as u8;
    out[25] = ((w >> 8) & 0xFF) as u8;
    out[26] = ((w >> 16) & 0xFF) as u8;
    out[27] = (h & 0xFF) as u8;
    out[28] = ((h >> 8) & 0xFF) as u8;
    out[29] = ((h >> 16) & 0xFF) as u8;
    out
}

fn minimal_gif89a(width: u16, height: u16) -> Vec<u8> {
    let mut out = Vec::from(*b"GIF89a");
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&height.to_le_bytes());
    out.extend_from_slice(&[0, 0, 0]);
    out
}

#[tokio::test]
async fn read_image_gating_formats_limits_and_isolation() {
    use crate::sandbox::ReadRootSpec;
    use crate::tools::{ReadImageArgs, SafePatchArgs, ToolOptions, WorkspaceSnapshotArgs};
    use base64::{Engine, engine::general_purpose::STANDARD};

    let directory = tempdir().unwrap();
    let root = directory.path().join("root");
    let shots = directory.path().join("shots");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&shots).unwrap();
    let allowlist = directory.path().join("allowlist.toml");
    fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();

    // Disabled by default -> omitted from list_tools and rejected with -32601
    assert!(
        ToolOptions::default()
            .definitions()
            .iter()
            .all(|t| t.name != "read_image")
    );
    let (_dir_safe, safe_server) = server();
    let err = safe_server
        .guarded_call(
            CallToolRequestParams::new("read_image"),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::METHOD_NOT_FOUND);

    // Enabled -> listed with readOnlyHint: true
    let enabled_defs = ToolOptions {
        allow_shell_exec: false,
        enable_delegate: false,
        allow_read_image: true,
    }
    .definitions();
    let read_image_def = enabled_defs
        .iter()
        .find(|t| t.name == "read_image")
        .unwrap();
    let wire = serde_json::to_value(read_image_def).unwrap();
    assert_eq!(wire["annotations"]["readOnlyHint"], true);

    let core = AgentTools::new_with_read_options(
        &root,
        &allowlist,
        false,
        vec![allowlist.clone()],
        vec![ReadRootSpec {
            alias: Some("shots".into()),
            path: shots.clone(),
        }],
        false,
    )
    .unwrap()
    .with_read_image(true);

    // Write valid images in both root and @shots
    let png_bytes = minimal_png(320, 240);
    let jpg_sof0 = minimal_jpeg(0xC0, 640, 480);
    let jpg_sof2 = minimal_jpeg(0xC2, 800, 600);
    let webp_vp8 = minimal_webp_vp8(100, 50);
    let webp_vp8l = minimal_webp_vp8l(120, 90);
    let webp_vp8x = minimal_webp_vp8x(1920, 1080);
    let gif_bytes = minimal_gif89a(64, 32);

    fs::write(shots.join("ui.png"), &png_bytes).unwrap();
    fs::write(root.join("base.jpg"), &jpg_sof0).unwrap();
    fs::write(root.join("prog.jpg"), &jpg_sof2).unwrap();
    fs::write(root.join("vp8.webp"), &webp_vp8).unwrap();
    fs::write(root.join("vp8l.webp"), &webp_vp8l).unwrap();
    fs::write(root.join("vp8x.webp"), &webp_vp8x).unwrap();
    fs::write(root.join("anim.gif"), &gif_bytes).unwrap();

    // Large PNG (> 96 KiB base64) to prove bypass of max_response_bytes
    let mut big_png = minimal_png(1024, 1024);
    big_png.resize(120 * 1024, 0xAA);
    fs::write(root.join("big.png"), &big_png).unwrap();

    // Disguised & sensitive files
    fs::write(
        root.join("fake.png"),
        b"<svg xmlns='http://www.w3.org/2000/svg'></svg>",
    )
    .unwrap();
    fs::write(root.join("fake.jpg"), b"<html><body>nope</body></html>").unwrap();
    fs::write(root.join("bmp.bmp"), b"BM\x00\x00\x00\x00").unwrap();
    fs::write(root.join("heic.heic"), b"\x00\x00\x00\x18ftypheic").unwrap();
    fs::write(root.join("plain.txt"), b"hello world").unwrap();
    fs::write(root.join("trunc.png"), b"\x89PNG\r\n\x1a\n").unwrap();
    for sens in [
        ".env",
        ".env.local",
        "id_rsa",
        "cert.pem",
        "secret.key",
        "bundle.p12",
    ] {
        fs::write(shots.join(sens), &png_bytes).unwrap();
    }

    // Verify valid images via MCP server call_tool
    let mcp = McpServer::new(core, ExecutionGuard::new());
    let mut args_map = serde_json::Map::new();
    args_map.insert(
        "path".into(),
        serde_json::Value::String("@shots/ui.png".into()),
    );
    let res = mcp
        .guarded_call(
            CallToolRequestParams::new("read_image").with_arguments(args_map),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let wire_res = serde_json::to_value(ServerResult::from(res)).unwrap();
    assert_eq!(wire_res["isError"], false);
    let content_arr = wire_res["content"].as_array().unwrap();
    assert_eq!(content_arr.len(), 2);
    let meta_text = content_arr[0]["text"].as_str().unwrap();
    assert!(meta_text.contains("@shots/ui.png"), "{meta_text}");
    assert!(meta_text.contains("320x240"), "{meta_text}");
    assert!(meta_text.contains("image/png"), "{meta_text}");
    assert_eq!(content_arr[1]["type"], "image");
    assert_eq!(content_arr[1]["mimeType"], "image/png");
    let b64_data = content_arr[1]["data"].as_str().unwrap();
    assert_eq!(STANDARD.decode(b64_data).unwrap(), png_bytes);

    let cancel = CancellationToken::new();
    let c = mcp.core();
    for (file, expected_mime, expected_dims) in [
        ("base.jpg", "image/jpeg", "640x480"),
        ("prog.jpg", "image/jpeg", "800x600"),
        ("vp8.webp", "image/webp", "100x50"),
        ("vp8l.webp", "image/webp", "120x90"),
        ("vp8x.webp", "image/webp", "1920x1080"),
        ("anim.gif", "image/gif", "64x32"),
        ("big.png", "image/png", "1024x1024"),
    ] {
        let blocks = c
            .read_image_inner(
                ReadImageArgs {
                    path: file.into(),
                    max_bytes: None,
                },
                &cancel,
            )
            .unwrap();
        assert_eq!(blocks.len(), 2);
        let meta_val = serde_json::to_value(&blocks[0]).unwrap();
        let meta = meta_val["text"].as_str().unwrap();
        assert!(meta.contains(expected_mime), "{file}: {meta}");
        assert!(meta.contains(expected_dims), "{file}: {meta}");
    }

    // Reject disguised, unsupported, truncated, and sensitive files
    for bad in [
        "fake.png",
        "fake.jpg",
        "bmp.bmp",
        "heic.heic",
        "plain.txt",
        "trunc.png",
        "@shots/.env",
        "@shots/.env.local",
        "@shots/id_rsa",
        "@shots/cert.pem",
        "@shots/secret.key",
        "@shots/bundle.p12",
    ] {
        assert!(
            c.read_image_inner(
                ReadImageArgs {
                    path: bad.into(),
                    max_bytes: None,
                },
                &cancel,
            )
            .is_err(),
            "expected error for {bad}"
        );
    }

    // max_bytes checks
    assert!(
        c.read_image_inner(
            ReadImageArgs {
                path: "base.jpg".into(),
                max_bytes: Some(0),
            },
            &cancel,
        )
        .is_err()
    );
    assert!(
        c.read_image_inner(
            ReadImageArgs {
                path: "base.jpg".into(),
                max_bytes: Some(8 * 1024 * 1024 + 1),
            },
            &cancel,
        )
        .is_err()
    );
    assert!(
        c.read_image_inner(
            ReadImageArgs {
                path: "big.png".into(),
                max_bytes: Some(1024),
            },
            &cancel,
        )
        .is_err()
    );

    // Security isolation: shell_exec cwd, safe_patch, workspace_snapshot, get_info
    assert!(
        crate::shell::resolve_cwd_with_sandbox(
            &crate::sandbox::SandboxPath::new(&root)
                .unwrap()
                .with_read_roots(vec![ReadRootSpec {
                    alias: Some("shots".into()),
                    path: shots.clone(),
                }])
                .unwrap(),
            Some("@shots"),
        )
        .is_err()
    );
    let patch_out = c
        .safe_patch(
            SafePatchArgs {
                edits: vec![crate::tools::PatchEdit {
                    path: "@shots/new.txt".into(),
                    old_str: String::new(),
                    new_str: "bad".into(),
                    expect: None,
                    expected_sha256: None,
                    create: true,
                }],
                verify: None,
            },
            cancel.clone(),
        )
        .await;
    assert!(patch_out.starts_with("[ERROR]"), "{patch_out}");

    let snap = c.workspace_snapshot(WorkspaceSnapshotArgs::default()).await;
    assert!(snap.contains("@shots"), "{snap}");
    assert!(
        !snap.contains(&shots.to_string_lossy().to_string()),
        "workspace_snapshot leaked raw host path: {snap}"
    );
    let info = mcp.get_info();
    let instr = info.instructions.as_deref().unwrap();
    assert!(instr.contains("@shots"), "{instr}");
    assert!(
        !instr.contains(&shots.to_string_lossy().to_string()),
        "SERVER_INSTRUCTIONS leaked raw host path: {instr}"
    );
}

#[tokio::test]
async fn task_binding_exec_token_and_revocation_barrier_fail_closed_in_guarded_call() {
    use crate::task_bus::TaskStatus;

    let directory = tempdir().unwrap();
    let root = directory.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file.txt"), "hello world\n").unwrap();
    let allowlist = directory.path().join("allowlist.toml");
    fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();
    let paths = crate::paths::AppPaths::from_base(&directory.path().join("xdg"));
    let bus = std::sync::Arc::new(
        TaskBus::load_at(&root, directory.path().join("xdg/state/tasks.json")).unwrap(),
    );
    let core = AgentTools::new_with_paths(
        &root,
        allowlist,
        false,
        Vec::new(),
        Vec::new(),
        false,
        &paths,
    )
    .unwrap()
    .with_task_bus(bus.clone());
    let mcp = McpServer::new(core, ExecutionGuard::new());

    let request: SubmitTaskRequest = serde_json::from_value(serde_json::json!({
        "prompt": "Edit file.txt",
        "template": "build"
    }))
    .unwrap();
    let created = bus.submit_task(request).unwrap();

    let claimed_res = mcp
        .guarded_call(
            CallToolRequestParams::new("get_pending_task").with_arguments(
                serde_json::from_value(serde_json::json!({ "task_id": created.task_id })).unwrap(),
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let claimed_wire = serde_json::to_value(ServerResult::from(claimed_res)).unwrap();
    assert_eq!(claimed_wire["isError"], false, "{claimed_wire}");
    let claimed_payload: serde_json::Value =
        serde_json::from_str(claimed_wire["content"][0]["text"].as_str().unwrap()).unwrap();
    let exec_token = claimed_payload["exec_token"].as_str().unwrap().to_owned();
    assert_eq!(exec_token.len(), 32);

    let before_calls = bus
        .get_task(&created.task_id)
        .unwrap()
        .mcp_heartbeat
        .total_calls_for_task;

    // 1. Wrong exec_token fails closed before touching file or heartbeat.
    let bad_patch = mcp
        .guarded_call(
            CallToolRequestParams::new("safe_patch").with_arguments(
                serde_json::from_value(serde_json::json!({
                    "task_id": created.task_id,
                    "exec_token": "00000000000000000000000000000000",
                    "edits": [{
                        "path": "file.txt",
                        "old_str": "hello",
                        "new_str": "hijacked"
                    }]
                }))
                .unwrap(),
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let bad_wire = serde_json::to_value(ServerResult::from(bad_patch)).unwrap();
    assert_eq!(bad_wire["isError"], true, "{bad_wire}");
    assert_eq!(
        fs::read_to_string(root.join("file.txt")).unwrap(),
        "hello world\n"
    );
    assert_eq!(
        bus.get_task(&created.task_id)
            .unwrap()
            .mcp_heartbeat
            .total_calls_for_task,
        before_calls
    );

    // 2. Valid task_id + exec_token succeeds (and strips binding keys before deny_unknown_fields).
    let good_patch = mcp
        .guarded_call(
            CallToolRequestParams::new("safe_patch").with_arguments(
                serde_json::from_value(serde_json::json!({
                    "task_id": created.task_id,
                    "exec_token": exec_token,
                    "edits": [{
                        "path": "file.txt",
                        "old_str": "hello",
                        "new_str": "updated"
                    }]
                }))
                .unwrap(),
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let good_wire = serde_json::to_value(ServerResult::from(good_patch)).unwrap();
    assert_eq!(good_wire["isError"], false, "{good_wire}");
    assert_eq!(
        fs::read_to_string(root.join("file.txt")).unwrap(),
        "updated world\n"
    );

    // 3. Suspended state blocks both bound and unbound mutations.
    bus.transition_task(
        &created.task_id,
        TaskStatus::AwaitingHuman,
        Some("waiting for approval".into()),
    )
    .unwrap();
    for args in [
        serde_json::json!({
            "task_id": created.task_id,
            "exec_token": exec_token,
            "edits": [{ "path": "file.txt", "old_str": "updated", "new_str": "blocked" }]
        }),
        serde_json::json!({
            "edits": [{ "path": "file.txt", "old_str": "updated", "new_str": "blocked" }]
        }),
    ] {
        let res = mcp
            .guarded_call(
                CallToolRequestParams::new("safe_patch")
                    .with_arguments(serde_json::from_value(args).unwrap()),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let wire = serde_json::to_value(ServerResult::from(res)).unwrap();
        assert_eq!(wire["isError"], true, "{wire}");
    }
    assert_eq!(
        fs::read_to_string(root.join("file.txt")).unwrap(),
        "updated world\n"
    );

    // 4. Cancel arms revocation barrier and blocks both bound and late unbound writes.
    bus.cancel_task(&created.task_id).unwrap();
    for args in [
        serde_json::json!({
            "task_id": created.task_id,
            "exec_token": exec_token,
            "edits": [{ "path": "file.txt", "old_str": "updated", "new_str": "late" }]
        }),
        serde_json::json!({
            "edits": [{ "path": "file.txt", "old_str": "updated", "new_str": "late" }]
        }),
    ] {
        let res = mcp
            .guarded_call(
                CallToolRequestParams::new("safe_patch")
                    .with_arguments(serde_json::from_value(args).unwrap()),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let wire = serde_json::to_value(ServerResult::from(res)).unwrap();
        assert_eq!(wire["isError"], true, "{wire}");
    }
    assert_eq!(
        fs::read_to_string(root.join("file.txt")).unwrap(),
        "updated world\n"
    );
}

#[tokio::test]
async fn report_task_done_stops_acceptance_commands_if_task_is_cancelled_between_steps() {
    use crate::task_bus::TaskStatus;

    let directory = tempdir().unwrap();
    let root = directory.path().join("root");
    fs::create_dir(&root).unwrap();
    let allowlist = directory.path().join("allowlist.toml");
    fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();
    let paths = crate::paths::AppPaths::from_base(&directory.path().join("xdg"));
    let bus = std::sync::Arc::new(
        TaskBus::load_at(&root, directory.path().join("xdg/state/tasks.json")).unwrap(),
    );
    let core = AgentTools::new_with_paths(
        &root,
        allowlist,
        false,
        Vec::new(),
        Vec::new(),
        false,
        &paths,
    )
    .unwrap()
    .with_task_bus(bus.clone());
    let mcp = McpServer::new(core, ExecutionGuard::new());

    let request: SubmitTaskRequest = serde_json::from_value(serde_json::json!({
        "prompt": "Run two acceptance commands",
        "acceptance_commands": ["sleep 0.25", "echo ran > second_cmd_ran.txt"]
    }))
    .unwrap();
    let task = bus.submit_task(request).unwrap();
    bus.claim_pending_task(Some(&task.task_id)).unwrap();

    let cancel_bus = bus.clone();
    let cancel_id = task.task_id.clone();
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        cancel_bus.cancel_task(&cancel_id).unwrap();
    });

    let report_res = mcp
        .guarded_call(
            CallToolRequestParams::new("report_task_done").with_arguments(
                serde_json::from_value(serde_json::json!({
                    "task_id": task.task_id,
                    "status": "completed",
                    "summary": "Done"
                }))
                .unwrap(),
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    canceller.await.unwrap();
    let wire = serde_json::to_value(ServerResult::from(report_res)).unwrap();
    assert_eq!(wire["isError"], true, "{wire}");
    assert!(!root.join("second_cmd_ran.txt").exists());
    assert_eq!(
        bus.get_task(&task.task_id).unwrap().task.status,
        TaskStatus::Cancelled
    );
}

#[tokio::test]
async fn multi_workspace_mcp_routes_reads_patches_and_rollbacks_independently() {
    use crate::workspace::WorkspaceRegistry;

    let directory = tempdir().unwrap();
    let ws_main = directory.path().join("main_repo");
    let ws_lib = directory.path().join("lib_repo");
    fs::create_dir_all(&ws_main).unwrap();
    fs::create_dir_all(&ws_lib).unwrap();
    fs::write(ws_main.join("hello.txt"), "main-v1\n").unwrap();
    fs::write(ws_lib.join("hello.txt"), "lib-v1\n").unwrap();

    let allowlist = directory.path().join("allowlist.toml");
    fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();
    let paths = crate::paths::AppPaths::from_base(&directory.path().join("xdg"));
    let main_tools = AgentTools::new_with_paths(
        &ws_main,
        &allowlist,
        false,
        Vec::new(),
        Vec::new(),
        false,
        &paths,
    )
    .unwrap();
    let lib_tools = AgentTools::new_with_paths(
        &ws_lib,
        &allowlist,
        false,
        Vec::new(),
        Vec::new(),
        false,
        &paths,
    )
    .unwrap();

    let registry = WorkspaceRegistry::new(Some("main"), main_tools).unwrap();
    registry.add(Some("lib"), lib_tools).unwrap();
    let mcp = McpServer::from_registry(
        registry,
        ExecutionGuard::new(),
        crate::tools::ToolOptions::default(),
    );

    // Server info advertises registered workspaces, and schemas expose optional `workspace`.
    let info = mcp.get_info();
    let instructions = info.instructions.unwrap_or_default();
    assert!(
        instructions.contains("main (default)") && instructions.contains("lib"),
        "{instructions}"
    );
    let defs = ToolOptions::with_shell_exec(true).definitions();
    for name in [
        "workspace_snapshot",
        "batch_read",
        "safe_patch",
        "scoped_exec",
    ] {
        let tool = defs.iter().find(|t| t.name == name).unwrap();
        let props = tool
            .input_schema
            .get("properties")
            .unwrap()
            .as_object()
            .unwrap();
        assert!(
            props.contains_key("workspace"),
            "{name} missing workspace schema"
        );
    }

    // workspace_snapshot lists available workspaces and marks active one.
    let snap = mcp
        .guarded_call(
            CallToolRequestParams::new("workspace_snapshot").with_arguments(
                serde_json::from_value(serde_json::json!({ "workspace": "lib" })).unwrap(),
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let snap_text = serde_json::to_value(ServerResult::from(snap)).unwrap()["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        snap_text.contains("[WORKSPACES] active=lib; available: main (default), lib"),
        "{snap_text}"
    );

    // Omitting workspace targets default (`main`); passing `workspace: "lib"` targets `lib`.
    let read_main = mcp
        .guarded_call(
            CallToolRequestParams::new("batch_read").with_arguments(
                serde_json::from_value(serde_json::json!({
                    "items": [{ "path": "hello.txt" }]
                }))
                .unwrap(),
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let main_text =
        serde_json::to_value(ServerResult::from(read_main)).unwrap()["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_owned();
    assert!(main_text.contains("main-v1"), "{main_text}");

    let patch_lib = mcp
        .guarded_call(
            CallToolRequestParams::new("safe_patch").with_arguments(
                serde_json::from_value(serde_json::json!({
                    "workspace": "lib",
                    "edits": [{ "path": "hello.txt", "old_str": "lib-v1", "new_str": "lib-v2" }]
                }))
                .unwrap(),
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let patch_wire = serde_json::to_value(ServerResult::from(patch_lib)).unwrap();
    assert_ne!(patch_wire["isError"], true, "{patch_wire}");
    assert_eq!(
        fs::read_to_string(ws_lib.join("hello.txt")).unwrap(),
        "lib-v2\n"
    );
    assert_eq!(
        fs::read_to_string(ws_main.join("hello.txt")).unwrap(),
        "main-v1\n"
    );

    // Rollback in `lib` restores only `lib`.
    let rb = mcp
        .guarded_call(
            CallToolRequestParams::new("rollback_last").with_arguments(
                serde_json::from_value(serde_json::json!({ "workspace": "lib" })).unwrap(),
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_ne!(
        serde_json::to_value(ServerResult::from(rb)).unwrap()["isError"],
        true
    );
    assert_eq!(
        fs::read_to_string(ws_lib.join("hello.txt")).unwrap(),
        "lib-v1\n"
    );

    // Unknown workspace returns a helpful error listing available workspaces.
    let bad = mcp
        .guarded_call(
            CallToolRequestParams::new("batch_read").with_arguments(
                serde_json::from_value(serde_json::json!({
                    "workspace": "missing",
                    "items": [{ "path": "hello.txt" }]
                }))
                .unwrap(),
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let bad_wire = serde_json::to_value(ServerResult::from(bad)).unwrap();
    assert_eq!(bad_wire["isError"], true, "{bad_wire}");
    let bad_text = bad_wire["content"][0]["text"].as_str().unwrap();
    assert!(
        bad_text.contains("main (default)") && bad_text.contains("lib"),
        "{bad_text}"
    );
}

#[test]
fn walk_entry_removed_after_listing_warns_and_leaves_other_entries_readable() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    let allowlist = temp.path().join("allowlist.toml");
    fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();
    let tools = AgentTools::new(&root, &allowlist).unwrap();
    let removed = root.join("a_removed.rs");
    fs::write(&removed, "fn removed() {}\n").unwrap();
    fs::write(root.join("z_valid.rs"), "fn valid() {}\n").unwrap();
    let entries = walk(tools.root(), tools.sandbox())
        .build()
        .skip(1)
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(entries.len(), 2);
    fs::remove_file(&removed).unwrap();

    let mut output = String::new();
    let readable = entries
        .iter()
        .filter_map(|entry| tools.resolve_walk_entry(entry.path(), &mut output))
        .collect::<Vec<_>>();
    assert_eq!(readable.len(), 1);
    assert_eq!(readable[0].display_path, "z_valid.rs");
    assert!(
        output.starts_with("[walk warning] a_removed.rs: "),
        "{output}"
    );
}

#[test]
fn walk_allows_in_root_symlinks_and_colons_while_blocking_escapes_and_loops() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    let outside = temp.path().join("outside");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&outside).unwrap();
    let allowlist = temp.path().join("allowlist.toml");
    fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();

    fs::create_dir(root.join("real_dir")).unwrap();
    fs::write(root.join("real_dir/inside.rs"), "fn inside() {}\n").unwrap();
    fs::write(root.join("2026:12:22.log"), "colon filename ok\n").unwrap();
    fs::write(outside.join("secret.txt"), "outside\n").unwrap();

    std::os::unix::fs::symlink(root.join("real_dir"), root.join("link_dir")).unwrap();
    std::os::unix::fs::symlink(root.join("real_dir/inside.rs"), root.join("link_file.rs")).unwrap();
    std::os::unix::fs::symlink(&outside, root.join("escape_dir")).unwrap();
    std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("escape_file")).unwrap();
    std::os::unix::fs::symlink(root.join("missing_target"), root.join("dangling")).unwrap();
    std::os::unix::fs::symlink(&root, root.join("real_dir/self_loop")).unwrap();

    let tools = AgentTools::new(&root, &allowlist).unwrap();
    let rel_paths: Vec<String> = walk(tools.root(), tools.sandbox())
        .build()
        .filter_map(Result::ok)
        .filter(|e| e.depth() > 0)
        .map(|e| {
            e.path()
                .strip_prefix(tools.root())
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect();

    assert!(
        rel_paths.contains(&"2026:12:22.log".to_owned()),
        "{rel_paths:?}"
    );
    assert!(
        rel_paths.contains(&"link_file.rs".to_owned()),
        "{rel_paths:?}"
    );
    assert!(
        rel_paths.contains(&"link_dir/inside.rs".to_owned()),
        "{rel_paths:?}"
    );
    assert!(
        !rel_paths
            .iter()
            .any(|p| p.contains("escape") || p.contains("dangling") || p.contains("self_loop")),
        "escaped/dangling/loop symlinks should be filtered out: {rel_paths:?}"
    );
    assert!(tools.resolve_read_path("2026:12:22.log").is_ok());
}

fn assert_schema_is_flat(tool_name: &str, node: &serde_json::Value, path: &str) {
    let Some(obj) = node.as_object() else {
        return;
    };
    for forbidden in ["$schema", "$defs", "$ref", "definitions", "title"] {
        assert!(
            !obj.contains_key(forbidden),
            "tool {tool_name} schema still contains {forbidden} at {path}: {node}"
        );
    }
    if let Some(type_val) = obj.get("type") {
        assert!(
            type_val.is_string(),
            "tool {tool_name} schema has non-scalar type at {path}: {type_val}"
        );
    }
    if let Some(fmt) = obj.get("format").and_then(serde_json::Value::as_str) {
        assert!(
            !fmt.starts_with("uint") && !matches!(fmt, "int" | "int8" | "int16"),
            "tool {tool_name} schema still contains Rust integer format {fmt} at {path}"
        );
    }
    for union_key in ["anyOf", "oneOf"] {
        if let Some(branches) = obj.get(union_key).and_then(serde_json::Value::as_array) {
            let has_null = branches.iter().any(|b| {
                b.as_object()
                    .and_then(|o| o.get("type"))
                    .and_then(serde_json::Value::as_str)
                    == Some("null")
            });
            assert!(
                !has_null,
                "tool {tool_name} schema still contains nullable {union_key} at {path}: {node}"
            );
        }
    }
    for (k, v) in obj {
        assert_schema_is_flat(tool_name, v, &format!("{path}.{k}"));
    }
}

#[test]
fn advertised_tool_schemas_are_flat_and_single_typed() {
    let tools = ToolOptions {
        allow_shell_exec: true,
        enable_delegate: true,
        allow_read_image: true,
    }
    .definitions();
    assert!(!tools.is_empty());
    for tool in &tools {
        let schema = serde_json::Value::Object((*tool.input_schema).clone());
        assert_schema_is_flat(&tool.name, &schema, "$");
    }

    let get_pending = tools
        .iter()
        .find(|t| t.name == "get_pending_task")
        .expect("get_pending_task advertised");
    assert_eq!(
        get_pending
            .annotations
            .as_ref()
            .and_then(|a| a.idempotent_hint),
        Some(true)
    );
}

#[test]
fn normalize_schema_inlines_chained_refs_and_preserves_metadata() {
    let mut schema = serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "RootArgs",
        "type": "object",
        "$defs": {
            "Alias": { "$ref": "#/$defs/Target" },
            "Target": {
                "title": "Target",
                "type": "integer",
                "format": "uint64",
                "minimum": 0
            }
        },
        "properties": {
            "limit": {
                "description": "Maximum number of items",
                "default": 10,
                "anyOf": [
                    { "$ref": "#/$defs/Alias" },
                    { "type": "null" }
                ]
            }
        }
    });

    super::normalize_mcp_input_schema(&mut schema);

    assert_eq!(
        schema,
        serde_json::json!({
            "type": "object",
            "properties": {
                "limit": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Maximum number of items",
                    "default": 10
                }
            }
        })
    );
}

#[test]
fn normalize_schema_preserves_required_nullable_and_collapses_optional_nullable() {
    let mut schema = serde_json::json!({
        "type": "object",
        "required": ["must_have"],
        "properties": {
            "must_have": {
                "type": ["string", "null"]
            },
            "optional_field": {
                "type": ["string", "null"]
            },
            "wildcard": true
        }
    });

    super::normalize_mcp_input_schema(&mut schema);

    assert_eq!(
        schema["properties"]["must_have"]["type"],
        serde_json::json!(["string", "null"])
    );
    assert_eq!(
        schema["properties"]["optional_field"]["type"],
        serde_json::json!("string")
    );
    assert_eq!(
        schema["properties"]["wildcard"],
        serde_json::json!({ "type": "object" })
    );
}

#[test]
fn parse_context_anchor_extracts_line_range() {
    let parsed = super::context_files::parse_context_anchor("src/auth.rs:18-72").unwrap();
    assert_eq!(parsed.path, "src/auth.rs");
    assert_eq!(
        parsed.target,
        super::context_files::ContextTarget::LineRange { start: 18, end: 72 }
    );
}

#[test]
fn parse_context_anchor_extracts_symbol() {
    let parsed =
        super::context_files::parse_context_anchor("src/auth.rs#AuthService::run").unwrap();
    assert_eq!(parsed.path, "src/auth.rs");
    assert_eq!(
        parsed.target,
        super::context_files::ContextTarget::Symbol("AuthService::run".to_owned())
    );
}

#[test]
fn parse_context_anchor_rejects_zero_or_reversed_range() {
    assert!(super::context_files::parse_context_anchor("src/auth.rs:0-4").is_err());
    assert!(super::context_files::parse_context_anchor("src/auth.rs:10-4").is_err());
}

#[test]
fn parse_context_anchor_rejects_parent_dir_traversal() {
    assert!(super::context_files::parse_context_anchor("../secret.txt").is_err());
    assert!(super::context_files::parse_context_anchor("src/../../secret.txt:1-2").is_err());
}

#[test]
fn parse_context_anchor_rejects_combined_symbol_and_range() {
    assert!(super::context_files::parse_context_anchor("src/auth.rs#run:1-5").is_err());
}

#[test]
fn symbol_matcher_ignores_generics_and_matches_unqualified_method() {
    assert!(super::context_files::symbol_matches(
        "AuthService<T>",
        "AuthService"
    ));
    assert!(super::context_files::symbol_matches(
        "AuthService<T>::run",
        "AuthService::run"
    ));
    assert!(super::context_files::symbol_matches(
        "AuthService::run",
        "run"
    ));
    assert!(!super::context_files::symbol_matches(
        "Other::run",
        "AuthService::run"
    ));
    assert!(!super::context_files::symbol_matches("run_all", "run"));
}

#[test]
fn unique_symbol_distinguishes_missing_and_ambiguous_matches() {
    let source = "struct A;\nimpl A { fn run(&self) {} }\nstruct B;\nimpl B { fn run(&self) {} }\nfn unique_fn() {}\n";
    let symbols = crate::symbols::extract(std::path::Path::new("sample.rs"), source);

    assert_eq!(
        super::context_files::unique_symbol(&symbols, "missing").err(),
        Some("symbol_not_found")
    );
    assert_eq!(
        super::context_files::unique_symbol(&symbols, "run").err(),
        Some("symbol_ambiguous")
    );
    assert_eq!(
        super::context_files::unique_symbol(&symbols, "A::run")
            .unwrap()
            .lines,
        (2, 2)
    );
    assert_eq!(
        super::context_files::unique_symbol(&symbols, "unique_fn")
            .unwrap()
            .lines,
        (5, 5)
    );
}

#[test]
fn get_pending_task_inlines_line_range_and_symbol_anchors_with_sha256() {
    let directory = tempdir().unwrap();
    let root = directory.path().join("repo");
    fs::create_dir_all(root.join("src")).unwrap();
    let sample_rs = "pub fn alpha() -> u32 {\n    1\n}\n\npub fn beta() -> u32 {\n    2\n}\n";
    fs::write(root.join("src/lib.rs"), sample_rs).unwrap();
    fs::write(root.join("notes.txt"), "line1\nline2\nline3\nline4\n").unwrap();

    let allowlist = directory.path().join("allowlist.toml");
    fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();
    let paths = crate::paths::AppPaths::from_base(&directory.path().join("xdg"));
    let bus = std::sync::Arc::new(
        TaskBus::load_at(&root, directory.path().join("xdg/state/tasks.json")).unwrap(),
    );
    let core = AgentTools::new_with_paths(
        &root,
        allowlist,
        false,
        Vec::new(),
        Vec::new(),
        false,
        &paths,
    )
    .unwrap()
    .with_task_bus(bus.clone());

    let request: SubmitTaskRequest = serde_json::from_value(serde_json::json!({
        "prompt": "Inspect anchored context",
        "context_files": [
            "src/lib.rs#beta",
            "notes.txt:2-3",
            "notes.txt:99-100",
            "notes.txt#beta",
            "src/lib.rs#missing_sym"
        ]
    }))
    .unwrap();
    let created = bus.submit_task(request).unwrap();

    let raw = core.get_pending_task(crate::tools::GetPendingTaskArgs {
        task_id: Some(created.task_id),
    });
    let payload: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let context = payload["context"].as_array().unwrap();
    assert_eq!(context.len(), 2, "{payload}");

    assert_eq!(context[0]["path"], "src/lib.rs");
    assert_eq!(context[0]["anchor"], "symbol");
    assert_eq!(context[0]["start_line"], 5);
    assert_eq!(context[0]["end_line"], 7);
    assert_eq!(context[0]["text"], "pub fn beta() -> u32 {\n    2\n}");
    assert_eq!(
        context[0]["sha256_prefix"].as_str().unwrap(),
        &crate::read_output::sha256_hex(sample_rs.as_bytes())[..16]
    );

    assert_eq!(context[1]["path"], "notes.txt");
    assert_eq!(context[1]["anchor"], "range");
    assert_eq!(context[1]["start_line"], 2);
    assert_eq!(context[1]["end_line"], 3);
    assert_eq!(context[1]["text"], "line2\nline3");

    let omitted = payload["context_omitted"].as_array().unwrap();
    assert_eq!(omitted.len(), 3, "{payload}");
    assert_eq!(omitted[0]["reason"], "range_out_of_bounds");
    assert_eq!(omitted[1]["reason"], "symbols_unsupported");
    assert_eq!(omitted[2]["reason"], "symbol_not_found");
}

#[test]
fn get_pending_task_allows_up_to_24kib_context_budget_and_truncates_by_line() {
    let directory = tempdir().unwrap();
    let root = directory.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    // 100 lines * ~100 bytes = ~10 KiB (well above legacy 4 KiB cap, within 24 KiB).
    let medium: String = (1..=100)
        .map(|i| format!("line-{i:03}: {}\n", "a".repeat(88)))
        .collect();
    fs::write(root.join("medium.txt"), &medium).unwrap();
    // 200 lines * ~150 bytes = ~30 KiB (exceeds 24 KiB cap -> must binary-search truncate).
    let large: String = (1..=200)
        .map(|i| format!("big-{i:03}: {}\n", "b".repeat(140)))
        .collect();
    fs::write(root.join("large.txt"), &large).unwrap();

    let allowlist = directory.path().join("allowlist.toml");
    fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();
    let paths = crate::paths::AppPaths::from_base(&directory.path().join("xdg"));
    let bus = std::sync::Arc::new(
        TaskBus::load_at(&root, directory.path().join("xdg/state/tasks.json")).unwrap(),
    );
    let core = AgentTools::new_with_paths(
        &root,
        allowlist,
        false,
        Vec::new(),
        Vec::new(),
        false,
        &paths,
    )
    .unwrap()
    .with_task_bus(bus.clone());

    let request: SubmitTaskRequest = serde_json::from_value(serde_json::json!({
        "prompt": "Check 24 KiB budget",
        "context_files": ["medium.txt:1-100", "large.txt:1-200"]
    }))
    .unwrap();
    let created = bus.submit_task(request).unwrap();

    let raw = core.get_pending_task(crate::tools::GetPendingTaskArgs {
        task_id: Some(created.task_id),
    });
    let payload: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let context = payload["context"].as_array().unwrap();
    assert_eq!(context.len(), 2, "{payload}");

    assert_eq!(context[0]["path"], "medium.txt");
    assert_eq!(context[0]["end_line"], 100);
    assert!(context[0]["truncated"].is_null());
    assert!(context[0]["text"].as_str().unwrap().len() > 8 * 1024);

    assert_eq!(context[1]["path"], "large.txt");
    assert_eq!(context[1]["truncated"], true);
    let end_line = context[1]["end_line"].as_u64().unwrap();
    assert!(end_line > 1 && end_line < 200, "{context:?}");
    assert_eq!(
        context[1]["next_start_line"].as_u64().unwrap(),
        end_line + 1
    );
}

fn assert_no_forbidden_schema_keys(value: &serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            for forbidden in ["$schema", "$defs", "$ref", "definitions", "oneOf", "anyOf"] {
                assert!(
                    !map.contains_key(forbidden),
                    "schema must not contain {forbidden}: {value}"
                );
            }
            for child in map.values() {
                assert_no_forbidden_schema_keys(child);
            }
        }
        serde_json::Value::Array(items) => {
            for child in items {
                assert_no_forbidden_schema_keys(child);
            }
        }
        _ => {}
    }
}

fn two_workspace_registry(
    allowlist_a: &str,
    allowlist_b: &str,
) -> (
    TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
    crate::workspace::WorkspaceRegistry,
) {
    let dir = tempdir().unwrap();
    let root_a = dir.path().join("inbox");
    let root_b = dir.path().join("docs");
    fs::create_dir_all(&root_a).unwrap();
    fs::create_dir_all(&root_b).unwrap();
    let al_a = dir.path().join("allowlist_a.toml");
    let al_b = dir.path().join("allowlist_b.toml");
    fs::write(&al_a, allowlist_a).unwrap();
    fs::write(&al_b, allowlist_b).unwrap();
    let paths = crate::paths::AppPaths::from_base(&dir.path().join("xdg"));
    let tools_a = AgentTools::new_with_paths(
        &root_a,
        &al_a,
        false,
        paths.protected_dirs(),
        Vec::new(),
        false,
        &paths,
    )
    .unwrap();
    let tools_b = AgentTools::new_with_paths(
        &root_b,
        &al_b,
        false,
        paths.protected_dirs(),
        Vec::new(),
        false,
        &paths,
    )
    .unwrap();
    let reg = crate::workspace::WorkspaceRegistry::new(Some("inbox"), tools_a).unwrap();
    reg.add(Some("docs"), tools_b).unwrap();
    (dir, root_a, root_b, reg)
}

#[test]
fn file_ops_schema_is_flat_without_oneof_anyof_or_refs() {
    let defs = ToolOptions::with_shell_exec(false).definitions();
    let tool = defs.iter().find(|t| t.name == "file_ops").unwrap();
    let wire = serde_json::to_value(tool).unwrap();
    assert_eq!(wire["annotations"]["readOnlyHint"], false);
    assert_eq!(wire["annotations"]["destructiveHint"], true);
    let schema = &wire["inputSchema"];
    assert_no_forbidden_schema_keys(schema);
    assert_eq!(schema["type"], "object");
    assert!(schema["properties"]["workspace"].is_object());
    assert!(schema["properties"]["ops"].is_object());
    assert!(schema["properties"]["dry_run"].is_object());
    let op_enum = &schema["properties"]["ops"]["items"]["properties"]["op"]["enum"];
    assert_eq!(op_enum, &serde_json::json!(["mkdir", "move", "copy"]));
}

#[tokio::test]
async fn file_ops_moves_and_copies_binary_files_across_registered_workspaces() {
    let base_allowlist = include_str!("../../allowlist.toml");
    let (_dir, inbox, docs, reg) = two_workspace_registry(base_allowlist, base_allowlist);
    let png_bytes: Vec<u8> = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0xFF, 0x00];
    let pdf_bytes: Vec<u8> = b"%PDF-1.7\n\xE2\xE3\xCF\xD3\n".to_vec();
    fs::write(inbox.join("photo.png"), &png_bytes).unwrap();
    fs::write(inbox.join("manual.pdf"), &pdf_bytes).unwrap();

    let result = super::file_ops::execute_file_ops(
        &reg,
        "inbox",
        crate::tools::FileOpsArgs {
            ops: vec![
                crate::tools::FileOp {
                    op: crate::tools::FileOpKind::Mkdir,
                    path: Some("assets/images".into()),
                    from: None,
                    to: None,
                    from_workspace: None,
                    to_workspace: Some("docs".into()),
                    overwrite: false,
                },
                crate::tools::FileOp {
                    op: crate::tools::FileOpKind::Move,
                    path: None,
                    from: Some("photo.png".into()),
                    to: Some("assets/images/photo.png".into()),
                    from_workspace: None,
                    to_workspace: Some("docs".into()),
                    overwrite: false,
                },
                crate::tools::FileOp {
                    op: crate::tools::FileOpKind::Copy,
                    path: None,
                    from: Some("manual.pdf".into()),
                    to: Some("guides/manual.pdf".into()),
                    from_workspace: Some("inbox".into()),
                    to_workspace: Some("docs".into()),
                    overwrite: false,
                },
            ],
            dry_run: false,
        },
        &TaskBinding::default(),
        CancellationToken::new(),
    )
    .await
    .unwrap();

    assert!(result.text.contains("[FILE OPS] 3 operation(s) applied"));
    assert!(
        result
            .text
            .contains("inbox:photo.png -> docs:assets/images/photo.png")
    );
    assert!(!inbox.join("photo.png").exists());
    assert_eq!(
        fs::read(docs.join("assets/images/photo.png")).unwrap(),
        png_bytes
    );
    assert_eq!(fs::read(inbox.join("manual.pdf")).unwrap(), pdf_bytes);
    assert_eq!(fs::read(docs.join("guides/manual.pdf")).unwrap(), pdf_bytes);

    let (_, inbox_tools) = reg.get(Some("inbox")).unwrap();
    let (_, docs_tools) = reg.get(Some("docs")).unwrap();
    assert!(inbox_tools.ledger_summary().contains("last_file_ops:"));
    assert!(docs_tools.ledger_summary().contains("last_file_ops:"));
}

#[tokio::test]
async fn file_ops_cross_workspace_enforces_destination_write_fence_and_sensitive_source() {
    let base_allowlist = include_str!("../../allowlist.toml");
    let fenced_docs =
        base_allowlist.replace("forbidden_paths = []", "forbidden_paths = [\"locked/**\"]");
    let (_dir, inbox, docs, reg) = two_workspace_registry(base_allowlist, &fenced_docs);
    fs::write(inbox.join("note.md"), "hello").unwrap();
    fs::write(inbox.join(".env"), "API_KEY=secret").unwrap();

    let fenced_err = super::file_ops::execute_file_ops(
        &reg,
        "inbox",
        crate::tools::FileOpsArgs {
            ops: vec![crate::tools::FileOp {
                op: crate::tools::FileOpKind::Copy,
                path: None,
                from: Some("note.md".into()),
                to: Some("locked/note.md".into()),
                from_workspace: None,
                to_workspace: Some("docs".into()),
                overwrite: false,
            }],
            dry_run: false,
        },
        &TaskBinding::default(),
        CancellationToken::new(),
    )
    .await
    .err()
    .unwrap();
    assert!(fenced_err.to_string().contains("forbidden"), "{fenced_err}");
    assert!(!docs.join("locked/note.md").exists());

    let sensitive_err = super::file_ops::execute_file_ops(
        &reg,
        "inbox",
        crate::tools::FileOpsArgs {
            ops: vec![crate::tools::FileOp {
                op: crate::tools::FileOpKind::Move,
                path: None,
                from: Some(".env".into()),
                to: Some("harmless.txt".into()),
                from_workspace: None,
                to_workspace: Some("docs".into()),
                overwrite: false,
            }],
            dry_run: false,
        },
        &TaskBinding::default(),
        CancellationToken::new(),
    )
    .await
    .err()
    .unwrap();
    assert!(
        sensitive_err.to_string().contains("sensitive"),
        "{sensitive_err}"
    );
    assert!(inbox.join(".env").exists());
    assert!(!docs.join("harmless.txt").exists());
}

#[tokio::test]
async fn file_ops_cross_workspace_rejects_unknown_workspace_alias() {
    let base_allowlist = include_str!("../../allowlist.toml");
    let (_dir, inbox, _docs, reg) = two_workspace_registry(base_allowlist, base_allowlist);
    fs::write(inbox.join("a.txt"), "hello").unwrap();

    let err = super::file_ops::execute_file_ops(
        &reg,
        "inbox",
        crate::tools::FileOpsArgs {
            ops: vec![crate::tools::FileOp {
                op: crate::tools::FileOpKind::Copy,
                path: None,
                from: Some("a.txt".into()),
                to: Some("a.txt".into()),
                from_workspace: None,
                to_workspace: Some("missing_ws".into()),
                overwrite: false,
            }],
            dry_run: false,
        },
        &TaskBinding::default(),
        CancellationToken::new(),
    )
    .await
    .err()
    .unwrap();
    assert!(err.to_string().contains("unknown workspace"), "{err}");
}

#[tokio::test]
async fn file_ops_cross_workspace_concurrent_opposite_directions_do_not_deadlock() {
    let base_allowlist = include_str!("../../allowlist.toml");
    let (_dir, inbox, docs, reg) = two_workspace_registry(base_allowlist, base_allowlist);
    fs::write(inbox.join("from_inbox.bin"), b"inbox-payload").unwrap();
    fs::write(docs.join("from_docs.bin"), b"docs-payload").unwrap();

    let reg_a = reg.clone();
    let reg_b = reg.clone();
    let task_a = tokio::spawn(async move {
        super::file_ops::execute_file_ops(
            &reg_a,
            "inbox",
            crate::tools::FileOpsArgs {
                ops: vec![crate::tools::FileOp {
                    op: crate::tools::FileOpKind::Move,
                    path: None,
                    from: Some("from_inbox.bin".into()),
                    to: Some("arrived_from_inbox.bin".into()),
                    from_workspace: Some("inbox".into()),
                    to_workspace: Some("docs".into()),
                    overwrite: false,
                }],
                dry_run: false,
            },
            &TaskBinding::default(),
            CancellationToken::new(),
        )
        .await
    });
    let task_b = tokio::spawn(async move {
        super::file_ops::execute_file_ops(
            &reg_b,
            "docs",
            crate::tools::FileOpsArgs {
                ops: vec![crate::tools::FileOp {
                    op: crate::tools::FileOpKind::Move,
                    path: None,
                    from: Some("from_docs.bin".into()),
                    to: Some("arrived_from_docs.bin".into()),
                    from_workspace: Some("docs".into()),
                    to_workspace: Some("inbox".into()),
                    overwrite: false,
                }],
                dry_run: false,
            },
            &TaskBinding::default(),
            CancellationToken::new(),
        )
        .await
    });

    let (res_a, res_b) = tokio::time::timeout(Duration::from_secs(5), async {
        (task_a.await.unwrap(), task_b.await.unwrap())
    })
    .await
    .expect("opposite-direction cross-workspace file_ops must not deadlock");
    assert!(res_a.is_ok(), "{res_a:?}");
    assert!(res_b.is_ok(), "{res_b:?}");
    assert_eq!(
        fs::read(docs.join("arrived_from_inbox.bin")).unwrap(),
        b"inbox-payload"
    );
    assert_eq!(
        fs::read(inbox.join("arrived_from_docs.bin")).unwrap(),
        b"docs-payload"
    );
}
