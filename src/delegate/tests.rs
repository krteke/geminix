use serde_json::Value;
use tempfile::tempdir;

use super::session::{DelegateSession, is_fresh_gemini_app_url};
use super::*;
use crate::task_bus::TaskStatus;

#[test]
fn specific_gemini_chat_url_detection() {
    assert!(is_specific_gemini_chat_url(
        "https://gemini.google.com/app/9f3eb000901ad530"
    ));
    assert!(is_specific_gemini_chat_url(
        "https://gemini.google.com/u/1/app/9f3eb000901ad530?hl=en"
    ));
    assert!(!is_specific_gemini_chat_url(
        "https://gemini.google.com/app"
    ));
    assert!(!is_specific_gemini_chat_url(
        "https://gemini.google.com/app/"
    ));
    assert!(!is_specific_gemini_chat_url(
        "https://gemini.google.com/app?hl=en"
    ));
    assert!(!is_specific_gemini_chat_url(
        "https://gemini.google.com/u/1/app"
    ));
    assert!(!is_specific_gemini_chat_url(
        "https://example.com/app/9f3eb000901ad530"
    ));
    assert!(!is_specific_gemini_chat_url("about:blank"));

    assert!(is_fresh_gemini_app_url("https://gemini.google.com/app"));
    assert!(is_fresh_gemini_app_url("https://gemini.google.com/app/"));
    assert!(is_fresh_gemini_app_url(
        "https://gemini.google.com/app?hl=en"
    ));
    assert!(is_fresh_gemini_app_url("https://gemini.google.com/u/0/app"));
    assert!(is_fresh_gemini_app_url(
        "https://gemini.google.com/u/2/app/?hl=en"
    ));
    assert!(!is_fresh_gemini_app_url(
        "https://gemini.google.com/app/9f3eb000901ad530"
    ));
    assert!(!is_fresh_gemini_app_url(
        "https://gemini.google.com/u/1/app/9f3eb000901ad530"
    ));
    assert!(!is_fresh_gemini_app_url("https://example.com/app"));
    assert!(!is_fresh_gemini_app_url("about:blank"));
}

#[test]
fn session_file_round_trip_preserves_fields() {
    let dir = tempdir().unwrap();
    let session = DelegateSession {
        target_id: "TAB_1".into(),
        chat_url: "https://gemini.google.com/app/9f3eb000901ad530".into(),
        mentioned_app: Some("geminix".into()),
        ui_mode: Some("task".into()),
        web_model: Some("Hydrogen".into()),
        updated_at: "t0".into(),
    };
    let session_file = dir.path().join("delegate-session.json");
    session.save_to(&session_file).unwrap();
    let reloaded = DelegateSession::load_from(&session_file).unwrap();
    assert_eq!(reloaded.target_id, session.target_id);
    assert_eq!(reloaded.chat_url, session.chat_url);
    assert_eq!(reloaded.mentioned_app, session.mentioned_app);
    assert_eq!(reloaded.ui_mode, session.ui_mode);
    assert_eq!(reloaded.web_model, session.web_model);
    assert_eq!(reloaded.updated_at, session.updated_at);
}

#[test]
fn refined_exit_codes_and_reasons_cover_all_states() {
    assert_eq!(exit_code_for_status(TaskStatus::Completed), 0);
    assert_eq!(exit_code_for_status(TaskStatus::Failed), 2);
    assert_eq!(exit_code_for_status(TaskStatus::NeedsInput), 3);
    assert_eq!(exit_code_for_status(TaskStatus::NeedsHuman), 4);
    assert_eq!(exit_code_for_status(TaskStatus::TimedOut), 5);
    assert_eq!(exit_code_for_status(TaskStatus::Cancelled), 6);
    assert_eq!(exit_code_for_status(TaskStatus::CompletedUnreported), 7);
    assert_eq!(
        exit_reason_for_status(TaskStatus::AwaitingHuman),
        "awaiting_human"
    );
    assert_eq!(
        exit_reason_for_status(TaskStatus::ToolBudgetPaused),
        "tool_budget_paused"
    );

    assert_eq!(DelegateErrorKind::LocalError.exit_code(), 1);
    assert_eq!(DelegateErrorKind::GatewayUnreachable.exit_code(), 10);
    assert_eq!(DelegateErrorKind::WorkspaceConflict.exit_code(), 11);
    assert_eq!(DelegateErrorKind::CdpUnavailable.exit_code(), 12);
    assert_eq!(DelegateErrorKind::GateMismatch.exit_code(), 13);
    assert_eq!(exit_reason_for_code(14), "review_rejected");
}

#[test]
fn parses_candidate_models_review_findings_and_batch_priority() {
    let parsed =
        parse_web_model_candidates(&["Hydrogen, Pro".into(), "pro".into(), " , Thinking ".into()]);
    assert_eq!(parsed, vec!["Hydrogen", "Pro", "Thinking"]);

    let (v1, b1, w1) = parse_review_findings(
        "[BLOCKER] Race condition\n[WARNING] Missing doc\nVERDICT: CHANGES_REQUESTED",
    );
    assert_eq!(v1.as_deref(), Some("CHANGES_REQUESTED"));
    assert_eq!(b1, 1);
    assert_eq!(w1, 1);

    let (v2, b2, w2) = parse_review_findings("[NIT] Minor naming\nVERDICT: APPROVE");
    assert_eq!(v2.as_deref(), Some("APPROVE"));
    assert_eq!(b2, 0);
    assert_eq!(w2, 0);

    let (v3, _, _) = parse_review_findings("**VERDICT: APPROVE**");
    assert_eq!(v3.as_deref(), Some("APPROVE"));

    let (v4, _, _) = parse_review_findings("### VERDICT: CHANGES_REQUESTED");
    assert_eq!(v4.as_deref(), Some("CHANGES_REQUESTED"));

    let (v5, _, _) =
        parse_review_findings("There are no CHANGES_REQUESTED and I cannot APPROVE yet.");
    assert_eq!(v5, None);

    let (v6, _, _) = parse_review_findings("Do not APPROVE; please address the nits.");
    assert_eq!(v6, None);

    let (v7, b7, w7) = parse_review_findings(
        "Findings:\n- No [BLOCKER] or [WARNING] issues found.\n- [NIT] Minor wording.\n```\n[BLOCKER] inside code block\n```\nVERDICT: APPROVE",
    );
    assert_eq!(v7.as_deref(), Some("APPROVE"));
    assert_eq!(b7, 0);
    assert_eq!(w7, 0);

    let (v8, b8, w8) = parse_review_findings(
        "1. **[BLOCKER]** Real issue\n- [WARNING] Minor risk\nVERDICT: CHANGES_REQUESTED",
    );
    assert_eq!(v8.as_deref(), Some("CHANGES_REQUESTED"));
    assert_eq!(b8, 1);
    assert_eq!(w8, 1);

    assert_eq!(aggregate_batch_exit_code(&[0, 0]), 0);
    assert_eq!(aggregate_batch_exit_code(&[0, 2, 14, 13, 4]), 4);
    assert_eq!(aggregate_batch_exit_code(&[6, 7, 3, 5, 2, 14]), 14);

    let huge_batch = BatchDelegateReport {
        batch_id: "batch_big".into(),
        status: "failed".into(),
        exit_code: 2,
        exit_reason: "failed".into(),
        total: 2,
        succeeded: 1,
        failed: 1,
        skipped: 0,
        duration_ms: 100,
        report_path: Some("D:/ws/.mcp-trash/reports/batch_big.json".into()),
        items: (0..10)
            .map(|idx| BatchItemCompact {
                id: format!("item_{idx}"),
                index: idx,
                task_id: Some(format!("task_{idx}")),
                status: "completed".into(),
                exit_code: 0,
                exit_reason: "completed".into(),
                duration_ms: 10,
                report_path: Some(format!("D:/ws/.mcp-trash/reports/task_{idx}.json")),
                summary: Some("S".repeat(1000)),
            })
            .collect(),
    };
    let encoded = huge_batch.to_bounded_json(3072);
    assert!(encoded.len() <= 3072, "len={}", encoded.len());
    let val: Value = serde_json::from_str(&encoded).unwrap();
    assert_eq!(val["batch_id"], "batch_big");
    assert_eq!(val["exit_code"], 2);
}

#[test]
fn parses_and_clamps_ready_timeout_secs() {
    use super::watchdog::parse_ready_timeout_secs;
    assert_eq!(parse_ready_timeout_secs(None), 60);
    assert_eq!(parse_ready_timeout_secs(Some("")), 60);
    assert_eq!(parse_ready_timeout_secs(Some("invalid")), 60);
    assert_eq!(parse_ready_timeout_secs(Some("0")), 1);
    assert_eq!(parse_ready_timeout_secs(Some("45")), 45);
    assert_eq!(parse_ready_timeout_secs(Some("999")), 300);
}

#[test]
fn preflight_workspace_checks_containment_subdirs_and_switch_flags() {
    use super::session::HealthResponse;

    let root = tempdir().unwrap();
    let subdir = root.path().join("crates").join("app");
    fs::create_dir_all(&subdir).unwrap();
    let outside = tempdir().unwrap();

    let health = HealthResponse {
        status: "ok".into(),
        version: Some("0.8.0".into()),
        tools: Some(10),
        delegate: Some(true),
        redaction: Some(true),
        root: Some(root.path().display().to_string()),
        workspaces: Vec::new(),
        fs_mode: Some("sandbox".into()),
        unrestricted_fs: Some(false),
    };

    // Subdirectory inside root sets is_subdir and auto_acceptance_cwd.
    let sub_plan = health
        .preflight_workspace(Some(&subdir), false, false)
        .unwrap();
    assert!(sub_plan.preflight.is_subdir);
    assert!(!sub_plan.preflight.will_switch);
    assert_eq!(sub_plan.auto_acceptance_cwd.as_deref(), Some("crates/app"));

    // Outside root without override fails with WorkspaceConflict (exit 11).
    let err = health
        .preflight_workspace(Some(outside.path()), false, false)
        .unwrap_err();
    assert_eq!(err.kind, DelegateErrorKind::WorkspaceConflict);
    assert_eq!(err.kind.exit_code(), EXIT_WORKSPACE_CONFLICT);

    // Outside root with auto_switch_workspace schedules hot-switch.
    let switch_plan = health
        .preflight_workspace(Some(outside.path()), true, false)
        .unwrap();
    assert!(switch_plan.preflight.will_switch);
    assert_eq!(
        switch_plan.will_switch_to,
        Some(fs::canonicalize(outside.path()).unwrap())
    );

    // Outside root with allow_cross_root succeeds without switching.
    let cross_plan = health
        .preflight_workspace(Some(outside.path()), false, true)
        .unwrap();
    assert!(!cross_plan.preflight.will_switch);
    assert!(cross_plan.will_switch_to.is_none());

    // Unrestricted fs skips containment rejection.
    let mut unrestricted = health.clone();
    unrestricted.fs_mode = Some("unrestricted".into());
    unrestricted.unrestricted_fs = Some(true);
    let unrestricted_plan = unrestricted
        .preflight_workspace(Some(outside.path()), false, false)
        .unwrap();
    assert!(!unrestricted_plan.preflight.will_switch);
    assert!(unrestricted_plan.preflight.unrestricted_fs);

    // Secondary registered workspace subdir switches to the registered workspace root and sets auto_acceptance_cwd.
    let sec_sub = outside.path().join("packages").join("web");
    fs::create_dir_all(&sec_sub).unwrap();
    let mut multi = health.clone();
    multi.workspaces = vec![
        crate::workspace::WorkspaceEntry {
            name: "main".into(),
            root: root.path().display().to_string(),
            is_default: true,
        },
        crate::workspace::WorkspaceEntry {
            name: "extra".into(),
            root: outside.path().display().to_string(),
            is_default: false,
        },
    ];
    let sec_plan = multi
        .preflight_workspace(Some(&sec_sub), true, false)
        .unwrap();
    assert!(sec_plan.preflight.will_switch);
    assert!(sec_plan.preflight.is_subdir);
    assert_eq!(
        sec_plan.will_switch_to,
        Some(fs::canonicalize(outside.path()).unwrap())
    );
    assert_eq!(
        sec_plan.auto_acceptance_cwd.as_deref(),
        Some("packages/web")
    );

    let sec_err = multi
        .preflight_workspace(Some(&sec_sub), false, false)
        .unwrap_err();
    assert_eq!(sec_err.kind, DelegateErrorKind::WorkspaceConflict);
    assert!(sec_err.message.contains("extra"), "{}", sec_err.message);
}

#[test]
fn tab_lease_reconcile_startup_downgrades_busy_and_suspended_to_dirty() {
    use super::tab_lease::{TabLease, TabLeaseState, TabLeaseStore};
    use crate::runtime_state::RuntimeState;
    use std::sync::Arc;

    let dir = tempdir().unwrap();
    let rt =
        Arc::new(RuntimeState::open(&dir.path().join("state"), &dir.path().join("hooks")).unwrap());
    let ws = dir.path().join("ws");
    fs::create_dir(&ws).unwrap();
    let make_lease = |id: &str, task: Option<&str>, state: TabLeaseState| TabLease {
        target_id: id.into(),
        cdp_port: 9222,
        chat_url: format!("https://gemini.google.com/app/{id}"),
        task_id: task.map(str::to_owned),
        workspace_root: ws.clone(),
        isolation_branch: task.map(|t| format!("geminix/{t}")),
        mentioned_app: Some("geminix".into()),
        ui_mode: Some("task".into()),
        web_model: Some("Pro".into()),
        state,
        leased_at: "2026-12-13T00:00:00.000Z".into(),
        updated_at: "2026-12-13T00:00:00.000Z".into(),
    };
    rt.set_tab_leases(&[
        make_lease("tab-busy", Some("task_1"), TabLeaseState::Busy),
        make_lease("tab-susp", Some("task_2"), TabLeaseState::Suspended),
        make_lease("tab-idle", None, TabLeaseState::Idle),
    ])
    .unwrap();

    let store = TabLeaseStore::new(Some(Arc::clone(&rt)));
    let mut crashed = store.reconcile_startup();
    crashed.sort();
    assert_eq!(crashed, vec!["task_1".to_owned(), "task_2".to_owned()]);

    let snap = store.snapshot();
    assert_eq!(snap.len(), 3);
    for lease in &snap {
        match lease.target_id.as_str() {
            "tab-busy" | "tab-susp" => {
                assert_eq!(lease.state, TabLeaseState::Dirty);
                assert!(lease.task_id.is_none());
                assert!(lease.isolation_branch.is_none());
            }
            "tab-idle" => {
                assert_eq!(lease.state, TabLeaseState::Idle);
                assert!(lease.task_id.is_none());
            }
            other => panic!("unexpected target {other}"),
        }
    }
    let persisted = rt.tab_leases().unwrap();
    assert_eq!(persisted.len(), 3);
    assert!(
        persisted
            .iter()
            .filter(|l| l.target_id != "tab-idle")
            .all(|l| l.state == TabLeaseState::Dirty && l.task_id.is_none())
    );
}

#[tokio::test]
async fn tab_lease_continue_conflicts_when_busy_and_isolate_preserves_legacy_session() {
    use super::session::DelegateSession;
    use super::tab_lease::{TabAcquireParams, TabLease, TabLeaseState, TabLeaseStore};
    use crate::cdp::CdpTarget;
    use crate::gemini_dom::DomSelectors;
    use crate::paths::AppPaths;
    use crate::runtime_state::RuntimeState;
    use std::sync::Arc;

    let dir = tempdir().unwrap();
    let paths = AppPaths::from_base(&dir.path().join("xdg"));
    let ws = dir.path().join("ws");
    fs::create_dir(&ws).unwrap();
    let rt =
        Arc::new(RuntimeState::open(&dir.path().join("state"), &dir.path().join("hooks")).unwrap());
    let legacy = DelegateSession {
        target_id: "TAB_1".into(),
        chat_url: "https://gemini.google.com/app/chat_a".into(),
        mentioned_app: Some("geminix".into()),
        ui_mode: Some("task".into()),
        web_model: Some("Pro".into()),
        updated_at: "2026-12-13T00:00:00.000Z".into(),
    };
    legacy.save_for_workspace(Some(&paths), &ws).unwrap();
    rt.set_tab_leases(&[TabLease {
        target_id: "TAB_1".into(),
        cdp_port: 9222,
        chat_url: "https://gemini.google.com/app/chat_a".into(),
        task_id: None,
        workspace_root: fs::canonicalize(&ws).unwrap(),
        isolation_branch: None,
        mentioned_app: Some("geminix".into()),
        ui_mode: Some("task".into()),
        web_model: Some("Pro".into()),
        state: TabLeaseState::Idle,
        leased_at: "2026-12-13T00:00:00.000Z".into(),
        updated_at: "2026-12-13T00:00:00.000Z".into(),
    }])
    .unwrap();

    let store = Arc::new(TabLeaseStore::new(Some(rt)));
    assert!(store.reconcile_startup().is_empty());

    let targets = vec![CdpTarget {
        id: "TAB_1".into(),
        target_type: "page".into(),
        title: "Gemini".into(),
        url: "https://gemini.google.com/app/chat_a".into(),
        web_socket_debugger_url: Some("ws://127.0.0.1:9222/devtools/page/TAB_1".into()),
    }];

    // First --continue succeeds and locks TAB_1 as Busy.
    let first = Arc::clone(&store)
        .acquire_for_task(TabAcquireParams {
            cdp_port: 9222,
            targets: targets.clone(),
            selectors: DomSelectors::default(),
            task_id: "task_iso".into(),
            workspace_root: ws.clone(),
            continue_chat: true,
            isolation_branch: Some("geminix/task_iso".into()),
            mention: Some("geminix".into()),
            persist_legacy_session: false,
            paths: Some(paths.clone()),
        })
        .await
        .unwrap();
    assert_eq!(first.target.id, "TAB_1");
    assert!(first.skip_mention);
    assert_eq!(
        store.tab_state_for_task("task_iso"),
        Some(TabLeaseState::Busy)
    );

    // Concurrent --continue on the same Busy tab is rejected with WorkspaceConflict.
    let conflict = Arc::clone(&store)
        .acquire_for_task(TabAcquireParams {
            cdp_port: 9222,
            targets: targets.clone(),
            selectors: DomSelectors::default(),
            task_id: "task_conflict".into(),
            workspace_root: ws.clone(),
            continue_chat: true,
            isolation_branch: None,
            mention: Some("geminix".into()),
            persist_legacy_session: true,
            paths: Some(paths.clone()),
        })
        .await
        .err()
        .expect("concurrent --continue must fail");
    assert_eq!(conflict.kind, DelegateErrorKind::WorkspaceConflict);

    // Finishing isolated run (persist_legacy_session = false) does not clobber delegate-session.json.
    store.observe_url(
        "TAB_1",
        "task_iso",
        "https://gemini.google.com/app/chat_iso",
        Some("task"),
        Some("Pro"),
        false,
        Some(&paths),
    );
    store.finish_task(
        "TAB_1",
        "task_iso",
        TabLeaseState::Idle,
        Some("https://gemini.google.com/app/chat_iso"),
        Some("task"),
        Some("Pro"),
        false,
        Some(&paths),
    );
    let saved_after_iso = DelegateSession::load_for_workspace(Some(&paths), &ws).unwrap();
    assert_eq!(
        saved_after_iso.chat_url,
        "https://gemini.google.com/app/chat_a"
    );

    // Non-isolated finish (persist_legacy_session = true) updates delegate-session.json.
    let second = Arc::clone(&store)
        .acquire_for_task(TabAcquireParams {
            cdp_port: 9222,
            targets,
            selectors: DomSelectors::default(),
            task_id: "task_regular".into(),
            workspace_root: ws.clone(),
            continue_chat: true,
            isolation_branch: None,
            mention: Some("geminix".into()),
            persist_legacy_session: true,
            paths: Some(paths.clone()),
        })
        .await
        .unwrap();
    assert_eq!(second.target.id, "TAB_1");
    store.finish_task(
        "TAB_1",
        "task_regular",
        TabLeaseState::Idle,
        Some("https://gemini.google.com/app/chat_b"),
        Some("task"),
        Some("Pro"),
        true,
        Some(&paths),
    );
    let saved_after_reg = DelegateSession::load_for_workspace(Some(&paths), &ws).unwrap();
    assert_eq!(
        saved_after_reg.chat_url,
        "https://gemini.google.com/app/chat_b"
    );
}

#[tokio::test]
async fn tab_lease_dirty_tab_is_not_reused_for_new_chat() {
    use super::tab_lease::{TabAcquireParams, TabLease, TabLeaseState, TabLeaseStore};
    use crate::cdp::CdpTarget;
    use crate::gemini_dom::DomSelectors;
    use crate::runtime_state::RuntimeState;
    use std::sync::Arc;

    let dir = tempdir().unwrap();
    let ws = dir.path().join("ws");
    fs::create_dir(&ws).unwrap();
    let rt =
        Arc::new(RuntimeState::open(&dir.path().join("state"), &dir.path().join("hooks")).unwrap());
    rt.set_tab_leases(&[TabLease {
        target_id: "TAB_DIRTY".into(),
        cdp_port: 1,
        chat_url: "https://gemini.google.com/app".into(),
        task_id: None,
        workspace_root: fs::canonicalize(&ws).unwrap(),
        isolation_branch: None,
        mentioned_app: None,
        ui_mode: None,
        web_model: None,
        state: TabLeaseState::Dirty,
        leased_at: "2026-12-13T00:00:00.000Z".into(),
        updated_at: "2026-12-13T00:00:00.000Z".into(),
    }])
    .unwrap();
    let store = Arc::new(TabLeaseStore::new(Some(rt)));
    store.reconcile_startup();

    // Even with a fresh `/app` URL, a Dirty tab must be skipped; acquire falls through to open_tab
    // on unused port 1 and fails with CdpUnavailable instead of returning TAB_DIRTY.
    let err = store
        .acquire_for_task(TabAcquireParams {
            cdp_port: 1,
            targets: vec![CdpTarget {
                id: "TAB_DIRTY".into(),
                target_type: "page".into(),
                title: "Gemini".into(),
                url: "https://gemini.google.com/app".into(),
                web_socket_debugger_url: Some("ws://127.0.0.1:1/devtools/page/TAB_DIRTY".into()),
            }],
            selectors: DomSelectors::default(),
            task_id: "task_fresh".into(),
            workspace_root: ws,
            continue_chat: false,
            isolation_branch: None,
            mention: None,
            persist_legacy_session: false,
            paths: None,
        })
        .await
        .err()
        .expect("Dirty tab must not be reused");
    assert_eq!(err.kind, DelegateErrorKind::CdpUnavailable);
}

mod attach_tests {
    use std::fs;
    use tempfile::tempdir;

    use crate::delegate::DelegateErrorKind;
    use crate::delegate::attach::{AttachmentPolicy, MAX_ATTACHMENT_BYTES};
    use crate::redact::Redactor;
    use crate::sandbox::{ReadRootSpec, strip_verbatim_prefix};

    #[test]
    fn allows_workspace_and_extra_read_roots_and_strips_verbatim_prefix() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("ws");
        let shots = dir.path().join("shots");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::create_dir_all(&shots).unwrap();
        let ws_file = root.join("sub/note.txt");
        let shot_file = shots.join("screen.png");
        fs::write(&ws_file, "hello").unwrap();
        fs::write(&shot_file, "png").unwrap();

        let policy = AttachmentPolicy {
            workspace_root: root.clone(),
            read_roots: vec![ReadRootSpec {
                alias: Some("shots".into()),
                path: shots.clone(),
            }],
            protected_paths: vec![],
            unrestricted_fs: false,
            attach_any: false,
        };

        let resolved = policy
            .resolve_and_validate(&[
                "sub/note.txt".into(),
                ws_file.to_string_lossy().into_owned(),
                "@shots/screen.png".into(),
                shot_file.to_string_lossy().into_owned(),
            ])
            .unwrap();

        assert_eq!(resolved.len(), 4);
        for p in &resolved {
            assert!(!p.to_string_lossy().starts_with(r"\\?\"), "{p:?}");
        }
        assert_eq!(
            resolved[0],
            strip_verbatim_prefix(fs::canonicalize(&ws_file).unwrap())
        );
        assert_eq!(
            resolved[2],
            strip_verbatim_prefix(fs::canonicalize(&shot_file).unwrap())
        );
        assert_eq!(resolved[2], resolved[3]);
    }

    #[test]
    fn enforces_outside_root_sensitive_files_and_protected_paths() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("ws");
        let outside = dir.path().join("outside");
        let control = dir.path().join("control");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(control.join("state")).unwrap();

        let outside_file = outside.join("report.pdf");
        fs::write(&outside_file, "pdf").unwrap();

        let allowlist = control.join("allowlist.toml");
        let secret = control.join("secret.key");
        let state_file = control.join("state/state.json");
        fs::write(&allowlist, "").unwrap();
        fs::write(&secret, "secret").unwrap();
        fs::write(&state_file, "{}").unwrap();

        let sensitive_names = [
            ".env",
            ".env.local",
            "id_rsa",
            "id_ed25519",
            "cert.pem",
            "priv.key",
            "bundle.p12",
        ];
        for name in sensitive_names {
            fs::write(root.join(name), "sensitive").unwrap();
        }

        let protected = vec![allowlist.clone(), secret.clone(), control.join("state")];

        let default_policy = AttachmentPolicy {
            workspace_root: root.clone(),
            read_roots: vec![],
            protected_paths: protected.clone(),
            unrestricted_fs: false,
            attach_any: false,
        };
        let err = default_policy
            .resolve_and_validate(&[outside_file.to_string_lossy().into_owned()])
            .unwrap_err();
        assert_eq!(err.kind, DelegateErrorKind::LocalError);

        let unrestricted_policy = AttachmentPolicy {
            unrestricted_fs: true,
            ..default_policy.clone()
        };
        for name in sensitive_names {
            let err = unrestricted_policy
                .resolve_and_validate(&[name.into()])
                .unwrap_err();
            assert_eq!(err.kind, DelegateErrorKind::LocalError);
            assert!(err.message.contains("--attach-any"), "{}", err.message);
        }

        let any_policy = AttachmentPolicy {
            attach_any: true,
            ..default_policy.clone()
        };
        assert!(
            any_policy
                .resolve_and_validate(&[outside_file.to_string_lossy().into_owned()])
                .is_ok()
        );
        for name in sensitive_names {
            assert!(
                any_policy.resolve_and_validate(&[name.into()]).is_ok(),
                "expected --attach-any to allow {name}"
            );
        }

        for prot in [&allowlist, &secret, &state_file] {
            let err = any_policy
                .resolve_and_validate(&[prot.to_string_lossy().into_owned()])
                .unwrap_err();
            assert_eq!(err.kind, DelegateErrorKind::LocalError);
            assert!(err.message.contains("protected"), "{}", err.message);
        }
    }

    #[test]
    fn rejects_dirs_missing_traversal_empty_and_oversized_files() {
        assert_eq!(MAX_ATTACHMENT_BYTES, 20 * 1024 * 1024);

        let dir = tempdir().unwrap();
        let root = dir.path().join("ws");
        fs::create_dir_all(root.join("subdir")).unwrap();
        let small = root.join("small.txt");
        let big = root.join("big.bin");
        fs::write(&small, "ok").unwrap();
        fs::write(&big, vec![b'x'; 64]).unwrap();

        let policy = AttachmentPolicy {
            workspace_root: root,
            read_roots: vec![],
            protected_paths: vec![],
            unrestricted_fs: false,
            attach_any: false,
        };

        for bad in ["", "   ", "subdir", "missing.txt", "../escape.txt"] {
            let err = policy.resolve_and_validate(&[bad.into()]).unwrap_err();
            assert_eq!(err.kind, DelegateErrorKind::LocalError, "bad={bad}");
        }

        let err = policy
            .resolve_with_limit(&["big.bin".into()], &Redactor::default(), 32)
            .unwrap_err();
        assert_eq!(err.kind, DelegateErrorKind::LocalError);
        assert!(err.message.contains("64 bytes"), "{}", err.message);

        assert!(
            policy
                .resolve_with_limit(&["small.txt".into()], &Redactor::default(), 32)
                .is_ok()
        );
    }
}

mod monitor_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    use futures_util::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    use super::super::monitor::{GRACE, INITIAL_TIMEOUT, observe_page};
    use crate::cdp::{CdpClient, CdpError};
    use crate::gemini_dom::{DomError, DomSelectors, PageProbe};

    #[tokio::test]
    async fn cdp_reconnects_after_a_dropped_observation() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "ws://{}/devtools/page/original",
            listener.local_addr().unwrap()
        );
        let server = tokio::spawn(async move {
            for should_reply in [false, true] {
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                let Message::Text(frame) = ws.next().await.unwrap().unwrap() else {
                    panic!("expected a JSON CDP command");
                };
                let request: Value = serde_json::from_str(&frame).unwrap();
                assert_eq!(request["method"], "Runtime.evaluate");
                if !should_reply {
                    ws.close(None).await.unwrap();
                    continue;
                }
                let response = json!({
                    "id": request["id"],
                    "result": { "result": { "value": PageProbe {
                        url: "https://gemini.google.com/app/original".into(),
                        approval_card_visible: true,
                        ..Default::default()
                    }}}
                });
                ws.send(Message::Text(response.to_string().into()))
                    .await
                    .unwrap();
            }
        });
        let mut client = CdpClient::connect(&url, INITIAL_TIMEOUT).await.unwrap();
        let observation = observe_page(&mut client, &DomSelectors::default())
            .await
            .unwrap();
        assert!(observation.recovered);
        assert!(observation.value.approval_card_visible);
        assert_eq!(
            observation.value.url,
            "https://gemini.google.com/app/original"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn stalled_cdp_observation_stops_after_three_reconnects() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "ws://{}/devtools/page/original",
            listener.local_addr().unwrap()
        );
        let attempts = AtomicUsize::new(0);
        let server = async {
            let mut stalled = Vec::new();
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                let Message::Text(frame) = ws.next().await.unwrap().unwrap() else {
                    panic!("expected a JSON CDP command");
                };
                let request: Value = serde_json::from_str(&frame).unwrap();
                assert_eq!(request["method"], "Runtime.evaluate");
                attempts.fetch_add(1, Ordering::Relaxed);
                stalled.push(ws);
            }
        };
        let client = async {
            let mut client = CdpClient::connect(&url, INITIAL_TIMEOUT).await.unwrap();
            let started = Instant::now();
            let result = observe_page(&mut client, &DomSelectors::default()).await;
            assert!(matches!(
                result,
                Err(DomError::Cdp(CdpError::Timeout {
                    timeout_ms: 2500,
                    ..
                }))
            ));
            assert!(started.elapsed() <= GRACE);
        };
        tokio::select! {
            _ = server => panic!("CDP fixture stopped unexpectedly"),
            _ = client => {}
        }
        assert_eq!(attempts.load(Ordering::Relaxed), 4);
    }
}

mod notify_tests {
    use super::super::notify::{
        ApprovalNotificationPlan, desktop_notify_disabled, plan_approval_notification,
    };
    use crate::gemini_dom::{ApprovalButtonInfo, ApprovalCardInfo, DomPoint};
    use crate::redact::{RedactionConfig, Redactor};

    fn redactor() -> Redactor {
        Redactor::new(&RedactionConfig::default(), None).expect("default redactor")
    }

    fn btn(label: &str, with_point: bool) -> ApprovalButtonInfo {
        ApprovalButtonInfo {
            label: label.to_owned(),
            point: with_point.then_some(DomPoint {
                x: 10.0,
                y: 20.0,
                w: 80.0,
                h: 32.0,
            }),
        }
    }

    #[test]
    fn desktop_notify_disabled_parses_env_values() {
        for value in ["1", "true", "TRUE"] {
            assert!(desktop_notify_disabled(Some(value)), "{value}");
        }
        assert!(!desktop_notify_disabled(Some("0")));
        assert!(!desktop_notify_disabled(None));
    }

    #[test]
    fn suppresses_when_card_missing_or_details_empty() {
        let r = redactor();
        assert_eq!(
            plan_approval_notification(None, &r, true),
            ApprovalNotificationPlan::SuppressDuplicate
        );
        let empty_card = ApprovalCardInfo {
            title: "Allow tool?".into(),
            details: "   ".into(),
            fingerprint: 42,
            scope: "once".into(),
            allow_once: Some(btn("Allow", true)),
            always_allow: None,
            deny: Some(btn("Deny", true)),
        };
        assert_eq!(
            plan_approval_notification(Some(&empty_card), &r, true),
            ApprovalNotificationPlan::SuppressDuplicate
        );
    }

    #[test]
    fn plans_interactive_allow_with_redacted_details_when_button_is_unique() {
        let r = redactor();
        let card = ApprovalCardInfo {
            title: "Allow geminix tool?".into(),
            details: "safe_patch with token ghp_1234567890abcdef1234567890abcdef1234".into(),
            fingerprint: 0xdead_beef,
            scope: "once".into(),
            allow_once: Some(btn("Allow once", true)),
            always_allow: None,
            deny: Some(btn("Deny", true)),
        };
        match plan_approval_notification(Some(&card), &r, true) {
            ApprovalNotificationPlan::InteractiveAllow {
                summary,
                body,
                fingerprint,
                allow_label,
                deny_label,
            } => {
                assert_eq!(summary, "GemiNix: Allow geminix tool?");
                assert!(body.contains("safe_patch"));
                assert!(!body.contains("ghp_1234567890"));
                assert_eq!(fingerprint, 0xdead_beef);
                assert_eq!(allow_label, "Allow once");
                assert_eq!(deny_label.as_deref(), Some("Deny"));
            }
            other => panic!("expected InteractiveAllow, got {other:?}"),
        }
    }

    #[test]
    fn falls_back_to_info_only_when_allow_button_missing_or_pointless_or_fail_fast() {
        let r = redactor();
        let no_point = ApprovalCardInfo {
            title: "Allow tool?".into(),
            details: "read_file Cargo.toml".into(),
            fingerprint: 7,
            scope: "once".into(),
            allow_once: Some(btn("Allow", false)),
            always_allow: None,
            deny: None,
        };
        assert!(matches!(
            plan_approval_notification(Some(&no_point), &r, true),
            ApprovalNotificationPlan::InfoOnly { .. }
        ));

        let valid_btn = ApprovalCardInfo {
            allow_once: Some(btn("Allow", true)),
            ..no_point
        };
        assert!(matches!(
            plan_approval_notification(Some(&valid_btn), &r, false),
            ApprovalNotificationPlan::InfoOnly { .. }
        ));
    }
}

mod report_tests {
    use super::super::{TabLeaseState, compute_factual_state};
    use crate::task_bus::TaskStatus;

    const CHAT_URL: &str = "https://gemini.google.com/app/abc123def456";

    #[test]
    fn suspended_tasks_are_resumable_and_never_continuable() {
        let awaiting = compute_factual_state(
            TaskStatus::AwaitingHuman,
            Some(TabLeaseState::Suspended),
            false,
            Some(CHAT_URL),
        );
        assert_eq!(awaiting.web_state, "awaiting_approval");
        assert!(awaiting.can_resume);
        assert!(!awaiting.can_continue);
        assert_eq!(awaiting.recommended_action, "wait_after_human_approval");

        let budget = compute_factual_state(
            TaskStatus::ToolBudgetPaused,
            Some(TabLeaseState::Busy),
            false,
            Some(CHAT_URL),
        );
        assert_eq!(budget.web_state, "tool_budget_paused");
        assert!(budget.can_resume);
        assert!(!budget.can_continue);
        assert_eq!(budget.recommended_action, "wait_or_nudge");
    }

    #[test]
    fn dirty_and_isolated_sessions_forbid_continue() {
        let dirty = compute_factual_state(
            TaskStatus::TimedOut,
            Some(TabLeaseState::Dirty),
            false,
            Some(CHAT_URL),
        );
        assert_eq!(dirty.web_state, "dirty");
        assert!(!dirty.can_resume);
        assert!(!dirty.can_continue);
        assert_eq!(dirty.recommended_action, "start_new_chat_dirty_tab");

        let isolated = compute_factual_state(
            TaskStatus::Completed,
            Some(TabLeaseState::Idle),
            true,
            Some(CHAT_URL),
        );
        assert_eq!(isolated.web_state, "idle");
        assert!(!isolated.can_resume);
        assert!(!isolated.can_continue);

        let normal = compute_factual_state(
            TaskStatus::Completed,
            Some(TabLeaseState::Idle),
            false,
            Some(CHAT_URL),
        );
        assert_eq!(normal.web_state, "idle");
        assert!(!normal.can_resume);
        assert!(normal.can_continue);
        assert_eq!(normal.recommended_action, "inspect_and_accept");
    }
}

mod watchdog_tests {
    use std::time::{Duration, Instant};

    use super::super::watchdog::{
        HumanBlock, NUDGE_QUIET_TIMEOUT, NudgeTracker, ReplyStability, build_nudge_message,
    };
    use crate::gemini_dom::{ContinuePromptInfo, DomPhase, PageProbe};

    #[test]
    fn approval_card_takes_precedence_over_other_page_states() {
        let probe = PageProbe {
            approval_card_visible: true,
            login_redirect: true,
            captcha_required: true,
            generating: true,
            ..Default::default()
        };
        assert!(matches!(
            HumanBlock::from_probe(&probe),
            Some(HumanBlock::ApprovalCard)
        ));
    }

    #[test]
    fn reply_stability_requires_three_idle_samples_and_resets_on_content_changes() {
        let mut stability = ReplyStability::default();
        let mut probe = PageProbe {
            generating: true,
            reply_count: 1,
            last_reply_len: 4,
            last_reply_preview: "abcd".into(),
            ..Default::default()
        };
        for _ in 0..3 {
            assert!(!stability.observe(&probe, true, false));
        }
        probe.generating = false;
        assert!(!stability.observe(&probe, true, false));
        stability.last_idle_sample_at = Some(Instant::now() - Duration::from_secs(2));
        assert!(!stability.observe(&probe, true, false));
        probe.last_reply_preview = "efgh".into();
        assert!(!stability.observe(&probe, true, false));
        for expected in [false, false, true] {
            stability.last_idle_sample_at = Some(Instant::now() - Duration::from_secs(2));
            assert_eq!(stability.observe(&probe, true, false), expected);
        }
    }

    #[test]
    fn reply_stability_resets_when_only_the_full_reply_fingerprint_changes() {
        let mut stability = ReplyStability::default();
        let mut probe = PageProbe {
            reply_count: 1,
            last_reply_len: 300,
            last_reply_fingerprint: 1,
            last_reply_preview: "x".repeat(240),
            ..Default::default()
        };
        assert!(!stability.observe(&probe, true, false));
        for expected in [false, false, true] {
            stability.last_idle_sample_at = Some(Instant::now() - Duration::from_secs(2));
            assert_eq!(stability.observe(&probe, true, false), expected);
        }
        probe.last_reply_fingerprint = 2;
        assert!(!stability.observe(&probe, true, false));
        assert_eq!(stability.idle_samples, 0);
    }

    #[test]
    fn reply_stability_resets_for_active_and_suspended_dom_phases() {
        let base_idle = || PageProbe {
            reply_count: 1,
            last_reply_len: 12,
            last_reply_fingerprint: 7,
            last_reply_preview: "partial work".into(),
            dom_phase: DomPhase::Idle,
            ..Default::default()
        };

        type ProbeMutator = fn(&mut PageProbe);
        let cases: Vec<(&str, ProbeMutator)> = vec![
            ("thinking flag", |p| p.thinking = true),
            ("tool_running flag", |p| p.tool_running = true),
            ("continue_prompt", |p| {
                p.continue_prompt = Some(ContinuePromptInfo {
                    label: "Continue".into(),
                    prompt_text: "Click continue to keep working".into(),
                    fingerprint: 42,
                    point: None,
                });
            }),
            ("DomPhase::Thinking", |p| p.dom_phase = DomPhase::Thinking),
            ("DomPhase::ToolRunning", |p| {
                p.dom_phase = DomPhase::ToolRunning
            }),
            ("DomPhase::ContinuePrompt", |p| {
                p.dom_phase = DomPhase::ContinuePrompt
            }),
            ("DomPhase::AwaitingApproval", |p| {
                p.dom_phase = DomPhase::AwaitingApproval
            }),
            ("DomPhase::Blocked", |p| p.dom_phase = DomPhase::Blocked),
        ];

        for (label, mutate) in cases {
            let mut stability = ReplyStability::default();
            let idle = base_idle();
            assert!(!stability.observe(&idle, true, false), "{label} seed");
            stability.last_idle_sample_at = Some(Instant::now() - Duration::from_secs(2));
            assert!(!stability.observe(&idle, true, false), "{label} sample 1");
            stability.last_idle_sample_at = Some(Instant::now() - Duration::from_secs(2));
            assert!(!stability.observe(&idle, true, false), "{label} sample 2");
            assert_eq!(
                stability.idle_samples, 2,
                "{label} should have 2 idle samples"
            );

            let mut busy_probe = base_idle();
            busy_probe.generating = false;
            mutate(&mut busy_probe);
            stability.last_idle_sample_at = Some(Instant::now() - Duration::from_secs(2));
            assert!(
                !stability.observe(&busy_probe, true, false),
                "{label} must block stability even when generating == false"
            );
            assert_eq!(stability.idle_samples, 0, "{label} must reset idle_samples");
        }
    }

    #[test]
    fn nudge_tracker_clears_quiet_timeout_on_tool_or_acceptance_retry() {
        let t0 = Instant::now();
        let mut tracker = NudgeTracker::default();
        assert!(tracker.can_nudge(true));
        assert!(!tracker.can_nudge(false));

        tracker.record_sent(t0, 5, 0);
        assert!(!tracker.can_nudge(true));
        tracker.observe_activity(t0 + Duration::from_secs(29), false, 5, 0, 0);
        assert!(!tracker.is_quiet_timed_out(t0 + Duration::from_secs(29), NUDGE_QUIET_TIMEOUT));
        assert!(tracker.is_quiet_timed_out(t0 + Duration::from_secs(30), NUDGE_QUIET_TIMEOUT));

        tracker.observe_activity(t0 + Duration::from_secs(20), true, 5, 0, 0);
        assert!(!tracker.is_quiet_timed_out(t0 + Duration::from_secs(49), NUDGE_QUIET_TIMEOUT));
        assert!(tracker.is_quiet_timed_out(t0 + Duration::from_secs(50), NUDGE_QUIET_TIMEOUT));

        tracker.observe_activity(t0 + Duration::from_secs(25), false, 5, 0, 1);
        assert!(!tracker.is_quiet_timed_out(t0 + Duration::from_secs(120), NUDGE_QUIET_TIMEOUT));
        assert!(tracker.can_nudge(true));

        let t1 = t0 + Duration::from_secs(40);
        tracker.record_sent(t1, 5, 1);
        tracker.observe_activity(t1 + Duration::from_secs(28), false, 6, 0, 1);
        assert!(!tracker.is_quiet_timed_out(t1 + Duration::from_secs(120), NUDGE_QUIET_TIMEOUT));
        assert!(tracker.can_nudge(true));
    }

    #[test]
    fn build_nudge_message_prefers_continue_when_reply_requests_it() {
        assert_eq!(
            build_nudge_message(
                "task_1",
                "Tool call budget exhausted.\nReply \"continue\" so I can keep applying patches."
            ),
            "continue"
        );
        assert_eq!(
            build_nudge_message("task_1", "All edits applied and verified."),
            "Please call report_task_done for task_id=\"task_1\" now."
        );
    }

    #[test]
    fn reply_baseline_detects_new_reply_when_virtual_scroller_keeps_count_flat() {
        let initial = PageProbe {
            reply_count: 10,
            last_reply_len: 120,
            last_reply_fingerprint: 0x1111,
            ..Default::default()
        };
        let baseline = super::super::watchdog::ReplyBaseline::from_probe(&initial);
        assert!(!baseline.has_new_reply(&initial));

        let same_count_new_fingerprint = PageProbe {
            reply_count: 10,
            last_reply_len: 120,
            last_reply_fingerprint: 0x2222,
            ..Default::default()
        };
        assert!(baseline.has_new_reply(&same_count_new_fingerprint));

        let same_count_new_len = PageProbe {
            reply_count: 10,
            last_reply_len: 121,
            last_reply_fingerprint: 0x1111,
            ..Default::default()
        };
        assert!(baseline.has_new_reply(&same_count_new_len));

        let empty_chat = PageProbe::default();
        assert!(
            !super::super::watchdog::ReplyBaseline::from_probe(&empty_chat)
                .has_new_reply(&empty_chat)
        );
    }

    #[test]
    fn connecting_stall_tracker_triggers_once_after_threshold_when_idle() {
        let t0 = Instant::now();
        let mut tracker = super::super::watchdog::ConnectingStallTracker::with_threshold(Some(
            Duration::from_secs(10),
        ));
        let connecting_probe = PageProbe {
            generating: true,
            connecting_to_app: Some("Geminix".into()),
            ..Default::default()
        };

        assert_eq!(tracker.observe(&connecting_probe, false, None, t0), None);
        assert_eq!(
            tracker.observe(&connecting_probe, false, None, t0 + Duration::from_secs(9)),
            None
        );
        assert_eq!(
            tracker.observe(&connecting_probe, false, None, t0 + Duration::from_secs(10)),
            Some("Geminix".into())
        );
        assert_eq!(tracker.stalled_app(), Some("Geminix"));

        tracker.mark_recovery_attempted();
        assert_eq!(
            tracker.observe(&connecting_probe, false, None, t0 + Duration::from_secs(60)),
            None
        );
    }

    #[test]
    fn connecting_stall_tracker_ignores_approval_card_and_business_tool_progress() {
        let t0 = Instant::now();
        let mut tracker = super::super::watchdog::ConnectingStallTracker::with_threshold(Some(
            Duration::from_secs(5),
        ));
        let with_approval = PageProbe {
            generating: true,
            approval_card_visible: true,
            connecting_to_app: Some("Geminix".into()),
            ..Default::default()
        };
        assert_eq!(tracker.observe(&with_approval, false, None, t0), None);
        assert_eq!(
            tracker.observe(&with_approval, false, None, t0 + Duration::from_secs(20)),
            None
        );

        let connecting_probe = PageProbe {
            generating: true,
            connecting_to_app: Some("Geminix".into()),
            ..Default::default()
        };
        let mut env = super::super::session::TaskEnvelope {
            task: crate::task_bus::TaskRecord {
                task_id: "task_1".into(),
                mode: "new".into(),
                status: crate::task_bus::TaskStatus::Running,
                prompt: "test".into(),
                prompt_redactions: 0,
                constraints: vec![],
                acceptance_criteria: vec![],
                acceptance_commands: vec![],
                acceptance_cwd: None,
                acceptance_timeout_sec: 180,
                max_acceptance_retries: 3,
                acceptance_attempts: 0,
                acceptance_pending: None,
                acceptance_history: vec![],
                template: None,
                nonce: None,
                exec_token: None,
                pause_reason: None,
                paused_at: None,
                revoked_at: None,
                revocation_reason: None,
                context_files: vec![],
                allowed_write_globs: vec![],
                forbidden_paths: vec![],
                isolation_branch: None,
                managed: false,
                review_feedback: None,
                base_head: None,
                batch_id: None,
                batch_index: None,
                created_at: String::new(),
                claimed_at: None,
                updated_at: String::new(),
                completed_at: None,
                report: None,
                seq: 1,
            },
            mcp_heartbeat: crate::task_bus::McpHeartbeat {
                in_flight_calls: 0,
                total_calls_for_task: 2,
                has_successful_business_tool: true,
                last_tool_name: Some("code_search".into()),
                last_activity_at: None,
                recent_tools: vec![],
            },
            seq: 1,
            delegate_report: None,
            ledger_summary: None,
            approval_card: None,
            can_resume: true,
            tab_state: None,
        };
        assert_eq!(
            tracker.observe(&connecting_probe, false, Some(&env), t0),
            None
        );
        assert_eq!(
            tracker.observe(
                &connecting_probe,
                false,
                Some(&env),
                t0 + Duration::from_secs(20)
            ),
            None
        );

        env.mcp_heartbeat.has_successful_business_tool = false;
        env.mcp_heartbeat.in_flight_calls = 1;
        assert_eq!(
            tracker.observe(
                &connecting_probe,
                false,
                Some(&env),
                t0 + Duration::from_secs(40)
            ),
            None
        );
    }

    #[test]
    fn connecting_resume_prompt_references_geminix_tools() {
        let prompt =
            super::super::watchdog::build_connecting_resume_prompt("task_42", false, false);
        assert!(prompt.contains("task_id=\"task_42\""));
        assert!(prompt.contains("geminix tools"));
        assert!(!prompt.contains("gemlatch"));
        assert!(prompt.contains("report_task_done"));

        let ro_prompt =
            super::super::watchdog::build_connecting_resume_prompt("task_42", true, true);
        assert!(ro_prompt.contains("read-only geminix tools"));
        assert!(ro_prompt.contains("nonce delimiters"));
    }

    #[test]
    fn task_reasoning_prefers_helium_with_hydrogen_fallback_and_resolves_complexity() {
        use super::super::TaskReasoning;

        assert_eq!(TaskReasoning::Everyday.web_model(), "Helium");
        assert_eq!(
            TaskReasoning::Everyday.web_model_candidates(),
            &["Helium", "Hydrogen"]
        );
        assert_eq!(TaskReasoning::Deep.web_model(), "Neon");
        assert_eq!(TaskReasoning::Deep.web_model_candidates(), &["Neon"]);
        assert_eq!(
            TaskReasoning::Auto.resolve("Fix a typo in README.md"),
            TaskReasoning::Everyday
        );
        assert_eq!(
            TaskReasoning::Auto.resolve("Perform a full concurrency race condition audit"),
            TaskReasoning::Deep
        );
    }
}
