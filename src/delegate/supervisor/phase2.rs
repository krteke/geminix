use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::gemini_dom::{
    DomError, DomPhase, PageProbe, SentinelDone, click_approval_decision, click_continue_button,
    probe_unblocked_page, read_last_reply, send_follow_up, stop_generation,
};
use crate::redact::TextKind;
use crate::task_bus::{FinalizeTaskRequest, TaskBus, TaskStatus, TaskTemplate};

use super::super::monitor::{Observation, observe_page, observe_reply};
use super::super::report::{
    DelegateReport, ReportAssemblyInput, ReportContext, assemble_and_persist_reports,
    build_final_report, build_human_report, compute_git_diff_stat, has_partial_output,
    update_persisted_full_report,
};
use super::super::session::{TaskEnvelope, classify_dom_error, is_specific_gemini_chat_url};
use super::super::tab_lease::TabLeaseState;
use super::super::watchdog::{
    HumanBlock, MAX_BUDGET_CONTINUES, MIN_CONTINUE_REMAINING, MIN_NUDGE_REMAINING,
    NUDGE_QUIET_TIMEOUT, NudgeTracker, ReplyStability, STOP_GENERATION_TIMEOUT, available_reply,
    build_nonce_report, build_nudge_message, is_probe_active_or_blocked, is_probe_idle_for_nudge,
    matching_sentinel_for, notify_approval_required_with, recent_activity, sleep_remainder,
};
use super::super::{
    DelegateError, DelegateErrorKind, exit_code_for_status, exit_reason_for_status,
};
use super::launch::{SpawnContext, copy_report_file};
use super::{ApprovalPolicy, DelegateSupervisor, SupervisorCommand};

macro_rules! capture_reply {
    ($ctx:expr, $fallback:expr) => {{
        let fb = $fallback;
        match read_last_reply(&$ctx.cdp, &$ctx.selectors).await {
            Ok(reply) if !reply.is_empty() => reply,
            _ => fb,
        }
    }};
}

macro_rules! stop_best_effort {
    ($ctx:expr) => {
        timeout(
            STOP_GENERATION_TIMEOUT,
            stop_generation(&$ctx.cdp, &$ctx.selectors),
        )
        .await
        .is_ok_and(|r| r.is_ok())
    };
}

macro_rules! read_reply_opt {
    ($ctx:expr) => {
        read_last_reply(&$ctx.cdp, &$ctx.selectors).await.ok()
    };
}

macro_rules! refresh_chat_url {
    ($sup:expr, $ctx:expr) => {{
        if !is_specific_gemini_chat_url(&$ctx.current_url) {
            if let Ok(Ok(val)) = tokio::time::timeout(
                Duration::from_millis(800),
                $ctx.cdp.eval_json("location.href || ''"),
            )
            .await
                && let Some(fresh_url) = val.as_str()
                && !fresh_url.is_empty()
                && is_specific_gemini_chat_url(fresh_url)
            {
                $ctx.current_url = fresh_url.to_owned();
            }
        }
        $sup.tab_leases.observe_url(
            &$ctx.target.id,
            &$ctx.task_id,
            &$ctx.current_url,
            $ctx.web_meta.ui_mode.as_deref(),
            $ctx.web_meta.web_model.as_deref(),
            $ctx.persist_legacy_session && !$ctx.managed,
            $ctx.paths.as_ref(),
        );
    }};
}

struct FinalizeReportMeta {
    task_id: String,
    managed: bool,
    user_report_path: Option<std::path::PathBuf>,
    original_root: std::path::PathBuf,
    is_cross_review_child: bool,
}

impl FinalizeReportMeta {
    fn from_ctx(ctx: &SpawnContext) -> Self {
        Self {
            task_id: ctx.task_id.clone(),
            managed: ctx.managed,
            user_report_path: ctx.user_report_path.clone(),
            original_root: ctx.original_root.clone(),
            is_cross_review_child: ctx.is_cross_review_child,
        }
    }
}

struct LoopOutcome {
    opts: super::super::DelegateOptions,
    workspace_root: Option<std::path::PathBuf>,
    selectors: crate::gemini_dom::DomSelectors,
    no_notify: bool,
    meta: FinalizeReportMeta,
    report: DelegateReport,
    pending_cancel_reply: Option<oneshot::Sender<Result<serde_json::Value, DelegateError>>>,
}

pub(super) fn spawn_phase2_primary(sup: Arc<DelegateSupervisor>, ctx: Box<SpawnContext>) {
    let cancel_tok = CancellationToken::new();
    let (cmd_tx, cmd_rx) = mpsc::channel(16);
    sup.register_run(&ctx.task_id, cancel_tok.clone(), cmd_tx);

    tokio::spawn(async move {
        let task_id = ctx.task_id.clone();
        let mut outcome = run_phase2_loop(Arc::clone(&sup), ctx, cmd_rx, cancel_tok).await;

        if outcome.report.status == TaskStatus::Completed && outcome.opts.cross_review {
            let fail_on_blocker = outcome.opts.fail_on_review_blocker;
            let review = super::cross_review::run_cross_review_in_supervisor(
                Arc::clone(&sup),
                super::cross_review::CrossReviewInput {
                    primary_opts: outcome.opts,
                    primary_report: outcome.report.clone(),
                    workspace_root: outcome.workspace_root,
                    selectors: outcome.selectors,
                    no_notify: outcome.no_notify,
                },
            )
            .await;
            let rejected = fail_on_blocker
                && (review.blocker_count > 0
                    || review.verdict.as_deref() == Some("CHANGES_REQUESTED"));
            if review.status == super::super::exit_reason_for_code(super::super::EXIT_NEEDS_HUMAN) {
                outcome.report.exit_code = super::super::EXIT_NEEDS_HUMAN;
                outcome.report.exit_reason = review.status.clone();
                outcome.report.action_required = review.summary.clone();
            } else if rejected {
                outcome.report.exit_code = super::super::EXIT_REVIEW_REJECTED;
                outcome.report.exit_reason = "review_rejected".to_owned();
            }
            outcome.report.review = Some(review);
            update_persisted_full_report(&mut outcome.report);
        }

        finalize_supervised_report(Arc::clone(&sup), outcome.meta, outcome.report).await;
        if let Some(reply) = outcome.pending_cancel_reply {
            let _ = reply.send(Ok(json!({
                "task_id": task_id,
                "status": "cancelled",
            })));
        }
        sup.finish_run_registration(&task_id);
    });
}

pub(super) async fn run_phase2_without_review(
    sup: Arc<DelegateSupervisor>,
    ctx: Box<SpawnContext>,
) -> DelegateReport {
    let cancel_tok = CancellationToken::new();
    let (cmd_tx, cmd_rx) = mpsc::channel(16);
    sup.register_run(&ctx.task_id, cancel_tok.clone(), cmd_tx);

    let outcome = run_phase2_loop(Arc::clone(&sup), ctx, cmd_rx, cancel_tok).await;
    let task_id = outcome.meta.task_id.clone();
    let report = finalize_supervised_report(Arc::clone(&sup), outcome.meta, outcome.report).await;
    if let Some(reply) = outcome.pending_cancel_reply {
        let _ = reply.send(Ok(json!({
            "task_id": task_id,
            "status": "cancelled",
        })));
    }
    sup.finish_run_registration(&task_id);
    report
}

async fn finalize_supervised_report(
    sup: Arc<DelegateSupervisor>,
    meta: FinalizeReportMeta,
    mut report: DelegateReport,
) -> DelegateReport {
    if meta.managed {
        if let Ok(managed_rep) = sup
            .host
            .finish_managed_task(meta.task_id.clone(), report.clone())
            .await
        {
            report = managed_rep;
        }
        if let Some(target_path) = &meta.user_report_path
            && let Some(src_path) = report.report_path.as_deref()
        {
            let resolved = if target_path.is_relative() {
                meta.original_root.join(target_path)
            } else {
                target_path.to_path_buf()
            };
            let _ = copy_report_file(&resolved, Path::new(src_path));
        }
    } else if !meta.is_cross_review_child
        && let Some(rt) = sup.host.runtime()
    {
        let _ = rt.set_completed_report(&report);
    }
    report
}

async fn run_phase2_loop(
    sup: Arc<DelegateSupervisor>,
    mut ctx: Box<SpawnContext>,
    mut cmd_rx: mpsc::Receiver<SupervisorCommand>,
    cancel_tok: CancellationToken,
) -> LoopOutcome {
    let outcome = run_phase2_loop_inner(Arc::clone(&sup), &mut ctx, &mut cmd_rx, cancel_tok).await;
    let tab_state = if outcome.dirty_tab {
        TabLeaseState::Dirty
    } else {
        TabLeaseState::Idle
    };
    let paths = sup.host.paths();
    sup.tab_leases.finish_task(
        &ctx.target.id,
        &ctx.task_id,
        tab_state,
        Some(&ctx.current_url),
        ctx.web_meta.ui_mode.as_deref(),
        ctx.web_meta.web_model.as_deref(),
        ctx.persist_legacy_session && !ctx.managed && is_specific_gemini_chat_url(&ctx.current_url),
        paths.as_ref(),
    );
    LoopOutcome {
        meta: FinalizeReportMeta::from_ctx(&ctx),
        opts: ctx.opts.clone(),
        workspace_root: ctx.workspace_root.clone(),
        selectors: ctx.selectors.clone(),
        no_notify: ctx.no_notify,
        report: outcome.report,
        pending_cancel_reply: outcome.pending_cancel_reply,
    }
}

struct InnerOutcome {
    report: DelegateReport,
    dirty_tab: bool,
    pending_cancel_reply: Option<oneshot::Sender<Result<serde_json::Value, DelegateError>>>,
}

async fn run_phase2_loop_inner(
    sup: Arc<DelegateSupervisor>,
    ctx: &mut SpawnContext,
    cmd_rx: &mut mpsc::Receiver<SupervisorCommand>,
    cancel_tok: CancellationToken,
) -> InnerOutcome {
    let sup = &sup;
    let Some(bus) = sup.host.active_tools().task_bus() else {
        let rep = build_error_report(
            sup,
            ctx,
            None,
            DelegateError::new(
                DelegateErrorKind::GatewayUnreachable,
                "task bus unavailable",
            ),
        );
        return InnerOutcome {
            report: rep,
            dirty_tab: true,
            pending_cancel_reply: None,
        };
    };

    let deadline = Instant::now() + Duration::from_secs(ctx.opts.timeout_sec.max(5));
    let read_only = ctx.opts.template.is_some_and(TaskTemplate::is_read_only);
    let mut stability = ReplyStability::default();
    let mut saved_partial_reply: Option<String> = None;
    let mut nudge_tracker = NudgeTracker::default();
    let mut budget_continues: u8 = 0;
    let mut last_envelope: Option<TaskEnvelope> = None;
    let mut approval_suspended_since = ctx.initial_approval_pending.then(Instant::now);

    loop {
        let iter_started = Instant::now();
        if let Some(since) = approval_suspended_since
            && since.elapsed() >= Duration::from_secs(ctx.opts.approval_timeout_sec.max(5))
        {
            refresh_chat_url!(sup, ctx);
            let fallback =
                available_reply(stability.last_preview(), saved_partial_reply.as_deref());
            let rep = finish_human(
                Arc::clone(sup),
                Arc::clone(&bus),
                ctx,
                last_envelope.clone(),
                HumanBlock::ApprovalCard,
                capture_reply!(ctx, fallback.to_owned()),
            );
            return InnerOutcome {
                report: rep,
                dirty_tab: false,
                pending_cancel_reply: None,
            };
        }

        if iter_started >= deadline {
            refresh_chat_url!(sup, ctx);
            let reason = "Delegation exceeded --timeout-sec";
            let blockers = vec![reason.to_owned()];
            let fallback =
                available_reply(stability.last_preview(), saved_partial_reply.as_deref());
            finalize_local_bus(
                &bus,
                sup,
                ctx,
                TaskStatus::TimedOut,
                reason,
                blockers,
                true,
                false,
            );
            let stop_clean = stop_best_effort!(ctx);
            let reply = capture_reply!(ctx, fallback.to_owned());
            let rep = build_final_report(
                &report_context(sup, ctx, last_envelope.as_ref()),
                TaskStatus::TimedOut,
                Some(reply),
                Some(reason.into()),
            );
            return InnerOutcome {
                report: rep,
                dirty_tab: !stop_clean,
                pending_cancel_reply: None,
            };
        }

        let wait_timeout_ms = if approval_suspended_since.is_some() {
            500
        } else {
            2000
        };
        let wait_bus = Arc::clone(&bus);
        let wait_task_id = ctx.task_id.clone();
        let wait_last_seq = ctx.last_seq;
        let wait_fut = async move {
            wait_bus
                .wait_for_change(
                    &wait_task_id,
                    wait_last_seq,
                    Duration::from_millis(wait_timeout_ms),
                )
                .await
        };
        let probe_selectors = ctx.selectors.clone();
        let probe_fut = async {
            match observe_page(&mut ctx.cdp, &probe_selectors).await {
                Ok(obs) if obs.value.approval_card_visible => Err(obs.value),
                other => Ok(other),
            }
        };

        type RoundOutput = Result<
            (
                crate::task_bus::TaskSnapshot,
                Result<Observation<PageProbe>, DomError>,
            ),
            Result<crate::task_bus::TaskBusError, PageProbe>,
        >;

        enum SelectBranch {
            Cancelled,
            Command(Option<SupervisorCommand>),
            Round(Box<RoundOutput>),
        }

        let branch = tokio::select! {
            _ = cancel_tok.cancelled() => SelectBranch::Cancelled,
            cmd = cmd_rx.recv() => SelectBranch::Command(cmd),
            round = async {
                let (w, p) = tokio::join!(wait_fut, probe_fut);
                match (w, p) {
                    (Ok(snap), Ok(probe)) => Ok((snap, probe)),
                    (Err(bus_err), _) => Err(Ok(bus_err)),
                    (_, Err(approval_probe)) => Err(Err(approval_probe)),
                }
            } => SelectBranch::Round(Box::new(round)),
        };

        match branch {
            SelectBranch::Cancelled => {
                return handle_cancel(
                    Arc::clone(sup),
                    Arc::clone(&bus),
                    ctx,
                    true,
                    None,
                    last_envelope.clone(),
                )
                .await;
            }
            SelectBranch::Command(None) => {
                // Channel closed unexpectedly; treat as cancel.
                return handle_cancel(
                    Arc::clone(sup),
                    Arc::clone(&bus),
                    ctx,
                    true,
                    None,
                    last_envelope.clone(),
                )
                .await;
            }
            SelectBranch::Command(Some(SupervisorCommand::Cancel {
                abort_inflight,
                reply,
            })) => {
                return handle_cancel(
                    Arc::clone(sup),
                    Arc::clone(&bus),
                    ctx,
                    abort_inflight,
                    Some(reply),
                    last_envelope.clone(),
                )
                .await;
            }
            SelectBranch::Command(Some(SupervisorCommand::Approve {
                decision,
                expected_fingerprint,
                reply,
            })) => {
                match Box::pin(click_approval_decision(
                    &ctx.cdp,
                    &ctx.selectors,
                    decision,
                    expected_fingerprint,
                ))
                .await
                {
                    Ok(card) => {
                        approval_suspended_since = None;
                        sup.set_approval_card(&ctx.task_id, None);
                        let _ = bus.transition_task(&ctx.task_id, TaskStatus::Running, None);
                        sup.tab_leases.mark_resumed(&ctx.target.id, &ctx.task_id);
                        stability.reset_idle();
                        nudge_tracker.clear_wait();
                        let _ = reply.send(Ok(card));
                    }
                    Err(err) => {
                        let _ = reply.send(Err(classify_dom_error(err)));
                    }
                }
                continue;
            }
            SelectBranch::Command(Some(SupervisorCommand::Nudge { message, reply })) => {
                let probe = match Box::pin(probe_unblocked_page(&ctx.cdp, &ctx.selectors)).await {
                    Ok(p) => p,
                    Err(err) => {
                        let _ = reply.send(Err(classify_dom_error(err)));
                        continue;
                    }
                };
                let nudge_msg = match message.filter(|m| !m.trim().is_empty()) {
                    Some(custom) => custom,
                    None => {
                        let rep_text = capture_reply!(ctx, stability.last_preview().to_owned());
                        build_nudge_message(&ctx.task_id, &rep_text)
                    }
                };
                match Box::pin(send_follow_up(&ctx.cdp, &ctx.selectors, &nudge_msg)).await {
                    Ok(()) => {
                        ctx.baseline_replies = probe.reply_count;
                        stability.reset_idle();
                        let total_calls = last_envelope
                            .as_ref()
                            .map_or(0, |e| e.mcp_heartbeat.total_calls_for_task);
                        let acc_attempts = last_envelope
                            .as_ref()
                            .map_or(0, |e| e.task.acceptance_attempts);
                        nudge_tracker.record_sent(Instant::now(), total_calls, acc_attempts);
                        let _ = reply.send(Ok(json!({
                            "nudged": true,
                            "task_id": ctx.task_id,
                            "message": nudge_msg,
                        })));
                    }
                    Err(err) => {
                        let _ = reply.send(Err(classify_dom_error(err)));
                    }
                }
                continue;
            }
            SelectBranch::Round(round) => match *round {
                Err(Ok(bus_err)) => {
                    let stop_clean = stop_best_effort!(ctx);
                    let rep = build_error_report(
                        sup,
                        ctx,
                        last_envelope.as_ref(),
                        DelegateError::new(DelegateErrorKind::LocalError, bus_err.to_string()),
                    );
                    return InnerOutcome {
                        report: rep,
                        dirty_tab: !stop_clean,
                        pending_cancel_reply: None,
                    };
                }
                Err(Err(approval_probe)) => {
                    observe_chat_url(sup, ctx, &approval_probe.url);
                    if ctx.approval_policy == ApprovalPolicy::Suspend {
                        if approval_suspended_since.is_none() {
                            approval_suspended_since = Some(Instant::now());
                            notify_approval_required_with(ctx.no_notify);
                            let _ = bus.transition_task(
                                &ctx.task_id,
                                TaskStatus::AwaitingHuman,
                                Some(HumanBlock::ApprovalCard.reason().to_owned()),
                            );
                            sup.tab_leases.mark_suspended(&ctx.target.id, &ctx.task_id);
                        }
                        sup.set_approval_card(&ctx.task_id, approval_probe.approval_card);
                        stability.reset_idle();
                        sleep_remainder(iter_started, Duration::from_millis(400)).await;
                        continue;
                    }
                    let fallback = available_reply(
                        &approval_probe.last_reply_preview,
                        saved_partial_reply.as_deref(),
                    );
                    let rep = finish_human(
                        Arc::clone(sup),
                        Arc::clone(&bus),
                        ctx,
                        last_envelope.clone(),
                        HumanBlock::ApprovalCard,
                        capture_reply!(ctx, fallback.to_owned()),
                    );
                    return InnerOutcome {
                        report: rep,
                        dirty_tab: false,
                        pending_cancel_reply: None,
                    };
                }
                Ok((snapshot, probe_res)) => {
                    if let Ok(obs) = &probe_res {
                        observe_chat_url(sup, ctx, &obs.value.url);
                    }

                    let env = TaskEnvelope {
                        task: snapshot.task,
                        mcp_heartbeat: snapshot.mcp_heartbeat,
                        seq: snapshot.seq,
                        delegate_report: None,
                        ledger_summary: Some(sup.host.ledger_summary()),
                        approval_card: None,
                        can_resume: false,
                        tab_state: sup.tab_leases.tab_state_for_task(&ctx.task_id),
                    };
                    ctx.last_seq = env.seq;

                    if env.task.status.is_terminal() {
                        refresh_chat_url!(sup, ctx);
                        let status = env.task.status;
                        let mut stop_clean = true;
                        if matches!(
                            status,
                            TaskStatus::Cancelled
                                | TaskStatus::TimedOut
                                | TaskStatus::Failed
                                | TaskStatus::RateLimited
                        ) && probe_res.as_ref().map_or(true, |p| {
                            p.value.generating
                                || p.value.thinking
                                || p.value.tool_running
                                || p.value.dom_phase == DomPhase::Unknown
                        }) {
                            stop_clean = stop_best_effort!(ctx);
                        }
                        let reply = if has_partial_output(status) {
                            let preview = probe_res
                                .as_ref()
                                .map_or(stability.last_preview(), |p| &p.value.last_reply_preview);
                            Some(capture_reply!(
                                ctx,
                                available_reply(preview, saved_partial_reply.as_deref()).to_owned()
                            ))
                        } else {
                            None
                        };
                        let rep = build_final_report(
                            &report_context(sup, ctx, Some(&env)),
                            status,
                            reply,
                            None,
                        );
                        return InnerOutcome {
                            report: rep,
                            dirty_tab: !stop_clean,
                            pending_cancel_reply: None,
                        };
                    }

                    last_envelope = Some(env);
                    let obs = match probe_res {
                        Ok(obs) => obs,
                        Err(err) => {
                            finalize_local_bus(
                                &bus,
                                sup,
                                ctx,
                                TaskStatus::Failed,
                                &err.to_string(),
                                vec![err.to_string()],
                                true,
                                false,
                            );
                            let rep = build_error_report(
                                sup,
                                ctx,
                                last_envelope.as_ref(),
                                classify_dom_error(err),
                            );
                            return InnerOutcome {
                                report: rep,
                                dirty_tab: true,
                                pending_cancel_reply: None,
                            };
                        }
                    };
                    if obs.recovered {
                        stability.reset_idle();
                    }
                    let probe = obs.value;
                    let envelope = last_envelope.as_ref();
                    let fallback =
                        available_reply(&probe.last_reply_preview, saved_partial_reply.as_deref());

                    if approval_suspended_since.is_some()
                        && !probe.approval_card_visible
                        && !probe.login_redirect
                        && !probe.captcha_required
                        && !probe.rate_limited
                    {
                        approval_suspended_since = None;
                        sup.set_approval_card(&ctx.task_id, None);
                        let _ = bus.transition_task(&ctx.task_id, TaskStatus::Running, None);
                        sup.tab_leases.mark_resumed(&ctx.target.id, &ctx.task_id);
                        stability.reset_idle();
                        nudge_tracker.clear_wait();
                    }

                    if let Some(block) = HumanBlock::from_probe(&probe) {
                        if probe.web_model.is_some() {
                            ctx.web_meta.web_model = probe.web_model.clone();
                        }
                        if matches!(block, HumanBlock::ApprovalCard)
                            && ctx.approval_policy == ApprovalPolicy::Suspend
                        {
                            if approval_suspended_since.is_none() {
                                approval_suspended_since = Some(Instant::now());
                                notify_approval_required_with(ctx.no_notify);
                                let _ = bus.transition_task(
                                    &ctx.task_id,
                                    TaskStatus::AwaitingHuman,
                                    Some(block.reason().to_owned()),
                                );
                                sup.tab_leases.mark_suspended(&ctx.target.id, &ctx.task_id);
                            }
                            sup.set_approval_card(&ctx.task_id, probe.approval_card);
                            stability.reset_idle();
                            sleep_remainder(iter_started, Duration::from_millis(400)).await;
                            continue;
                        }
                        let rep = finish_human(
                            Arc::clone(sup),
                            Arc::clone(&bus),
                            ctx,
                            envelope.cloned(),
                            block,
                            capture_reply!(ctx, fallback.to_owned()),
                        );
                        let dirty = matches!(block, HumanBlock::Login | HumanBlock::Captcha);
                        return InnerOutcome {
                            report: rep,
                            dirty_tab: dirty,
                            pending_cancel_reply: None,
                        };
                    }

                    if !probe.generating
                        && let Some(ref continue_prompt) = probe.continue_prompt
                    {
                        let prompt_reason = if continue_prompt.prompt_text.trim().is_empty() {
                            "Gemini Web paused on tool call budget (Continue prompt visible)."
                        } else {
                            continue_prompt.prompt_text.as_str()
                        };
                        let _ = bus.transition_task(
                            &ctx.task_id,
                            TaskStatus::ToolBudgetPaused,
                            Some(prompt_reason.to_owned()),
                        );
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if budget_continues < MAX_BUDGET_CONTINUES
                            && remaining >= MIN_CONTINUE_REMAINING
                        {
                            match Box::pin(click_continue_button(
                                &ctx.cdp,
                                &ctx.selectors,
                                Some(continue_prompt.fingerprint),
                            ))
                            .await
                            {
                                Ok(_) => {
                                    budget_continues = budget_continues.saturating_add(1);
                                    let _ = bus.transition_task(
                                        &ctx.task_id,
                                        TaskStatus::Running,
                                        None,
                                    );
                                    stability.reset_idle();
                                    ctx.baseline_replies = probe.reply_count;
                                    nudge_tracker.clear_wait();
                                    sleep_remainder(iter_started, Duration::from_millis(500)).await;
                                    continue;
                                }
                                Err(DomError::ApprovalRequired {
                                    url,
                                    last_reply_preview,
                                }) => {
                                    observe_chat_url(sup, ctx, &url);
                                    let fallback = available_reply(
                                        &last_reply_preview,
                                        saved_partial_reply.as_deref(),
                                    );
                                    if ctx.approval_policy == ApprovalPolicy::Suspend {
                                        approval_suspended_since = Some(Instant::now());
                                        notify_approval_required_with(ctx.no_notify);
                                        let _ = bus.transition_task(
                                            &ctx.task_id,
                                            TaskStatus::AwaitingHuman,
                                            Some(HumanBlock::ApprovalCard.reason().to_owned()),
                                        );
                                        sup.tab_leases.mark_suspended(&ctx.target.id, &ctx.task_id);
                                        sleep_remainder(iter_started, Duration::from_millis(400))
                                            .await;
                                        continue;
                                    }
                                    let rep = finish_human(
                                        Arc::clone(sup),
                                        Arc::clone(&bus),
                                        ctx,
                                        envelope.cloned(),
                                        HumanBlock::ApprovalCard,
                                        capture_reply!(ctx, fallback.to_owned()),
                                    );
                                    return InnerOutcome {
                                        report: rep,
                                        dirty_tab: false,
                                        pending_cancel_reply: None,
                                    };
                                }
                                Err(err) => {
                                    refresh_chat_url!(sup, ctx);
                                    let detail = format!(
                                        "ToolBudgetPaused: failed to click Continue ({err}); {prompt_reason}"
                                    );
                                    let rep = finish_with_fallback_reason(
                                        Arc::clone(sup),
                                        Arc::clone(&bus),
                                        ctx,
                                        envelope.cloned(),
                                        read_reply_opt!(ctx),
                                        fallback.to_owned(),
                                        Some(detail),
                                    );
                                    return InnerOutcome {
                                        report: rep,
                                        dirty_tab: false,
                                        pending_cancel_reply: None,
                                    };
                                }
                            }
                        }
                        refresh_chat_url!(sup, ctx);
                        let detail = if budget_continues >= MAX_BUDGET_CONTINUES {
                            format!(
                                "ToolBudgetPaused: exhausted automatic continue attempts ({MAX_BUDGET_CONTINUES}); {prompt_reason}"
                            )
                        } else {
                            format!(
                                "ToolBudgetPaused: insufficient remaining time to continue; {prompt_reason}"
                            )
                        };
                        let rep = finish_with_fallback_reason(
                            Arc::clone(sup),
                            Arc::clone(&bus),
                            ctx,
                            envelope.cloned(),
                            read_reply_opt!(ctx),
                            fallback.to_owned(),
                            Some(detail),
                        );
                        return InnerOutcome {
                            report: rep,
                            dirty_tab: false,
                            pending_cancel_reply: None,
                        };
                    }

                    if !read_only {
                        let now = Instant::now();
                        let total_calls =
                            envelope.map_or(0, |e| e.mcp_heartbeat.total_calls_for_task);
                        let in_flight = envelope.map_or(0, |e| e.mcp_heartbeat.in_flight_calls);
                        let acceptance_attempts =
                            envelope.map_or(0, |e| e.task.acceptance_attempts);
                        nudge_tracker.observe_activity(
                            now,
                            is_probe_active_or_blocked(&probe),
                            total_calls,
                            in_flight,
                            acceptance_attempts,
                        );
                        if nudge_tracker.is_quiet_timed_out(now, NUDGE_QUIET_TIMEOUT) {
                            refresh_chat_url!(sup, ctx);
                            let rep = finish_with_fallback_reason(
                                Arc::clone(sup),
                                Arc::clone(&bus),
                                ctx,
                                envelope.cloned(),
                                read_reply_opt!(ctx),
                                fallback.to_owned(),
                                None,
                            );
                            return InnerOutcome {
                                report: rep,
                                dirty_tab: false,
                                pending_cancel_reply: None,
                            };
                        }
                    }

                    let heartbeat_active = envelope.is_some_and(|env| {
                        env.mcp_heartbeat.in_flight_calls > 0
                            || (!read_only
                                && recent_activity(&env.mcp_heartbeat, Duration::from_secs(15)))
                    });
                    let has_new_reply = probe.reply_count > ctx.baseline_replies
                        && (read_only || probe.last_reply_len > 0);
                    if !stability.observe(&probe, has_new_reply, heartbeat_active) {
                        sleep_remainder(iter_started, Duration::from_millis(500)).await;
                        continue;
                    }

                    if read_only {
                        let nonce = envelope.and_then(|env| env.task.nonce.as_deref());
                        let Some(nonce) = nonce else {
                            sleep_remainder(iter_started, Duration::from_millis(500)).await;
                            continue;
                        };
                        let Observation {
                            value: (latest, reply),
                            recovered,
                        } = match observe_reply(&mut ctx.cdp, &ctx.selectors).await {
                            Ok(observation) => observation,
                            Err(err) => {
                                finalize_local_bus(
                                    &bus,
                                    sup,
                                    ctx,
                                    TaskStatus::Failed,
                                    &err.to_string(),
                                    vec![err.to_string()],
                                    true,
                                    false,
                                );
                                let rep = build_error_report(
                                    sup,
                                    ctx,
                                    last_envelope.as_ref(),
                                    classify_dom_error(err),
                                );
                                return InnerOutcome {
                                    report: rep,
                                    dirty_tab: true,
                                    pending_cancel_reply: None,
                                };
                            }
                        };
                        if recovered {
                            stability.reset_idle();
                        }
                        observe_chat_url(sup, ctx, &latest.url);
                        if let Some(block) = HumanBlock::from_probe(&latest) {
                            let fallback = available_reply(&reply, saved_partial_reply.as_deref());
                            let rep = finish_human(
                                Arc::clone(sup),
                                Arc::clone(&bus),
                                ctx,
                                envelope.cloned(),
                                block,
                                capture_reply!(ctx, fallback.to_owned()),
                            );
                            return InnerOutcome {
                                report: rep,
                                dirty_tab: matches!(block, HumanBlock::Login | HumanBlock::Captcha),
                                pending_cancel_reply: None,
                            };
                        }
                        let tool_busy = latest.thinking
                            || latest.tool_running
                            || envelope.is_some_and(|e| e.mcp_heartbeat.in_flight_calls > 0);
                        if !stability.observe(
                            &latest,
                            latest.reply_count > ctx.baseline_replies,
                            tool_busy,
                        ) {
                            sleep_remainder(iter_started, Duration::from_millis(500)).await;
                            continue;
                        }
                        if let Some(result) = crate::gemini_dom::extract_nonce_result(&reply, nonce)
                        {
                            refresh_chat_url!(sup, ctx);
                            let rep = finish_nonce_report(
                                Arc::clone(sup),
                                Arc::clone(&bus),
                                ctx,
                                envelope.cloned(),
                                TaskStatus::Completed,
                                result.to_owned(),
                                None,
                            )
                            .await;
                            return InnerOutcome {
                                report: rep,
                                dirty_tab: false,
                                pending_cancel_reply: None,
                            };
                        }
                        if let Some(sentinel) = matching_sentinel_for(
                            &ctx.task_id,
                            ctx.opts.allow_text_sentinel,
                            Some(&reply),
                        ) {
                            refresh_chat_url!(sup, ctx);
                            let rep = finish_with_sentinel(
                                Arc::clone(sup),
                                Arc::clone(&bus),
                                ctx,
                                envelope.cloned(),
                                sentinel,
                                Some(reply.clone()),
                                None,
                            );
                            return InnerOutcome {
                                report: rep,
                                dirty_tab: false,
                                pending_cancel_reply: None,
                            };
                        }
                        if saved_partial_reply.is_some() {
                            let warning = "Gemini Web reply still lacks a valid nonce-delimited result after one follow-up.";
                            refresh_chat_url!(sup, ctx);
                            let rep = finish_nonce_report(
                                Arc::clone(sup),
                                Arc::clone(&bus),
                                ctx,
                                envelope.cloned(),
                                TaskStatus::CompletedUnreported,
                                warning.to_owned(),
                                Some(reply),
                            )
                            .await;
                            return InnerOutcome {
                                report: rep,
                                dirty_tab: false,
                                pending_cancel_reply: None,
                            };
                        }

                        let checkpoint = build_nonce_report(
                            &report_context(sup, ctx, envelope),
                            TaskStatus::CompletedUnreported,
                            "Gemini Web reply lacks a valid nonce-delimited result.",
                            Some(reply.clone()),
                        );
                        if !checkpoint.saved_to_requested_path {
                            let _ = bus.finalize_task(
                                &ctx.task_id,
                                FinalizeTaskRequest {
                                    status: checkpoint.report.status,
                                    summary: Some(checkpoint.report.summary.clone()),
                                    changed_files: Vec::new(),
                                    verification: None,
                                    blockers: checkpoint.report.blockers.clone(),
                                    questions: Vec::new(),
                                    risk_points: checkpoint.report.risk_points.clone(),
                                    abort_inflight: false,
                                    approval_card: false,
                                },
                            );
                            return InnerOutcome {
                                report: checkpoint.report,
                                dirty_tab: false,
                                pending_cancel_reply: None,
                            };
                        }
                        let (open, close) = crate::task_bus::result_delimiters(nonce);
                        let nudge = format!(
                            "Please resend the same result wrapped with {open} and {close}."
                        );
                        match Box::pin(send_follow_up(&ctx.cdp, &ctx.selectors, &nudge)).await {
                            Ok(()) => {
                                saved_partial_reply = Some(reply);
                                ctx.baseline_replies = latest.reply_count;
                                stability.reset_idle();
                            }
                            Err(DomError::ApprovalRequired {
                                url,
                                last_reply_preview,
                            }) => {
                                observe_chat_url(sup, ctx, &url);
                                let fallback =
                                    available_reply(&last_reply_preview, Some(reply.as_str()));
                                let rep = finish_human(
                                    Arc::clone(sup),
                                    Arc::clone(&bus),
                                    ctx,
                                    envelope.cloned(),
                                    HumanBlock::ApprovalCard,
                                    capture_reply!(ctx, fallback.to_owned()),
                                );
                                return InnerOutcome {
                                    report: rep,
                                    dirty_tab: false,
                                    pending_cancel_reply: None,
                                };
                            }
                            Err(_) => {
                                let warning = "Gemini Web reply lacks a valid nonce-delimited result and the follow-up could not be confirmed.";
                                let latest_reply = capture_reply!(ctx, reply.clone());
                                let rep = finish_nonce_report(
                                    Arc::clone(sup),
                                    Arc::clone(&bus),
                                    ctx,
                                    envelope.cloned(),
                                    TaskStatus::CompletedUnreported,
                                    warning.to_owned(),
                                    Some(latest_reply),
                                )
                                .await;
                                return InnerOutcome {
                                    report: rep,
                                    dirty_tab: false,
                                    pending_cancel_reply: None,
                                };
                            }
                        }
                        continue;
                    }

                    if !is_probe_idle_for_nudge(&probe) {
                        sleep_remainder(iter_started, Duration::from_millis(500)).await;
                        continue;
                    }

                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if nudge_tracker.can_nudge(ctx.opts.nudge_once)
                        && remaining >= MIN_NUDGE_REMAINING
                    {
                        let reply_text = capture_reply!(ctx, fallback.to_owned());
                        let nudge = build_nudge_message(&ctx.task_id, &reply_text);
                        match Box::pin(send_follow_up(&ctx.cdp, &ctx.selectors, &nudge)).await {
                            Ok(()) => {
                                let total_calls =
                                    envelope.map_or(0, |e| e.mcp_heartbeat.total_calls_for_task);
                                let acceptance_attempts =
                                    envelope.map_or(0, |e| e.task.acceptance_attempts);
                                ctx.baseline_replies = probe.reply_count;
                                stability.reset_idle();
                                nudge_tracker.record_sent(
                                    Instant::now(),
                                    total_calls,
                                    acceptance_attempts,
                                );
                                continue;
                            }
                            Err(DomError::ApprovalRequired {
                                url,
                                last_reply_preview,
                            }) => {
                                observe_chat_url(sup, ctx, &url);
                                let fallback =
                                    available_reply(&last_reply_preview, Some(reply_text.as_str()));
                                if ctx.approval_policy == ApprovalPolicy::Suspend {
                                    approval_suspended_since = Some(Instant::now());
                                    notify_approval_required_with(ctx.no_notify);
                                    let _ = bus.transition_task(
                                        &ctx.task_id,
                                        TaskStatus::AwaitingHuman,
                                        Some(HumanBlock::ApprovalCard.reason().to_owned()),
                                    );
                                    sup.tab_leases.mark_suspended(&ctx.target.id, &ctx.task_id);
                                    sleep_remainder(iter_started, Duration::from_millis(400)).await;
                                    continue;
                                }
                                let rep = finish_human(
                                    Arc::clone(sup),
                                    Arc::clone(&bus),
                                    ctx,
                                    envelope.cloned(),
                                    HumanBlock::ApprovalCard,
                                    capture_reply!(ctx, fallback.to_owned()),
                                );
                                return InnerOutcome {
                                    report: rep,
                                    dirty_tab: false,
                                    pending_cancel_reply: None,
                                };
                            }
                            Err(err) if matches!(err, DomError::Cdp(_)) => {
                                finalize_local_bus(
                                    &bus,
                                    sup,
                                    ctx,
                                    TaskStatus::Failed,
                                    &err.to_string(),
                                    vec![err.to_string()],
                                    true,
                                    false,
                                );
                                let rep = build_error_report(
                                    sup,
                                    ctx,
                                    last_envelope.as_ref(),
                                    classify_dom_error(err),
                                );
                                return InnerOutcome {
                                    report: rep,
                                    dirty_tab: true,
                                    pending_cancel_reply: None,
                                };
                            }
                            Err(_) => {
                                refresh_chat_url!(sup, ctx);
                                let rep = finish_with_fallback_reason(
                                    Arc::clone(sup),
                                    Arc::clone(&bus),
                                    ctx,
                                    envelope.cloned(),
                                    read_reply_opt!(ctx),
                                    fallback.to_owned(),
                                    None,
                                );
                                return InnerOutcome {
                                    report: rep,
                                    dirty_tab: false,
                                    pending_cancel_reply: None,
                                };
                            }
                        }
                    }

                    refresh_chat_url!(sup, ctx);
                    let rep = finish_with_fallback_reason(
                        Arc::clone(sup),
                        Arc::clone(&bus),
                        ctx,
                        envelope.cloned(),
                        read_reply_opt!(ctx),
                        fallback.to_owned(),
                        None,
                    );
                    return InnerOutcome {
                        report: rep,
                        dirty_tab: false,
                        pending_cancel_reply: None,
                    };
                }
            },
        }
    }
}

async fn handle_cancel(
    sup: Arc<DelegateSupervisor>,
    bus: Arc<TaskBus>,
    ctx: &mut SpawnContext,
    abort_inflight: bool,
    pending_cancel_reply: Option<oneshot::Sender<Result<serde_json::Value, DelegateError>>>,
    last_envelope: Option<TaskEnvelope>,
) -> InnerOutcome {
    if let Ok(rec) = bus.cancel_task(&ctx.task_id)
        && rec.status == TaskStatus::Cancelled
    {
        bus.arm_revocation_barrier(&ctx.task_id, TaskStatus::Cancelled);
    }
    if abort_inflight {
        sup.host.execution_guard().cancel_all();
    }
    let stop_clean = stop_best_effort!(ctx);
    refresh_chat_url!(&sup, ctx);
    let rep = build_final_report(
        &report_context(&sup, ctx, last_envelope.as_ref()),
        TaskStatus::Cancelled,
        None,
        Some("Cancelled".into()),
    );
    InnerOutcome {
        report: rep,
        dirty_tab: !stop_clean,
        pending_cancel_reply,
    }
}

fn report_context<'a>(
    sup: &Arc<DelegateSupervisor>,
    ctx: &'a SpawnContext,
    envelope: Option<&'a TaskEnvelope>,
) -> ReportContext<'a> {
    let report_override = if ctx.is_cross_review_child {
        ctx.runtime_report_path.as_deref()
    } else if ctx.managed {
        ctx.runtime_report_path
            .as_deref()
            .or(ctx.user_report_path.as_deref())
    } else {
        ctx.user_report_path.as_deref()
    };
    let _ = sup;
    ReportContext {
        task_id: &ctx.task_id,
        started: ctx.started,
        chat_url: Some(ctx.current_url.clone()),
        web_meta: &ctx.web_meta,
        requested_models: &ctx.opts.web_model_candidates,
        envelope,
        workspace_root: ctx.workspace_root.as_deref(),
        report_path_override: report_override,
        paths: ctx.paths.as_ref(),
        redactor: &ctx.redactor,
    }
}

fn report_context_with_paths<'a>(
    ctx: &'a SpawnContext,
    envelope: Option<&'a TaskEnvelope>,
) -> ReportContext<'a> {
    let report_override = if ctx.is_cross_review_child {
        ctx.runtime_report_path.as_deref()
    } else if ctx.managed {
        ctx.runtime_report_path
            .as_deref()
            .or(ctx.user_report_path.as_deref())
    } else {
        ctx.user_report_path.as_deref()
    };
    ReportContext {
        task_id: &ctx.task_id,
        started: ctx.started,
        chat_url: Some(ctx.current_url.clone()),
        web_meta: &ctx.web_meta,
        requested_models: &ctx.opts.web_model_candidates,
        envelope,
        workspace_root: ctx.workspace_root.as_deref(),
        report_path_override: report_override,
        paths: ctx.paths.as_ref(),
        redactor: &ctx.redactor,
    }
}

fn observe_chat_url(sup: &Arc<DelegateSupervisor>, ctx: &mut SpawnContext, candidate: &str) {
    if !candidate.is_empty()
        && (is_specific_gemini_chat_url(candidate)
            || !is_specific_gemini_chat_url(&ctx.current_url))
    {
        ctx.current_url = candidate.to_owned();
    }
    sup.tab_leases.observe_url(
        &ctx.target.id,
        &ctx.task_id,
        candidate,
        ctx.web_meta.ui_mode.as_deref(),
        ctx.web_meta.web_model.as_deref(),
        ctx.persist_legacy_session && !ctx.managed,
        ctx.paths.as_ref(),
    );
}

#[allow(clippy::too_many_arguments)]
fn finalize_local_bus(
    bus: &TaskBus,
    sup: &Arc<DelegateSupervisor>,
    ctx: &SpawnContext,
    status: TaskStatus,
    summary: &str,
    blockers: Vec<String>,
    abort_inflight: bool,
    approval_card: bool,
) {
    let _ = bus.finalize_task(
        &ctx.task_id,
        FinalizeTaskRequest {
            status,
            summary: Some(summary.to_owned()),
            changed_files: Vec::new(),
            verification: None,
            blockers,
            questions: Vec::new(),
            risk_points: Vec::new(),
            abort_inflight: false,
            approval_card,
        },
    );
    if abort_inflight {
        sup.host.execution_guard().cancel_all();
    }
}

fn finish_human(
    sup: Arc<DelegateSupervisor>,
    bus: Arc<TaskBus>,
    ctx: &SpawnContext,
    envelope: Option<TaskEnvelope>,
    block: HumanBlock,
    reply: String,
) -> DelegateReport {
    if let HumanBlock::RateLimited(retry) = block {
        let model = ctx
            .web_meta
            .web_model
            .as_deref()
            .or_else(|| ctx.opts.web_model_candidates.first().map(String::as_str))
            .unwrap_or("*");
        let redacted_model = ctx.redactor.redact(TextKind::Source, model);
        let _ = sup.host.record_model_cooldown(redacted_model, retry);
        let reason = block.reason();
        finalize_local_bus(
            &bus,
            &sup,
            ctx,
            TaskStatus::RateLimited,
            reason,
            Vec::new(),
            false,
            false,
        );
        let mut rep = build_final_report(
            &report_context_with_paths(ctx, envelope.as_ref()),
            TaskStatus::RateLimited,
            Some(reply),
            Some(reason.into()),
        );
        rep.retry_after_sec = Some(retry);
        update_persisted_full_report(&mut rep);
        return rep;
    }

    let approval_card = matches!(block, HumanBlock::ApprovalCard);
    if approval_card {
        notify_approval_required_with(ctx.no_notify);
    }
    let reason = block.reason();
    finalize_local_bus(
        &bus,
        &sup,
        ctx,
        TaskStatus::NeedsHuman,
        reason,
        vec![reason.to_owned()],
        false,
        approval_card,
    );
    build_human_report(
        &report_context_with_paths(ctx, envelope.as_ref()),
        reason,
        reply,
    )
}

#[allow(clippy::too_many_arguments)]
async fn finish_nonce_report(
    sup: Arc<DelegateSupervisor>,
    bus: Arc<TaskBus>,
    ctx: &SpawnContext,
    envelope: Option<TaskEnvelope>,
    status: TaskStatus,
    summary: String,
    partial_reply: Option<String>,
) -> DelegateReport {
    let report = build_nonce_report(
        &report_context_with_paths(ctx, envelope.as_ref()),
        status,
        &summary,
        partial_reply,
    )
    .report;
    let _ = bus.finalize_task(
        &ctx.task_id,
        FinalizeTaskRequest {
            status: report.status,
            summary: Some(report.summary.clone()),
            changed_files: Vec::new(),
            verification: None,
            blockers: report.blockers.clone(),
            questions: Vec::new(),
            risk_points: report.risk_points.clone(),
            abort_inflight: false,
            approval_card: false,
        },
    );
    let _ = sup;
    report
}

fn finish_with_sentinel(
    sup: Arc<DelegateSupervisor>,
    bus: Arc<TaskBus>,
    ctx: &SpawnContext,
    envelope: Option<TaskEnvelope>,
    sentinel: SentinelDone,
    reply: Option<String>,
    git_stat: Option<String>,
) -> DelegateReport {
    let has_acceptance = !ctx.opts.acceptance_commands.is_empty()
        || envelope
            .as_ref()
            .is_some_and(|e| !e.task.acceptance_commands.is_empty());
    let mut risk_points = sentinel.risk_points;
    let mut blockers = sentinel.blockers;
    let status = if has_acceptance && sentinel.status == crate::task_bus::ReportStatus::Completed {
        let reason = "跳过 report_task_done，服务端验收门未执行".to_owned();
        if !risk_points.iter().any(|r| r == &reason) {
            risk_points.push(reason.clone());
        }
        if !blockers.iter().any(|b| b == &reason) {
            blockers.push(reason);
        }
        TaskStatus::CompletedUnreported
    } else {
        sentinel.status.into()
    };
    let git_stat = git_stat.unwrap_or_else(|| {
        ctx.workspace_root
            .as_deref()
            .map(compute_git_diff_stat)
            .unwrap_or_default()
    });
    let _ = bus.finalize_task(
        &ctx.task_id,
        FinalizeTaskRequest {
            status,
            summary: Some(sentinel.summary.clone()),
            changed_files: sentinel.changed_files.clone(),
            verification: sentinel.verification.clone(),
            blockers: blockers.clone(),
            questions: sentinel.questions.clone(),
            risk_points: Vec::new(),
            abort_inflight: false,
            approval_card: false,
        },
    );
    let _ = sup;
    assemble_and_persist_reports(
        &report_context_with_paths(ctx, envelope.as_ref()),
        status,
        ReportAssemblyInput {
            summary: sentinel.summary,
            changed_files: sentinel.changed_files,
            verification: sentinel.verification,
            git_stat,
            risk_points,
            questions: sentinel.questions,
            blockers,
            web_reply_excerpt: reply,
            action_required: None,
            allow_compact_excerpt: false,
        },
    )
    .report
}

fn finish_with_fallback_reason(
    sup: Arc<DelegateSupervisor>,
    bus: Arc<TaskBus>,
    ctx: &SpawnContext,
    envelope: Option<TaskEnvelope>,
    reply: Option<String>,
    reply_preview: String,
    reason_override: Option<String>,
) -> DelegateReport {
    let git_stat = ctx
        .workspace_root
        .as_deref()
        .map(compute_git_diff_stat)
        .unwrap_or_default();
    if let Some(reason) = reason_override {
        let blockers = vec![reason.clone()];
        finalize_local_bus(
            &bus,
            &sup,
            ctx,
            TaskStatus::CompletedUnreported,
            &reason,
            blockers.clone(),
            false,
            false,
        );
        return assemble_and_persist_reports(
            &report_context_with_paths(ctx, envelope.as_ref()),
            TaskStatus::CompletedUnreported,
            ReportAssemblyInput {
                summary: reason.clone(),
                git_stat,
                blockers,
                web_reply_excerpt: Some(reply.unwrap_or(reply_preview)),
                action_required: Some(reason),
                allow_compact_excerpt: true,
                ..Default::default()
            },
        )
        .report;
    }
    if let Some(sentinel) =
        matching_sentinel_for(&ctx.task_id, ctx.opts.allow_text_sentinel, reply.as_deref())
    {
        return finish_with_sentinel(sup, bus, ctx, envelope, sentinel, reply, Some(git_stat));
    }
    let looks_like_question = git_stat.trim().is_empty()
        && reply
            .as_deref()
            .is_some_and(|text| text.trim_end().ends_with(['?', '？']));
    let status = if looks_like_question {
        TaskStatus::NeedsInput
    } else {
        TaskStatus::CompletedUnreported
    };
    let fallback_summary = if looks_like_question {
        "Gemini Web asked a clarifying question; see web_reply_excerpt."
    } else {
        "Gemini Web finished without calling report_task_done; see web_reply_excerpt and git_diff_stat."
    };
    finalize_local_bus(
        &bus,
        &sup,
        ctx,
        status,
        fallback_summary,
        Vec::new(),
        false,
        false,
    );
    build_final_report(
        &report_context_with_paths(ctx, envelope.as_ref()),
        status,
        Some(reply.unwrap_or(reply_preview)),
        None,
    )
}

fn build_error_report(
    sup: &Arc<DelegateSupervisor>,
    ctx: &SpawnContext,
    envelope: Option<&TaskEnvelope>,
    err: DelegateError,
) -> DelegateReport {
    let status = if err.kind == DelegateErrorKind::RateLimited {
        TaskStatus::RateLimited
    } else {
        TaskStatus::Failed
    };
    let mut rep = assemble_and_persist_reports(
        &report_context(sup, ctx, envelope),
        status,
        ReportAssemblyInput {
            summary: err.message.clone(),
            blockers: vec![err.message],
            git_stat: ctx
                .workspace_root
                .as_deref()
                .map(compute_git_diff_stat)
                .unwrap_or_default(),
            allow_compact_excerpt: true,
            ..Default::default()
        },
    )
    .report;
    rep.exit_code = err.kind.exit_code();
    rep.exit_reason = err.kind.reason().to_owned();
    let _ = exit_code_for_status;
    let _ = exit_reason_for_status;
    rep
}
