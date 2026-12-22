use serde_json::Value;
use tempfile::tempdir;

use super::session::{
    DelegateSession, is_fresh_gemini_app_url, load_session_at, maybe_update_session_chat_url_at,
    save_session_at,
};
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
fn session_chat_url_updates_only_for_specific_urls_without_regression() {
    let dir = tempdir().unwrap();
    let mut session = DelegateSession {
        target_id: "TAB_1".into(),
        chat_url: "https://gemini.google.com/app".into(),
        mentioned_app: Some("geminix".into()),
        ui_mode: Some("task".into()),
        web_model: Some("Hydrogen".into()),
        updated_at: "t0".into(),
    };
    let session_file = dir.path().join("delegate-session.json");
    save_session_at(&session_file, &session).unwrap();
    let mut last_saved = String::new();

    // Bare /app never overwrites.
    maybe_update_session_chat_url_at(
        true,
        Some(&session_file),
        &mut session,
        &mut last_saved,
        "https://gemini.google.com/app?hl=en",
    );
    assert_eq!(session.chat_url, "https://gemini.google.com/app");
    assert!(last_saved.is_empty());

    // Redirect to specific /app/<id> updates disk and memory.
    let specific = "https://gemini.google.com/app/9f3eb000901ad530";
    maybe_update_session_chat_url_at(
        true,
        Some(&session_file),
        &mut session,
        &mut last_saved,
        specific,
    );
    assert_eq!(session.chat_url, specific);
    assert_eq!(last_saved, specific);
    let reloaded = load_session_at(&session_file).unwrap();
    assert_eq!(reloaded.chat_url, specific);

    // Subsequent bare /app never regresses saved specific URL.
    maybe_update_session_chat_url_at(
        true,
        Some(&session_file),
        &mut session,
        &mut last_saved,
        "https://gemini.google.com/app",
    );
    assert_eq!(session.chat_url, specific);
    assert_eq!(load_session_at(&session_file).unwrap().chat_url, specific);

    // persist_session = false updates in-memory only, never overwrites disk.
    let other = "https://gemini.google.com/app/1111111111111111";
    maybe_update_session_chat_url_at(
        false,
        Some(&session_file),
        &mut session,
        &mut last_saved,
        other,
    );
    assert_eq!(load_session_at(&session_file).unwrap().chat_url, specific);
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
    let encoded = serialize_bounded_batch_json(&huge_batch, 3072);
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
    use super::session::{HealthResponse, preflight_workspace};

    let root = tempdir().unwrap();
    let subdir = root.path().join("crates").join("app");
    fs::create_dir_all(&subdir).unwrap();
    let outside = tempdir().unwrap();

    let health = HealthResponse {
        status: "ok".into(),
        version: Some("0.6.5".into()),
        tools: Some(10),
        delegate: Some(true),
        redaction: Some(true),
        root: Some(root.path().display().to_string()),
        workspaces: Vec::new(),
        fs_mode: Some("sandbox".into()),
        unrestricted_fs: Some(false),
    };

    // Subdirectory inside root sets is_subdir and auto_acceptance_cwd.
    let sub_plan = preflight_workspace(&health, Some(&subdir), false, false).unwrap();
    assert!(sub_plan.preflight.is_subdir);
    assert!(!sub_plan.preflight.will_switch);
    assert_eq!(sub_plan.auto_acceptance_cwd.as_deref(), Some("crates/app"));

    // Outside root without override fails with WorkspaceConflict (exit 11).
    let err = preflight_workspace(&health, Some(outside.path()), false, false).unwrap_err();
    assert_eq!(err.kind, DelegateErrorKind::WorkspaceConflict);
    assert_eq!(err.kind.exit_code(), EXIT_WORKSPACE_CONFLICT);

    // Outside root with auto_switch_workspace schedules hot-switch.
    let switch_plan = preflight_workspace(&health, Some(outside.path()), true, false).unwrap();
    assert!(switch_plan.preflight.will_switch);
    assert_eq!(
        switch_plan.will_switch_to,
        Some(fs::canonicalize(outside.path()).unwrap())
    );

    // Outside root with allow_cross_root succeeds without switching.
    let cross_plan = preflight_workspace(&health, Some(outside.path()), false, true).unwrap();
    assert!(!cross_plan.preflight.will_switch);
    assert!(cross_plan.will_switch_to.is_none());

    // Unrestricted fs skips containment rejection.
    let mut unrestricted = health.clone();
    unrestricted.fs_mode = Some("unrestricted".into());
    unrestricted.unrestricted_fs = Some(true);
    let unrestricted_plan =
        preflight_workspace(&unrestricted, Some(outside.path()), false, false).unwrap();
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
    let sec_plan = preflight_workspace(&multi, Some(&sec_sub), true, false).unwrap();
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

    let sec_err = preflight_workspace(&multi, Some(&sec_sub), false, false).unwrap_err();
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
    use super::session::{DelegateSession, load_session_with, save_session_with};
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
    save_session_with(Some(&paths), &ws, &legacy).unwrap();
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
    let saved_after_iso = load_session_with(Some(&paths), &ws).unwrap();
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
    let saved_after_reg = load_session_with(Some(&paths), &ws).unwrap();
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
