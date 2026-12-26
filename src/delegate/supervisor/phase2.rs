use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::gemini_dom::{DomError, DomPhase, PageProbe};
use crate::task_bus::{FinalizeTaskRequest, TaskBus, TaskSnapshot, TaskStatus, TaskTemplate};

use super::super::monitor::{Observation, observe_page, observe_reply};
use super::super::report::{DelegateReport, has_partial_output};
use super::super::session::{TaskEnvelope, classify_dom_error, is_specific_gemini_chat_url};
use super::super::tab_lease::TabLeaseState;
use super::super::watchdog::{
    ConnectingStallTracker, HumanBlock, MAX_BUDGET_CONTINUES, MIN_CONTINUE_REMAINING,
    MIN_NUDGE_REMAINING, NUDGE_QUIET_TIMEOUT, NudgeTracker, ReplyBaseline, ReplyStability,
    STOP_GENERATION_TIMEOUT, available_reply, build_connecting_resume_prompt, build_nonce_report,
    build_nudge_message, is_probe_active_or_blocked, is_probe_idle_for_nudge,
    matching_sentinel_for, recent_activity, sleep_remainder,
};
use super::super::{DelegateError, DelegateErrorKind};
use super::launch::{SpawnContext, copy_report_file};
use super::phase2_report::LocalFinalize;
use super::{ApprovalPolicy, DelegateSupervisor, SupervisorCommand};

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

pub(super) struct InnerOutcome {
    pub(super) report: DelegateReport,
    pub(super) dirty_tab: bool,
    pub(super) pending_cancel_reply:
        Option<oneshot::Sender<Result<serde_json::Value, DelegateError>>>,
}

type RoundOutput = Result<
    (TaskSnapshot, Result<Observation<PageProbe>, DomError>),
    Result<crate::task_bus::TaskBusError, PageProbe>,
>;

pub(super) struct Phase2Runner {
    pub(super) sup: Arc<DelegateSupervisor>,
    pub(super) bus: Arc<TaskBus>,
    pub(super) ctx: SpawnContext,
    pub(super) deadline: Instant,
    pub(super) read_only: bool,
    pub(super) stability: ReplyStability,
    pub(super) saved_partial_reply: Option<String>,
    pub(super) nudge_tracker: NudgeTracker,
    pub(super) connecting_stall: ConnectingStallTracker,
    pub(super) budget_continues: u8,
    pub(super) last_envelope: Option<TaskEnvelope>,
    pub(super) approval_suspended_since: Option<Instant>,
    pub(super) notified_approval_fingerprint: Option<u32>,
    pub(super) notification_dismiss: Option<CancellationToken>,
}

impl Drop for Phase2Runner {
    fn drop(&mut self) {
        self.dismiss_approval_notification();
    }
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
            outcome.report.update_persisted_full();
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
    ctx: Box<SpawnContext>,
    mut cmd_rx: mpsc::Receiver<SupervisorCommand>,
    cancel_tok: CancellationToken,
) -> LoopOutcome {
    let Some(bus) = sup.host.active_tools().task_bus() else {
        let meta = FinalizeReportMeta::from_ctx(&ctx);
        let err = DelegateError::new(
            DelegateErrorKind::GatewayUnreachable,
            "task bus unavailable",
        );
        let report = super::super::report::ReportContext {
            task_id: &ctx.task_id,
            started: ctx.started,
            chat_url: Some(ctx.current_url.clone()),
            web_meta: &ctx.web_meta,
            requested_models: &ctx.opts.web_model_candidates,
            envelope: None,
            workspace_root: ctx.workspace_root.as_deref(),
            report_path_override: ctx.user_report_path.as_deref(),
            paths: ctx.paths.as_ref(),
            redactor: &ctx.redactor,
        }
        .assemble_and_persist(
            TaskStatus::Failed,
            super::super::report::ReportAssemblyInput {
                summary: err.message.clone(),
                blockers: vec![err.message],
                allow_compact_excerpt: true,
                ..Default::default()
            },
        )
        .report;
        let paths = sup.host.paths();
        sup.tab_leases.finish_task(
            &ctx.target.id,
            &ctx.task_id,
            TabLeaseState::Dirty,
            Some(&ctx.current_url),
            ctx.web_meta.ui_mode.as_deref(),
            ctx.web_meta.web_model.as_deref(),
            false,
            paths.as_ref(),
        );
        return LoopOutcome {
            meta,
            opts: ctx.opts,
            workspace_root: ctx.workspace_root,
            selectors: ctx.selectors,
            no_notify: ctx.no_notify,
            report,
            pending_cancel_reply: None,
        };
    };

    let mut runner = Phase2Runner::new(Arc::clone(&sup), bus, *ctx);
    let mut outcome = runner.run(&mut cmd_rx, cancel_tok).await;
    let tab_state = if outcome.dirty_tab {
        TabLeaseState::Dirty
    } else {
        TabLeaseState::Idle
    };
    let is_isolated = runner
        .last_envelope
        .as_ref()
        .is_some_and(|e| e.task.isolation_branch.is_some());
    outcome
        .report
        .apply_factual_state(Some(tab_state), is_isolated);
    outcome.report.update_persisted_full();
    tracing::info!(
        task_id = %runner.ctx.task_id,
        target_id = %runner.ctx.target.id,
        status = ?outcome.report.status,
        exit_code = outcome.report.exit_code,
        tab_state = ?tab_state,
        duration_ms = outcome.report.duration_ms,
        "supervisor phase 2 finished"
    );
    let paths = sup.host.paths();
    sup.tab_leases.finish_task(
        &runner.ctx.target.id,
        &runner.ctx.task_id,
        tab_state,
        Some(&runner.ctx.current_url),
        runner.ctx.web_meta.ui_mode.as_deref(),
        runner.ctx.web_meta.web_model.as_deref(),
        runner.ctx.persist_legacy_session
            && !runner.ctx.managed
            && is_specific_gemini_chat_url(&runner.ctx.current_url),
        paths.as_ref(),
    );
    LoopOutcome {
        meta: FinalizeReportMeta::from_ctx(&runner.ctx),
        opts: runner.ctx.opts.clone(),
        workspace_root: runner.ctx.workspace_root.clone(),
        selectors: runner.ctx.selectors.clone(),
        no_notify: runner.ctx.no_notify,
        report: outcome.report,
        pending_cancel_reply: outcome.pending_cancel_reply,
    }
}

impl Phase2Runner {
    fn new(sup: Arc<DelegateSupervisor>, bus: Arc<TaskBus>, ctx: SpawnContext) -> Self {
        let deadline = Instant::now() + Duration::from_secs(ctx.opts.timeout_sec.max(5));
        let read_only = ctx.opts.template.is_some_and(TaskTemplate::is_read_only);
        let approval_suspended_since = ctx.initial_approval_pending.then(Instant::now);
        let connecting_stall = ConnectingStallTracker::from_config_or_env(ctx.connecting_stall_sec);
        Self {
            sup,
            bus,
            ctx,
            deadline,
            read_only,
            stability: ReplyStability::default(),
            saved_partial_reply: None,
            nudge_tracker: NudgeTracker::default(),
            connecting_stall,
            budget_continues: 0,
            last_envelope: None,
            approval_suspended_since,
            notified_approval_fingerprint: None,
            notification_dismiss: None,
        }
    }

    pub(super) async fn capture_reply(&self, fallback: String) -> String {
        match self.ctx.selectors.read_last_reply(&self.ctx.cdp).await {
            Ok(reply) if !reply.is_empty() => reply,
            _ => fallback,
        }
    }

    pub(super) async fn stop_best_effort(&self) -> bool {
        timeout(
            STOP_GENERATION_TIMEOUT,
            self.ctx.selectors.stop_generation(&self.ctx.cdp),
        )
        .await
        .is_ok_and(|r| r.is_ok())
    }

    pub(super) async fn read_reply_opt(&self) -> Option<String> {
        self.ctx.selectors.read_last_reply(&self.ctx.cdp).await.ok()
    }

    pub(super) fn observe_chat_url(&mut self, candidate: &str) {
        if !candidate.is_empty()
            && (is_specific_gemini_chat_url(candidate)
                || !is_specific_gemini_chat_url(&self.ctx.current_url))
        {
            self.ctx.current_url = candidate.to_owned();
        }
        self.sup.tab_leases.observe_url(
            &self.ctx.target.id,
            &self.ctx.task_id,
            candidate,
            self.ctx.web_meta.ui_mode.as_deref(),
            self.ctx.web_meta.web_model.as_deref(),
            self.ctx.persist_legacy_session && !self.ctx.managed,
            self.ctx.paths.as_ref(),
        );
    }

    pub(super) async fn refresh_chat_url(&mut self) {
        if !is_specific_gemini_chat_url(&self.ctx.current_url)
            && let Ok(Ok(val)) = tokio::time::timeout(
                Duration::from_millis(800),
                self.ctx.cdp.eval_json("location.href || ''"),
            )
            .await
            && let Some(fresh_url) = val.as_str()
            && !fresh_url.is_empty()
            && is_specific_gemini_chat_url(fresh_url)
        {
            self.ctx.current_url = fresh_url.to_owned();
        }
        self.sup.tab_leases.observe_url(
            &self.ctx.target.id,
            &self.ctx.task_id,
            &self.ctx.current_url,
            self.ctx.web_meta.ui_mode.as_deref(),
            self.ctx.web_meta.web_model.as_deref(),
            self.ctx.persist_legacy_session && !self.ctx.managed,
            self.ctx.paths.as_ref(),
        );
    }

    async fn run(
        &mut self,
        cmd_rx: &mut mpsc::Receiver<SupervisorCommand>,
        cancel_tok: CancellationToken,
    ) -> InnerOutcome {
        if self.approval_suspended_since.is_some() {
            let initial_card = self.ctx.initial_approval_card.take();
            self.maybe_notify_approval(initial_card);
        }
        loop {
            let iter_started = Instant::now();
            if let Some(outcome) = self.check_deadlines(iter_started).await {
                return outcome;
            }

            let wait_timeout_ms = if self.approval_suspended_since.is_some() {
                500
            } else {
                2000
            };
            let wait_bus = Arc::clone(&self.bus);
            let wait_task_id = self.ctx.task_id.clone();
            let wait_last_seq = self.ctx.last_seq;
            let wait_fut = async move {
                wait_bus
                    .wait_for_change(
                        &wait_task_id,
                        wait_last_seq,
                        Duration::from_millis(wait_timeout_ms),
                    )
                    .await
            };
            let probe_selectors = self.ctx.selectors.clone();
            let probe_fut = async {
                match observe_page(&mut self.ctx.cdp, &probe_selectors).await {
                    Ok(obs) if obs.value.approval_card_visible => Err(obs.value),
                    other => Ok(other),
                }
            };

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

            let outcome = match branch {
                SelectBranch::Cancelled => Some(self.handle_cancel(true, None).await),
                SelectBranch::Command(cmd) => self.handle_command(cmd).await,
                SelectBranch::Round(round) => self.handle_round(iter_started, *round).await,
            };
            if let Some(done) = outcome {
                return done;
            }
        }
    }

    async fn check_deadlines(&mut self, iter_started: Instant) -> Option<InnerOutcome> {
        if let Some(since) = self.approval_suspended_since
            && since.elapsed() >= Duration::from_secs(self.ctx.opts.approval_timeout_sec.max(5))
        {
            self.refresh_chat_url().await;
            let fallback = available_reply(
                self.stability.last_preview(),
                self.saved_partial_reply.as_deref(),
            )
            .to_owned();
            let reply = self.capture_reply(fallback).await;
            let rep =
                self.finish_human(self.last_envelope.as_ref(), HumanBlock::ApprovalCard, reply);
            return Some(InnerOutcome {
                report: rep,
                dirty_tab: false,
                pending_cancel_reply: None,
            });
        }

        if iter_started >= self.deadline {
            self.refresh_chat_url().await;
            let reason = match self.connecting_stall.stalled_app() {
                Some(app) => format!(
                    "Delegation timed out while Gemini Web remained stuck on \"Connecting to {app}\" with idle local MCP heartbeat (retry or use --task-reasoning everyday / Helium if Neon remains unresponsive)"
                ),
                None => "Delegation exceeded --timeout-sec".to_owned(),
            };
            let fallback = available_reply(
                self.stability.last_preview(),
                self.saved_partial_reply.as_deref(),
            )
            .to_owned();
            self.finalize_local_bus(LocalFinalize {
                status: TaskStatus::TimedOut,
                summary: &reason,
                blockers: vec![reason.clone()],
                abort_inflight: true,
                approval_card: false,
            });
            let stop_clean = self.stop_best_effort().await;
            let reply = self.capture_reply(fallback).await;
            let rep = self
                .report_context(self.last_envelope.as_ref())
                .build_final_report(TaskStatus::TimedOut, Some(reply), Some(reason));
            return Some(InnerOutcome {
                report: rep,
                dirty_tab: !stop_clean,
                pending_cancel_reply: None,
            });
        }

        None
    }

    async fn handle_round(
        &mut self,
        iter_started: Instant,
        round: RoundOutput,
    ) -> Option<InnerOutcome> {
        let (snapshot, probe_res) = match round {
            Err(Ok(bus_err)) => {
                let stop_clean = self.stop_best_effort().await;
                let rep = self.build_error_report(
                    self.last_envelope.as_ref(),
                    DelegateError::new(DelegateErrorKind::LocalError, bus_err.to_string()),
                );
                return Some(InnerOutcome {
                    report: rep,
                    dirty_tab: !stop_clean,
                    pending_cancel_reply: None,
                });
            }
            Err(Err(approval_probe)) => {
                return self
                    .handle_approval_probe(iter_started, approval_probe)
                    .await;
            }
            Ok(pair) => pair,
        };

        if let Ok(obs) = &probe_res {
            self.observe_chat_url(&obs.value.url);
        }

        let env = TaskEnvelope {
            task: snapshot.task,
            mcp_heartbeat: snapshot.mcp_heartbeat,
            seq: snapshot.seq,
            delegate_report: None,
            ledger_summary: Some(self.sup.host.ledger_summary()),
            approval_card: None,
            can_resume: false,
            tab_state: self.sup.tab_leases.tab_state_for_task(&self.ctx.task_id),
        };
        self.ctx.last_seq = env.seq;

        if env.task.status.is_terminal() {
            return Some(self.handle_terminal_bus_status(env, probe_res).await);
        }

        self.last_envelope = Some(env);
        let obs = match probe_res {
            Ok(obs) => obs,
            Err(err) => {
                self.finalize_local_bus(LocalFinalize {
                    status: TaskStatus::Failed,
                    summary: &err.to_string(),
                    blockers: vec![err.to_string()],
                    abort_inflight: true,
                    approval_card: false,
                });
                let rep =
                    self.build_error_report(self.last_envelope.as_ref(), classify_dom_error(err));
                return Some(InnerOutcome {
                    report: rep,
                    dirty_tab: true,
                    pending_cancel_reply: None,
                });
            }
        };
        if obs.recovered {
            self.stability.reset_idle();
        }
        let probe = obs.value;
        if probe.web_model.is_some() {
            self.ctx.web_meta.web_model = probe.web_model.clone();
        }

        if self.approval_suspended_since.is_some()
            && !probe.approval_card_visible
            && !probe.login_redirect
            && !probe.captcha_required
            && !probe.rate_limited
        {
            self.resume_from_approval();
        }

        if let Some(block) = HumanBlock::from_probe(&probe) {
            return self.handle_human_block(iter_started, probe, block).await;
        }

        if !probe.generating && probe.continue_prompt.is_some() {
            return self.handle_continue_prompt(iter_started, &probe).await;
        }

        let fallback = available_reply(
            &probe.last_reply_preview,
            self.saved_partial_reply.as_deref(),
        )
        .to_owned();

        if !self.read_only
            && let Some(outcome) = self.check_writable_nudge_quiet(&probe, &fallback).await
        {
            return Some(outcome);
        }

        let heartbeat_active = self.last_envelope.as_ref().is_some_and(|env| {
            env.mcp_heartbeat.in_flight_calls > 0
                || (!self.read_only && recent_activity(&env.mcp_heartbeat, Duration::from_secs(15)))
        });
        let has_new_reply =
            self.ctx.baseline.has_new_reply(&probe) && (self.read_only || probe.last_reply_len > 0);
        if self.approval_suspended_since.is_none()
            && let Some(stalled_app) = self.connecting_stall.observe(
                &probe,
                has_new_reply,
                self.last_envelope.as_ref(),
                iter_started,
            )
            && self.deadline.saturating_duration_since(Instant::now()) > Duration::from_secs(8)
        {
            if let Some(done) = self
                .recover_connecting_stall(iter_started, &stalled_app)
                .await
            {
                return Some(done);
            }
            sleep_remainder(iter_started, Duration::from_millis(500)).await;
            return None;
        }
        if !self
            .stability
            .observe(&probe, has_new_reply, heartbeat_active)
        {
            sleep_remainder(iter_started, Duration::from_millis(500)).await;
            return None;
        }

        if self.read_only {
            return self.handle_read_only_stable(iter_started).await;
        }

        self.handle_writable_idle(iter_started, &probe, fallback)
            .await
    }

    async fn recover_connecting_stall(
        &mut self,
        iter_started: Instant,
        stalled_app: &str,
    ) -> Option<InnerOutcome> {
        self.connecting_stall.mark_recovery_attempted();
        let live_snap = self.bus.get_task(&self.ctx.task_id).ok();
        if let Some(snap) = &live_snap
            && snap.task.status.is_terminal()
        {
            let env = TaskEnvelope {
                task: snap.task.clone(),
                mcp_heartbeat: snap.mcp_heartbeat.clone(),
                seq: snap.seq,
                delegate_report: None,
                ledger_summary: Some(self.sup.host.ledger_summary()),
                approval_card: None,
                can_resume: false,
                tab_state: self.sup.tab_leases.tab_state_for_task(&self.ctx.task_id),
            };
            self.ctx.last_seq = env.seq;
            self.refresh_chat_url().await;
            let rep = self.report_context(Some(&env)).build_final_report(
                env.task.status,
                self.saved_partial_reply.clone(),
                None,
            );
            return Some(InnerOutcome {
                report: rep,
                dirty_tab: false,
                pending_cancel_reply: None,
            });
        }

        let live_hb = live_snap
            .as_ref()
            .map(|s| &s.mcp_heartbeat)
            .or_else(|| self.last_envelope.as_ref().map(|e| &e.mcp_heartbeat));
        let still_idle =
            live_hb.is_none_or(|hb| hb.in_flight_calls == 0 && !hb.has_successful_business_tool);
        if !still_idle {
            return None;
        }

        let task_claimed = live_hb.is_some_and(|hb| hb.total_calls_for_task > 0);
        let resume_prompt =
            build_connecting_resume_prompt(&self.ctx.task_id, self.read_only, task_claimed);
        tracing::warn!(
            task_id = %self.ctx.task_id,
            app = stalled_app,
            task_claimed,
            "Gemini Web stalled on connecting status with idle MCP heartbeat; stopping wedged turn and resuming in place"
        );

        let stop_timeout =
            Duration::from_secs(6).min(self.deadline.saturating_duration_since(Instant::now()));
        let recovery_res = match Box::pin(self.ctx.selectors.stop_and_wait_idle(
            &self.ctx.cdp,
            &self.ctx.current_url,
            stop_timeout,
        ))
        .await
        {
            Ok(stopped_probe) => Box::pin(
                self.ctx
                    .selectors
                    .send_follow_up(&self.ctx.cdp, &resume_prompt),
            )
            .await
            .map(|()| stopped_probe),
            Err(err) => Err(err),
        };

        match recovery_res {
            Ok(stopped_probe) => {
                self.ctx.baseline = ReplyBaseline::from_probe(&stopped_probe);
                self.stability.reset_idle();
                None
            }
            Err(DomError::ApprovalRequired {
                url,
                last_reply_preview,
            }) => {
                self.observe_chat_url(&url);
                if self.ctx.approval_policy == ApprovalPolicy::Suspend {
                    self.suspend_for_approval(None);
                    sleep_remainder(iter_started, Duration::from_millis(400)).await;
                    return None;
                }
                let fb = available_reply(&last_reply_preview, self.saved_partial_reply.as_deref())
                    .to_owned();
                let reply = self.capture_reply(fb).await;
                let rep =
                    self.finish_human(self.last_envelope.as_ref(), HumanBlock::ApprovalCard, reply);
                Some(InnerOutcome {
                    report: rep,
                    dirty_tab: false,
                    pending_cancel_reply: None,
                })
            }
            Err(err) => {
                tracing::warn!(
                    task_id = %self.ctx.task_id,
                    app = stalled_app,
                    error = %err,
                    "failed to recover stalled connecting turn; continuing watchdog"
                );
                self.stability.reset_idle();
                None
            }
        }
    }

    async fn handle_approval_probe(
        &mut self,
        iter_started: Instant,
        approval_probe: PageProbe,
    ) -> Option<InnerOutcome> {
        self.observe_chat_url(&approval_probe.url);
        if self.ctx.approval_policy == ApprovalPolicy::Suspend {
            self.suspend_for_approval(approval_probe.approval_card);
            sleep_remainder(iter_started, Duration::from_millis(400)).await;
            return None;
        }
        let fallback = available_reply(
            &approval_probe.last_reply_preview,
            self.saved_partial_reply.as_deref(),
        )
        .to_owned();
        let reply = self.capture_reply(fallback).await;
        let rep = self.finish_human(self.last_envelope.as_ref(), HumanBlock::ApprovalCard, reply);
        Some(InnerOutcome {
            report: rep,
            dirty_tab: false,
            pending_cancel_reply: None,
        })
    }

    async fn handle_terminal_bus_status(
        &mut self,
        env: TaskEnvelope,
        probe_res: Result<Observation<PageProbe>, DomError>,
    ) -> InnerOutcome {
        self.refresh_chat_url().await;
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
            stop_clean = self.stop_best_effort().await;
        }
        let reply = if has_partial_output(status) {
            let preview = probe_res
                .as_ref()
                .map_or(self.stability.last_preview(), |p| {
                    &p.value.last_reply_preview
                });
            let fb = available_reply(preview, self.saved_partial_reply.as_deref()).to_owned();
            Some(self.capture_reply(fb).await)
        } else {
            None
        };
        let rep = self
            .report_context(Some(&env))
            .build_final_report(status, reply, None);
        InnerOutcome {
            report: rep,
            dirty_tab: !stop_clean,
            pending_cancel_reply: None,
        }
    }

    async fn handle_human_block(
        &mut self,
        iter_started: Instant,
        probe: PageProbe,
        block: HumanBlock,
    ) -> Option<InnerOutcome> {
        if probe.web_model.is_some() {
            self.ctx.web_meta.web_model = probe.web_model.clone();
        }
        if matches!(block, HumanBlock::ApprovalCard)
            && self.ctx.approval_policy == ApprovalPolicy::Suspend
        {
            self.suspend_for_approval(probe.approval_card);
            sleep_remainder(iter_started, Duration::from_millis(400)).await;
            return None;
        }
        let fallback = available_reply(
            &probe.last_reply_preview,
            self.saved_partial_reply.as_deref(),
        )
        .to_owned();
        let reply = self.capture_reply(fallback).await;
        let rep = self.finish_human(self.last_envelope.as_ref(), block, reply);
        Some(InnerOutcome {
            report: rep,
            dirty_tab: matches!(block, HumanBlock::Login | HumanBlock::Captcha),
            pending_cancel_reply: None,
        })
    }

    async fn handle_continue_prompt(
        &mut self,
        iter_started: Instant,
        probe: &PageProbe,
    ) -> Option<InnerOutcome> {
        let continue_prompt = probe.continue_prompt.as_ref()?;
        let prompt_reason = if continue_prompt.prompt_text.trim().is_empty() {
            "Gemini Web paused on tool call budget (Continue prompt visible)."
        } else {
            continue_prompt.prompt_text.as_str()
        };
        let _ = self.bus.transition_task(
            &self.ctx.task_id,
            TaskStatus::ToolBudgetPaused,
            Some(prompt_reason.to_owned()),
        );
        let fallback = available_reply(
            &probe.last_reply_preview,
            self.saved_partial_reply.as_deref(),
        )
        .to_owned();
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if self.budget_continues < MAX_BUDGET_CONTINUES && remaining >= MIN_CONTINUE_REMAINING {
            match Box::pin(
                self.ctx
                    .selectors
                    .click_continue_button(&self.ctx.cdp, Some(continue_prompt.fingerprint)),
            )
            .await
            {
                Ok(_) => {
                    self.budget_continues = self.budget_continues.saturating_add(1);
                    tracing::info!(
                        task_id = %self.ctx.task_id,
                        budget_continues = self.budget_continues,
                        "clicked continue button after tool budget pause"
                    );
                    let _ = self.bus.resume_task(&self.ctx.task_id);
                    self.stability.reset_idle();
                    self.ctx.baseline = ReplyBaseline::from_probe(probe);
                    self.nudge_tracker.clear_wait();
                    sleep_remainder(iter_started, Duration::from_millis(500)).await;
                    return None;
                }
                Err(DomError::ApprovalRequired {
                    url,
                    last_reply_preview,
                }) => {
                    self.observe_chat_url(&url);
                    if self.ctx.approval_policy == ApprovalPolicy::Suspend {
                        self.suspend_for_approval(None);
                        sleep_remainder(iter_started, Duration::from_millis(400)).await;
                        return None;
                    }
                    let fb =
                        available_reply(&last_reply_preview, self.saved_partial_reply.as_deref())
                            .to_owned();
                    let reply = self.capture_reply(fb).await;
                    let rep = self.finish_human(
                        self.last_envelope.as_ref(),
                        HumanBlock::ApprovalCard,
                        reply,
                    );
                    return Some(InnerOutcome {
                        report: rep,
                        dirty_tab: false,
                        pending_cancel_reply: None,
                    });
                }
                Err(err) => {
                    self.refresh_chat_url().await;
                    let detail = format!(
                        "ToolBudgetPaused: failed to click Continue ({err}); {prompt_reason}"
                    );
                    let reply_opt = self.read_reply_opt().await;
                    let rep = self.finish_with_fallback(
                        self.last_envelope.as_ref(),
                        reply_opt,
                        fallback,
                        Some(detail),
                    );
                    return Some(InnerOutcome {
                        report: rep,
                        dirty_tab: false,
                        pending_cancel_reply: None,
                    });
                }
            }
        }

        self.refresh_chat_url().await;
        let detail = if self.budget_continues >= MAX_BUDGET_CONTINUES {
            format!(
                "ToolBudgetPaused: exhausted automatic continue attempts ({MAX_BUDGET_CONTINUES}); {prompt_reason}"
            )
        } else {
            format!("ToolBudgetPaused: insufficient remaining time to continue; {prompt_reason}")
        };
        let reply_opt = self.read_reply_opt().await;
        let rep = self.finish_with_fallback(
            self.last_envelope.as_ref(),
            reply_opt,
            fallback,
            Some(detail),
        );
        Some(InnerOutcome {
            report: rep,
            dirty_tab: false,
            pending_cancel_reply: None,
        })
    }

    async fn check_writable_nudge_quiet(
        &mut self,
        probe: &PageProbe,
        fallback: &str,
    ) -> Option<InnerOutcome> {
        let now = Instant::now();
        let (total_calls, in_flight, acceptance_attempts) =
            self.last_envelope.as_ref().map_or((0, 0, 0), |e| {
                (
                    e.mcp_heartbeat.total_calls_for_task,
                    e.mcp_heartbeat.in_flight_calls,
                    e.task.acceptance_attempts,
                )
            });
        self.nudge_tracker.observe_activity(
            now,
            is_probe_active_or_blocked(probe),
            total_calls,
            in_flight,
            acceptance_attempts,
        );
        if self
            .nudge_tracker
            .is_quiet_timed_out(now, NUDGE_QUIET_TIMEOUT)
        {
            self.refresh_chat_url().await;
            let reply_opt = self.read_reply_opt().await;
            let rep = self.finish_with_fallback(
                self.last_envelope.as_ref(),
                reply_opt,
                fallback.to_owned(),
                None,
            );
            return Some(InnerOutcome {
                report: rep,
                dirty_tab: false,
                pending_cancel_reply: None,
            });
        }
        None
    }

    async fn handle_read_only_stable(&mut self, iter_started: Instant) -> Option<InnerOutcome> {
        let nonce = self
            .last_envelope
            .as_ref()
            .and_then(|env| env.task.nonce.clone());
        let Some(nonce) = nonce else {
            sleep_remainder(iter_started, Duration::from_millis(500)).await;
            return None;
        };
        let Observation {
            value: (latest, reply),
            recovered,
        } = match observe_reply(&mut self.ctx.cdp, &self.ctx.selectors).await {
            Ok(observation) => observation,
            Err(err) => {
                self.finalize_local_bus(LocalFinalize {
                    status: TaskStatus::Failed,
                    summary: &err.to_string(),
                    blockers: vec![err.to_string()],
                    abort_inflight: true,
                    approval_card: false,
                });
                let rep =
                    self.build_error_report(self.last_envelope.as_ref(), classify_dom_error(err));
                return Some(InnerOutcome {
                    report: rep,
                    dirty_tab: true,
                    pending_cancel_reply: None,
                });
            }
        };
        if recovered {
            self.stability.reset_idle();
        }
        self.observe_chat_url(&latest.url);
        if let Some(block) = HumanBlock::from_probe(&latest) {
            let fb = available_reply(&reply, self.saved_partial_reply.as_deref()).to_owned();
            let captured = self.capture_reply(fb).await;
            let rep = self.finish_human(self.last_envelope.as_ref(), block, captured);
            return Some(InnerOutcome {
                report: rep,
                dirty_tab: matches!(block, HumanBlock::Login | HumanBlock::Captcha),
                pending_cancel_reply: None,
            });
        }
        let tool_busy = latest.thinking
            || latest.tool_running
            || self
                .last_envelope
                .as_ref()
                .is_some_and(|e| e.mcp_heartbeat.in_flight_calls > 0);
        if !self
            .stability
            .observe(&latest, self.ctx.baseline.has_new_reply(&latest), tool_busy)
        {
            sleep_remainder(iter_started, Duration::from_millis(500)).await;
            return None;
        }
        if let Some(result) = crate::gemini_dom::extract_nonce_result(&reply, &nonce) {
            self.refresh_chat_url().await;
            let rep = self.finish_nonce_report(
                self.last_envelope.as_ref(),
                TaskStatus::Completed,
                result,
                None,
            );
            return Some(InnerOutcome {
                report: rep,
                dirty_tab: false,
                pending_cancel_reply: None,
            });
        }
        if let Some(sentinel) = matching_sentinel_for(
            &self.ctx.task_id,
            self.ctx.opts.allow_text_sentinel,
            Some(&reply),
        ) {
            self.refresh_chat_url().await;
            let rep =
                self.finish_with_sentinel(self.last_envelope.as_ref(), sentinel, Some(reply), None);
            return Some(InnerOutcome {
                report: rep,
                dirty_tab: false,
                pending_cancel_reply: None,
            });
        }
        if self.saved_partial_reply.is_some() {
            let warning =
                "Gemini Web reply still lacks a valid nonce-delimited result after one follow-up.";
            self.refresh_chat_url().await;
            let rep = self.finish_nonce_report(
                self.last_envelope.as_ref(),
                TaskStatus::CompletedUnreported,
                warning,
                Some(reply),
            );
            return Some(InnerOutcome {
                report: rep,
                dirty_tab: false,
                pending_cancel_reply: None,
            });
        }

        let checkpoint = build_nonce_report(
            &self.report_context(self.last_envelope.as_ref()),
            TaskStatus::CompletedUnreported,
            "Gemini Web reply lacks a valid nonce-delimited result.",
            Some(reply.clone()),
        );
        if !checkpoint.saved_to_requested_path {
            let _ = self.bus.finalize_task(
                &self.ctx.task_id,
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
            return Some(InnerOutcome {
                report: checkpoint.report,
                dirty_tab: false,
                pending_cancel_reply: None,
            });
        }

        let (open, close) = crate::task_bus::result_delimiters(&nonce);
        let nudge = format!("Please resend the same result wrapped with {open} and {close}.");
        match Box::pin(self.ctx.selectors.send_follow_up(&self.ctx.cdp, &nudge)).await {
            Ok(()) => {
                self.saved_partial_reply = Some(reply);
                self.ctx.baseline = ReplyBaseline::from_probe(&latest);
                self.stability.reset_idle();
                None
            }
            Err(DomError::ApprovalRequired {
                url,
                last_reply_preview,
            }) => {
                self.observe_chat_url(&url);
                let fb = available_reply(&last_reply_preview, Some(reply.as_str())).to_owned();
                let captured = self.capture_reply(fb).await;
                let rep = self.finish_human(
                    self.last_envelope.as_ref(),
                    HumanBlock::ApprovalCard,
                    captured,
                );
                Some(InnerOutcome {
                    report: rep,
                    dirty_tab: false,
                    pending_cancel_reply: None,
                })
            }
            Err(_) => {
                let warning = "Gemini Web reply lacks a valid nonce-delimited result and the follow-up could not be confirmed.";
                let latest_reply = self.capture_reply(reply).await;
                let rep = self.finish_nonce_report(
                    self.last_envelope.as_ref(),
                    TaskStatus::CompletedUnreported,
                    warning,
                    Some(latest_reply),
                );
                Some(InnerOutcome {
                    report: rep,
                    dirty_tab: false,
                    pending_cancel_reply: None,
                })
            }
        }
    }

    async fn handle_writable_idle(
        &mut self,
        iter_started: Instant,
        probe: &PageProbe,
        fallback: String,
    ) -> Option<InnerOutcome> {
        if !is_probe_idle_for_nudge(probe) {
            sleep_remainder(iter_started, Duration::from_millis(500)).await;
            return None;
        }

        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if self.nudge_tracker.can_nudge(self.ctx.opts.nudge_once)
            && remaining >= MIN_NUDGE_REMAINING
        {
            let reply_text = self.capture_reply(fallback.clone()).await;
            let nudge = build_nudge_message(&self.ctx.task_id, &reply_text);
            match Box::pin(self.ctx.selectors.send_follow_up(&self.ctx.cdp, &nudge)).await {
                Ok(()) => {
                    let (total_calls, acceptance_attempts) =
                        self.last_envelope.as_ref().map_or((0, 0), |e| {
                            (
                                e.mcp_heartbeat.total_calls_for_task,
                                e.task.acceptance_attempts,
                            )
                        });
                    self.ctx.baseline = ReplyBaseline::from_probe(probe);
                    self.stability.reset_idle();
                    self.nudge_tracker.record_sent(
                        Instant::now(),
                        total_calls,
                        acceptance_attempts,
                    );
                    return None;
                }
                Err(DomError::ApprovalRequired {
                    url,
                    last_reply_preview,
                }) => {
                    self.observe_chat_url(&url);
                    if self.ctx.approval_policy == ApprovalPolicy::Suspend {
                        self.suspend_for_approval(None);
                        sleep_remainder(iter_started, Duration::from_millis(400)).await;
                        return None;
                    }
                    let fb =
                        available_reply(&last_reply_preview, Some(reply_text.as_str())).to_owned();
                    let captured = self.capture_reply(fb).await;
                    let rep = self.finish_human(
                        self.last_envelope.as_ref(),
                        HumanBlock::ApprovalCard,
                        captured,
                    );
                    return Some(InnerOutcome {
                        report: rep,
                        dirty_tab: false,
                        pending_cancel_reply: None,
                    });
                }
                Err(err) if matches!(err, DomError::Cdp(_)) => {
                    self.finalize_local_bus(LocalFinalize {
                        status: TaskStatus::Failed,
                        summary: &err.to_string(),
                        blockers: vec![err.to_string()],
                        abort_inflight: true,
                        approval_card: false,
                    });
                    let rep = self
                        .build_error_report(self.last_envelope.as_ref(), classify_dom_error(err));
                    return Some(InnerOutcome {
                        report: rep,
                        dirty_tab: true,
                        pending_cancel_reply: None,
                    });
                }
                Err(_) => {
                    self.refresh_chat_url().await;
                    let reply_opt = self.read_reply_opt().await;
                    let rep = self.finish_with_fallback(
                        self.last_envelope.as_ref(),
                        reply_opt,
                        fallback,
                        None,
                    );
                    return Some(InnerOutcome {
                        report: rep,
                        dirty_tab: false,
                        pending_cancel_reply: None,
                    });
                }
            }
        }

        self.refresh_chat_url().await;
        let reply_opt = self.read_reply_opt().await;
        let rep = self.finish_with_fallback(self.last_envelope.as_ref(), reply_opt, fallback, None);
        Some(InnerOutcome {
            report: rep,
            dirty_tab: false,
            pending_cancel_reply: None,
        })
    }
}
