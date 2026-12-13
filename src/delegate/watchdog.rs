use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};

use crate::cdp::{CdpClient, CdpTarget, activate_tab, close_tab, list_targets};
use crate::gemini_dom::{
    DomError, DomPhase, DomSelectors, PageProbe, SentinelDone, attach_files, click_continue_button,
    ensure_ui_mode, ensure_web_model_candidates, extract_nonce_result, parse_sentinel,
    probe_unblocked_page, read_last_reply, send_follow_up, send_prompt, stop_generation,
    ui_mode_matches, web_model_matches,
};
use crate::local_http::{get_json, post_json};
use crate::redact::{Redactor, TextKind};
use crate::sandbox::{ReadRootSpec, strip_verbatim_prefix};
use crate::task_bus::{McpHeartbeat, ReportStatus, TaskStatus, TaskTemplate, result_delimiters};

use super::attach::{AttachmentPolicy, WorkspaceInfoResponse, resolve_attachments};

use super::monitor::{Observation, observe_page, observe_reply, observe_task};
use super::report::{
    DelegateReport, ReportAssemblyInput, ReportContext, ReportPersistence,
    assemble_and_persist_reports, build_final_report, build_human_report, compute_git_diff_stat,
    has_partial_output, update_persisted_full_report,
};
use super::review::run_cross_review;
use super::session::{
    DelegateSession, FinalizeRemoteInput, SubmitResponse, TaskEnvelope, WebSessionMeta,
    cancel_remote, check_gateway_health, classify_dom_error, classify_http_error, finalize_remote,
    is_specific_gemini_chat_url, load_session, maybe_update_session_chat_url, preflight_workspace,
    refresh_final_chat_url, save_session, select_or_open_tab, switch_gateway_workspace,
    transition_remote,
};
use super::{
    DelegateError, DelegateErrorKind, DelegateOptions, EXIT_NEEDS_HUMAN, EXIT_REVIEW_REJECTED,
    exit_reason_for_code,
};

const DEFAULT_READY_TIMEOUT_SEC: u64 = 60;
const STOP_GENERATION_TIMEOUT: Duration = Duration::from_millis(1500);
const MAX_BUDGET_CONTINUES: u8 = 2;
const MIN_CONTINUE_REMAINING: Duration = Duration::from_secs(5);
const MIN_NUDGE_REMAINING: Duration = Duration::from_secs(6);
const NUDGE_QUIET_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_TOTAL_NUDGES: u8 = 3;

pub(super) fn parse_ready_timeout_secs(raw: Option<&str>) -> u64 {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_READY_TIMEOUT_SEC)
        .clamp(1, 300)
}

fn resolve_ready_timeout() -> Duration {
    Duration::from_secs(parse_ready_timeout_secs(
        std::env::var("GEMINIX_READY_TIMEOUT_SEC").ok().as_deref(),
    ))
}

struct DelegatePage<'a> {
    opts: &'a DelegateOptions,
    cdp: CdpClient,
    selectors: &'a DomSelectors,
    task_id: &'a str,
    current_url: String,
    web_meta: WebSessionMeta,
    workspace_root: Option<&'a Path>,
    validated_attachments: &'a [PathBuf],
    redactor: &'a Redactor,
    started: Instant,
}

#[derive(Clone, Copy)]
enum HumanBlock {
    ApprovalCard,
    Login,
    Captcha,
    RateLimited(u64),
}

impl HumanBlock {
    fn from_probe(probe: &PageProbe) -> Option<Self> {
        if probe.approval_card_visible {
            Some(Self::ApprovalCard)
        } else if probe.login_redirect {
            Some(Self::Login)
        } else if probe.captcha_required {
            Some(Self::Captcha)
        } else if probe.rate_limited {
            Some(Self::RateLimited(
                probe
                    .retry_after_sec
                    .unwrap_or(crate::runtime_state::DEFAULT_RETRY_AFTER_SEC),
            ))
        } else {
            None
        }
    }

    fn reason(self) -> &'static str {
        match self {
            Self::ApprovalCard => "Gemini Web is showing an Allow/Deny approval card in Chrome.",
            Self::Login => "Chrome redirected to Google login. Sign in to Gemini Web and retry.",
            Self::Captcha => "Gemini Web displayed a captcha. Resolve it in Chrome.",
            Self::RateLimited(_) => "Gemini Web reached the selected model's rate limit.",
        }
    }
}

enum StartError {
    NeedsHuman {
        block: HumanBlock,
        url: String,
        last_reply_preview: String,
    },
    Delegate(DelegateError),
}

impl StartError {
    fn from_dom(err: DomError) -> Self {
        match err {
            DomError::ApprovalRequired {
                url,
                last_reply_preview,
            } => Self::NeedsHuman {
                block: HumanBlock::ApprovalCard,
                url,
                last_reply_preview,
            },
            _ => Self::Delegate(classify_dom_error(err)),
        }
    }
}

impl DelegatePage<'_> {
    fn report_context<'a>(&'a self, envelope: Option<&'a TaskEnvelope>) -> ReportContext<'a> {
        ReportContext {
            task_id: self.task_id,
            started: self.started,
            chat_url: Some(self.current_url.clone()),
            web_meta: &self.web_meta,
            requested_models: &self.opts.web_model_candidates,
            envelope,
            workspace_root: self.workspace_root,
            report_path_override: self.opts.report_path.as_deref(),
            redactor: self.redactor,
        }
    }

    async fn capture_reply(&self, fallback: &str) -> String {
        match read_last_reply(&self.cdp, self.selectors).await {
            Ok(reply) if !reply.is_empty() => reply,
            _ => fallback.to_owned(),
        }
    }

    async fn stop_generation_best_effort(&self, timeout: Duration) {
        let _ = tokio::time::timeout(timeout, stop_generation(&self.cdp, self.selectors)).await;
    }

    async fn cdp_monitor_error(&self, err: DomError) -> DelegateError {
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            cancel_remote(self.opts.port, self.task_id, true),
        )
        .await;
        classify_dom_error(err)
    }

    fn session(&self, target_id: String) -> DelegateSession {
        DelegateSession {
            target_id,
            chat_url: self.current_url.clone(),
            mentioned_app: self.opts.mention.clone(),
            ui_mode: self.web_meta.ui_mode.clone(),
            web_model: self.web_meta.web_model.clone(),
            updated_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        }
    }

    async fn finish_human(
        &self,
        envelope: Option<&TaskEnvelope>,
        block: HumanBlock,
        reply_preview: &str,
    ) -> DelegateReport {
        if let HumanBlock::RateLimited(retry) = block {
            let model = self
                .web_meta
                .web_model
                .as_deref()
                .or_else(|| self.opts.web_model_candidates.first().map(String::as_str))
                .unwrap_or("*");
            let _ = post_json::<Value>(
                self.opts.port,
                "/local/models/cooldowns",
                &json!({"model": model, "retry_after_sec": retry}),
                Duration::from_secs(4),
            )
            .await;
            let reason = block.reason();
            let _ = finalize_remote(
                self.opts.port,
                self.task_id,
                FinalizeRemoteInput::new(TaskStatus::RateLimited, reason),
            )
            .await;
            let mut report = build_final_report(
                &self.report_context(envelope),
                TaskStatus::RateLimited,
                Some(self.capture_reply(reply_preview).await),
                Some(reason.into()),
            );
            report.retry_after_sec = Some(retry);
            update_persisted_full_report(&mut report);
            return report;
        }
        let approval_card = matches!(block, HumanBlock::ApprovalCard);
        if approval_card {
            eprintln!(
                "\x07[GemiNix] Action required: Gemini Web is showing an Allow/Deny approval card. Switch to the debug Chrome window to approve or deny."
            );
            notify_approval_required();
        }
        let reason = block.reason();
        let blockers = [reason.to_owned()];
        let (_, reply) = tokio::join!(
            finalize_remote(
                self.opts.port,
                self.task_id,
                FinalizeRemoteInput {
                    blockers: &blockers,
                    approval_card,
                    ..FinalizeRemoteInput::new(TaskStatus::NeedsHuman, reason)
                }
            ),
            self.capture_reply(reply_preview),
        );
        build_human_report(&self.report_context(envelope), reason, reply)
    }

    fn observe_chat_url(
        &mut self,
        candidate: &str,
        session: &mut DelegateSession,
        last_saved_url: &mut String,
    ) {
        if !candidate.is_empty()
            && (is_specific_gemini_chat_url(candidate)
                || !is_specific_gemini_chat_url(&self.current_url))
        {
            self.current_url = candidate.to_owned();
        }
        maybe_update_session_chat_url(
            self.opts.persist_session,
            self.workspace_root,
            session,
            last_saved_url,
            candidate,
        );
    }

    async fn refresh_chat_url(
        &mut self,
        session: &mut DelegateSession,
        last_saved_url: &mut String,
    ) {
        refresh_final_chat_url(
            self.opts.persist_session,
            &self.cdp,
            &mut self.current_url,
            self.workspace_root,
            session,
            last_saved_url,
        )
        .await;
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct PreparedDelegate {
    pub(super) opts: DelegateOptions,
    pub(super) submitted: SubmitResponse,
    workspace_root: Option<PathBuf>,
    validated_attachments: Vec<PathBuf>,
    selectors: DomSelectors,
    targets: Vec<CdpTarget>,
    redaction_policy: Option<WorkspaceInfoResponse>,
}

impl PreparedDelegate {
    pub(super) fn session_url(&self) -> String {
        if self.opts.continue_chat {
            self.workspace_root
                .as_deref()
                .and_then(load_session)
                .map(|session| session.chat_url)
                .unwrap_or_else(|| super::GEMINI_APP_URL.into())
        } else {
            super::GEMINI_APP_URL.into()
        }
    }
}

pub(super) async fn execute_delegate_internal(
    opts: DelegateOptions,
) -> Result<DelegateReport, DelegateError> {
    let can_retry_cold_start = !opts.continue_chat && !opts.detach && opts.batch_id.is_none();
    match Box::pin(execute_delegate_once(opts.clone())).await {
        Err(err) if can_retry_cold_start && err.retryable_cold_start => {
            tokio::time::sleep(Duration::from_secs(2)).await;
            Box::pin(execute_delegate_once(opts)).await
        }
        other => other,
    }
}

async fn execute_delegate_once(opts: DelegateOptions) -> Result<DelegateReport, DelegateError> {
    let prepared = Box::pin(prepare_delegate(opts)).await?;
    Box::pin(execute_prepared(prepared)).await
}

pub(super) async fn prepare_delegate(
    mut opts: DelegateOptions,
) -> Result<PreparedDelegate, DelegateError> {
    let selectors = DomSelectors::load_optional(opts.selectors_path.as_deref())
        .map_err(|err| DelegateError::new(DelegateErrorKind::LocalError, err.to_string()))?;

    let health = check_gateway_health(opts.port).await?;
    let mut workspace_root = health.root.clone().map(PathBuf::from);
    if let Some(target_ws) = &opts.workspace {
        let canonical_target = match fs::canonicalize(target_ws) {
            Ok(p) if p.is_dir() => strip_verbatim_prefix(p),
            Ok(p) => {
                return Err(DelegateError::new(
                    DelegateErrorKind::LocalError,
                    format!("--workspace is not a directory: {}", p.display()),
                ));
            }
            Err(err) => {
                return Err(DelegateError::new(
                    DelegateErrorKind::LocalError,
                    format!("invalid --workspace {}: {err}", target_ws.display()),
                ));
            }
        };
        let current_norm = workspace_root
            .as_deref()
            .and_then(|p| fs::canonicalize(p).ok())
            .map(strip_verbatim_prefix);
        let same = current_norm
            .as_ref()
            .is_some_and(|cur| cur == &canonical_target);
        if !same {
            workspace_root = Some(switch_gateway_workspace(opts.port, &canonical_target).await?);
        }
    } else if let Some(target_dir) = opts.target_dir.clone() {
        let plan = preflight_workspace(
            &health,
            Some(&target_dir),
            opts.auto_switch_workspace,
            opts.allow_cross_root,
        )?;
        if opts.acceptance_cwd.is_none()
            && !opts.acceptance_commands.is_empty()
            && let Some(auto_cwd) = plan.auto_acceptance_cwd
        {
            opts.acceptance_cwd = Some(auto_cwd);
        }
        if let Some(switch_target) = plan.will_switch_to {
            workspace_root = Some(switch_gateway_workspace(opts.port, &switch_target).await?);
        }
    }

    let workspace_info =
        get_json::<WorkspaceInfoResponse>(opts.port, "/local/workspace", Duration::from_secs(3))
            .await;
    let redactor = match &workspace_info {
        Ok(info) => info.redactor()?,
        Err(_) if health.redaction.is_none() => Redactor::default(),
        Err(err) => {
            return Err(classify_http_error(
                err,
                "failed to fetch gateway redaction policy",
            ));
        }
    };
    redactor.redact_list(TextKind::Source, &mut opts.constraints);
    redactor.redact_list(TextKind::Source, &mut opts.acceptance_criteria);
    if let Some(feedback) = &mut opts.review_feedback {
        *feedback = redactor.redact(TextKind::Source, feedback);
    }
    let validated_attachments = if opts.attachments.is_empty() {
        Vec::new()
    } else {
        let ws_info = workspace_info
            .as_ref()
            .map_err(|err| classify_http_error(err, "failed to fetch workspace policy"))?;
        let policy = AttachmentPolicy {
            workspace_root: PathBuf::from(&ws_info.root),
            read_roots: ws_info
                .read_roots
                .iter()
                .map(|rr| ReadRootSpec {
                    alias: Some(rr.alias.clone()),
                    path: PathBuf::from(&rr.root),
                })
                .collect(),
            protected_paths: ws_info.protected_paths.iter().map(PathBuf::from).collect(),
            unrestricted_fs: ws_info.unrestricted_fs,
            attach_any: opts.attach_any,
        };
        resolve_attachments(&opts.attachments, &policy, &redactor)?
    };

    super::worker::filter_models(&mut opts, health.redaction.is_some()).await?;
    let targets = list_targets(opts.cdp_port, Duration::from_secs(3))
        .await
        .map_err(|err| {
            DelegateError::new(
                DelegateErrorKind::CdpUnavailable,
                format!(
                    "Chrome CDP on 127.0.0.1:{} unavailable ({err}). Launch Chrome with --remote-debugging-port={}",
                    opts.cdp_port, opts.cdp_port
                ),
            )
        })?;

    let mode = if opts.continue_chat {
        "continue"
    } else {
        "new"
    };
    let submitted = post_json::<SubmitResponse>(
        opts.port,
        "/local/tasks",
        &json!({
            "prompt": opts.prompt,
            "mode": mode,
            "constraints": opts.constraints,
            "acceptance_criteria": opts.acceptance_criteria,
            "acceptance_commands": opts.acceptance_commands,
            "acceptance_cwd": opts.acceptance_cwd,
            "acceptance_timeout_sec": opts.acceptance_timeout_sec,
            "max_acceptance_retries": opts.max_acceptance_retries,
            "template": opts.template,
            "context_files": opts.context_files,
            "review_feedback": opts.review_feedback,
            "batch_id": opts.batch_id,
            "batch_index": opts.batch_index,
            "allowed_write_globs": opts.allowed_write_globs,
            "forbidden_paths": opts.forbidden_paths,
            "managed": opts.managed,
            "lease_owner": opts.lease_owner,
            "workspace_root": workspace_root,
            "force": opts.force,
        }),
        Duration::from_secs(if opts.managed.is_some() { 70 } else { 5 }),
    )
    .await
    .map_err(|err| classify_http_error(&err, "failed to submit task"))?;
    if let Some(root) = &submitted.root {
        workspace_root = Some(root.clone());
    }
    if opts.managed.is_some() {
        opts.workspace = None;
        opts.persist_session &= submitted.isolation_branch.is_none();
    }
    let redaction_policy = workspace_info.ok();
    Ok(PreparedDelegate {
        opts,
        submitted,
        workspace_root,
        validated_attachments,
        selectors,
        targets,
        redaction_policy,
    })
}

pub(super) async fn execute_prepared(
    prepared: PreparedDelegate,
) -> Result<DelegateReport, DelegateError> {
    let started = Instant::now();
    let PreparedDelegate {
        mut opts,
        submitted,
        workspace_root,
        validated_attachments,
        selectors,
        targets,
        redaction_policy,
    } = prepared;
    let redactor = redaction_policy
        .as_ref()
        .map(WorkspaceInfoResponse::redactor)
        .transpose()?
        .unwrap_or_default();
    opts.prompt = redactor.redact(TextKind::Source, &opts.prompt);
    if let Some(path) = &submitted.report_path {
        opts.report_path = Some(path.clone());
    }
    let task_id = submitted.task_id;

    let session = if opts.continue_chat {
        workspace_root.as_deref().and_then(load_session)
    } else {
        None
    };
    let (target, skip_mention, opened_new_tab) = match select_or_open_tab(
        opts.cdp_port,
        &targets,
        session.as_ref(),
        opts.continue_chat,
        &selectors,
    )
    .await
    {
        Ok(triple) => triple,
        Err(err) => {
            let _ = cancel_remote(opts.port, &task_id, false).await;
            return Err(DelegateError::new(DelegateErrorKind::CdpUnavailable, err));
        }
    };
    let Some(ws_url) = target.web_socket_debugger_url.as_deref() else {
        if opened_new_tab {
            let _ = close_tab(opts.cdp_port, &target.id, Duration::from_secs(2)).await;
        }
        let _ = cancel_remote(opts.port, &task_id, false).await;
        return Err(DelegateError::new(
            DelegateErrorKind::CdpUnavailable,
            "selected Chrome tab has no webSocketDebuggerUrl",
        ));
    };
    // Best-effort bring tab forward so Chrome does not throttle cold-start hydration.
    let _ = activate_tab(opts.cdp_port, &target.id, Duration::from_secs(2)).await;
    let cdp = match CdpClient::connect(ws_url, Duration::from_secs(5)).await {
        Ok(c) => c,
        Err(err) => {
            if opened_new_tab {
                let _ = close_tab(opts.cdp_port, &target.id, Duration::from_secs(2)).await;
            }
            let _ = cancel_remote(opts.port, &task_id, false).await;
            return Err(DelegateError::new(
                DelegateErrorKind::CdpUnavailable,
                format!("CDP connect failed: {err}"),
            ));
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(2), cdp.bring_to_front()).await;

    let mut page = DelegatePage {
        opts: &opts,
        cdp,
        selectors: &selectors,
        task_id: &task_id,
        current_url: target.url.clone(),
        web_meta: WebSessionMeta::default(),
        workspace_root: workspace_root.as_deref(),
        validated_attachments: &validated_attachments,
        redactor: &redactor,
        started,
    };
    let baseline_replies =
        match Box::pin(page.prepare_and_send(session.as_ref(), skip_mention)).await {
            Ok(baseline_replies) => baseline_replies,
            Err(StartError::NeedsHuman {
                block,
                url,
                last_reply_preview,
            }) => {
                if !url.is_empty() {
                    page.current_url = url;
                }
                let report = page.finish_human(None, block, &last_reply_preview).await;
                if matches!(block, HumanBlock::ApprovalCard)
                    && opts.persist_session
                    && is_specific_gemini_chat_url(&page.current_url)
                    && let Some(root) = page.workspace_root
                {
                    let _ = save_session(root, &page.session(target.id));
                }
                return Ok(report);
            }
            Err(StartError::Delegate(err)) => {
                let _ = cancel_remote(opts.port, &task_id, true).await;
                page.stop_generation_best_effort(STOP_GENERATION_TIMEOUT)
                    .await;
                if opened_new_tab {
                    let _ = close_tab(opts.cdp_port, &target.id, Duration::from_secs(2)).await;
                }
                return Err(err);
            }
        };
    let mut session_state = page.session(target.id);
    let mut last_saved_url = if is_specific_gemini_chat_url(&session_state.chat_url) {
        session_state.chat_url.clone()
    } else {
        String::new()
    };
    if opts.persist_session
        && let Some(root) = workspace_root.as_deref()
    {
        let _ = save_session(root, &session_state);
    }

    let mut report = Box::pin(watchdog_loop(
        page,
        baseline_replies,
        submitted.seq,
        &mut session_state,
        &mut last_saved_url,
    ))
    .await?;

    if opts.cross_review && report.status == TaskStatus::Completed {
        let review = run_cross_review(&opts, &report, workspace_root.as_deref()).await;
        let rejected = opts.fail_on_review_blocker
            && (review.blocker_count > 0 || review.verdict.as_deref() == Some("CHANGES_REQUESTED"));
        if review.status == exit_reason_for_code(EXIT_NEEDS_HUMAN) {
            report.exit_code = EXIT_NEEDS_HUMAN;
            report.exit_reason = review.status.clone();
            report.action_required = review.summary.clone();
        } else if rejected {
            report.exit_code = EXIT_REVIEW_REJECTED;
            report.exit_reason = "review_rejected".to_owned();
        }
        report.review = Some(review);
        update_persisted_full_report(&mut report);
    }

    Ok(report)
}

impl DelegatePage<'_> {
    async fn prepare_and_send(
        &mut self,
        session: Option<&DelegateSession>,
        skip_mention: bool,
    ) -> Result<usize, StartError> {
        let Self {
            opts,
            cdp,
            selectors,
            task_id,
            current_url,
            web_meta,
            validated_attachments,
            ..
        } = self;
        let ready_timeout = resolve_ready_timeout();
        let ready_deadline = Instant::now() + ready_timeout;
        let has_gates = opts.ui_mode.is_some() || !opts.web_model_candidates.is_empty();
        let mut interactive_ready_streak: u8 = 0;
        let mut complete_without_gates_since: Option<Instant> = None;
        let mut last_ready_snapshot: Option<(String, Option<usize>, Option<usize>)> = None;
        let mut stable_ready_streak: u8 = 0;
        let mut baseline_replies = loop {
            let probe = observe_page(cdp, selectors)
                .await
                .map_err(StartError::from_dom)?
                .value;
            if let Some(block) = HumanBlock::from_probe(&probe) {
                web_meta.web_model = probe.web_model;
                return Err(StartError::NeedsHuman {
                    block,
                    url: probe.url,
                    last_reply_preview: probe.last_reply_preview,
                });
            }
            if !probe.url.is_empty() {
                current_url.clone_from(&probe.url);
            }
            let fresh_chat_ok =
                opts.continue_chat || (probe.reply_count == 0 && !probe.url.starts_with("about:"));
            let gates_mounted =
                (opts.continue_chat || opts.ui_mode.is_none() || probe.ui_mode.is_some())
                    && (opts.web_model_candidates.is_empty() || probe.web_model.is_some());
            let page_complete = probe.ready_state.is_empty() || probe.ready_state == "complete";
            let page_interactive = probe.ready_state == "interactive";
            let is_v2_probe = probe.user_turn_count.is_some();

            if probe.input_ready && fresh_chat_ok {
                let snapshot = (
                    probe.url.clone(),
                    probe.user_turn_count,
                    probe.assistant_turn_count,
                );
                if page_complete {
                    let gates_ready = if gates_mounted {
                        true
                    } else {
                        let first_seen =
                            *complete_without_gates_since.get_or_insert_with(Instant::now);
                        first_seen.elapsed() >= Duration::from_secs(5)
                    };
                    if gates_ready {
                        if is_v2_probe {
                            if last_ready_snapshot.as_ref() == Some(&snapshot) {
                                stable_ready_streak = stable_ready_streak.saturating_add(1);
                            } else {
                                last_ready_snapshot = Some(snapshot);
                                stable_ready_streak = 1;
                            }
                            if stable_ready_streak >= 2 {
                                web_meta.ui_mode = probe.ui_mode;
                                web_meta.web_model = probe.web_model;
                                break probe.reply_count;
                            }
                        } else {
                            web_meta.ui_mode = probe.ui_mode;
                            web_meta.web_model = probe.web_model;
                            break probe.reply_count;
                        }
                    } else {
                        last_ready_snapshot = None;
                        stable_ready_streak = 0;
                    }
                } else if page_interactive {
                    // Heavy promo assets on Gemini landing pages can keep readyState="interactive"
                    // long after Angular/Quill controls are mounted. Require two consecutive
                    // responsive probes even when gates are mounted so initial hydration settles
                    // before dispatching CDP mouse clicks.
                    interactive_ready_streak = interactive_ready_streak.saturating_add(1);
                    if is_v2_probe {
                        if last_ready_snapshot.as_ref() == Some(&snapshot) {
                            stable_ready_streak = stable_ready_streak.saturating_add(1);
                        } else {
                            last_ready_snapshot = Some(snapshot);
                            stable_ready_streak = 1;
                        }
                    }
                    let stability_ok = !is_v2_probe || stable_ready_streak >= 2;
                    let interactive_ok = interactive_ready_streak >= 2
                        && stability_ok
                        && (!has_gates || gates_mounted);
                    if interactive_ok {
                        web_meta.ui_mode = probe.ui_mode;
                        web_meta.web_model = probe.web_model;
                        break probe.reply_count;
                    }
                } else {
                    interactive_ready_streak = 0;
                    last_ready_snapshot = None;
                    stable_ready_streak = 0;
                }
            } else {
                interactive_ready_streak = 0;
                last_ready_snapshot = None;
                stable_ready_streak = 0;
            }
            if Instant::now() >= ready_deadline {
                return Err(StartError::Delegate(
                    DelegateError::new(
                        DelegateErrorKind::CdpUnavailable,
                        format!(
                            "Gemini Web input box did not become ready within {}s (ready_state={:?}, input_ready={}, ui_mode={:?}, web_model={:?}, url={:?})",
                            ready_timeout.as_secs(),
                            probe.ready_state,
                            probe.input_ready,
                            probe.ui_mode,
                            probe.web_model,
                            probe.url
                        ),
                    )
                    .with_retryable_cold_start(),
                ));
            }
            let poll_delay = if is_v2_probe && stable_ready_streak == 1 {
                Duration::from_millis(300)
            } else {
                Duration::from_millis(400)
            };
            tokio::time::sleep(poll_delay).await;
        };
        // Hard fail-closed gate for UI mode (e.g. "task") and Web model candidates.
        if let Some(req_mode) = opts.ui_mode.as_deref() {
            if opts.continue_chat && web_meta.ui_mode.is_none() {
                let saved_mode = session.and_then(|s| s.ui_mode.as_deref());
                if ui_mode_matches(saved_mode, req_mode) {
                    web_meta.ui_mode = saved_mode.map(str::to_owned);
                } else {
                    return Err(StartError::Delegate(DelegateError::new(
                        DelegateErrorKind::GateMismatch,
                        format!(
                            "cannot verify required --ui-mode '{req_mode}' on --continue tab (saved session ui_mode: {saved_mode:?}); start a fresh tab with --new-chat"
                        ),
                    )));
                }
            } else {
                web_meta.ui_mode = Some(
                    ensure_ui_mode(cdp, selectors, req_mode)
                        .await
                        .map_err(StartError::from_dom)?,
                );
            }
        }

        if !opts.web_model_candidates.is_empty() {
            web_meta.web_model = Some(
                ensure_web_model_candidates(cdp, selectors, &opts.web_model_candidates)
                    .await
                    .map_err(StartError::from_dom)?,
            );
        }

        if opts.ui_mode.is_some() || !opts.web_model_candidates.is_empty() {
            let verify = probe_unblocked_page(cdp, selectors)
                .await
                .map_err(StartError::from_dom)?;
            if let Some(req_mode) = opts.ui_mode.as_deref()
                && (!opts.continue_chat || verify.ui_mode.is_some())
                && !ui_mode_matches(verify.ui_mode.as_deref(), req_mode)
            {
                return Err(StartError::Delegate(DelegateError::new(
                    DelegateErrorKind::GateMismatch,
                    format!(
                        "pre-send verification failed for --ui-mode '{req_mode}' (observed: {:?})",
                        verify.ui_mode
                    ),
                )));
            }
            if !opts.web_model_candidates.is_empty()
                && !opts
                    .web_model_candidates
                    .iter()
                    .any(|c| web_model_matches(verify.web_model.as_deref(), c))
            {
                return Err(StartError::Delegate(DelegateError::new(
                    DelegateErrorKind::GateMismatch,
                    format!(
                        "pre-send verification failed for --web-model {:?} (observed: {:?})",
                        opts.web_model_candidates, verify.web_model
                    ),
                )));
            }
            if verify.ui_mode.is_some() {
                web_meta.ui_mode = verify.ui_mode;
            }
            if verify.web_model.is_some() {
                web_meta.web_model = verify.web_model;
            }
            baseline_replies = verify.reply_count;
        }

        if let Some(model) = web_meta.web_model.as_deref() {
            super::worker::ensure_observed_model_ready(opts.port, model)
                .await
                .map_err(StartError::Delegate)?;
        }

        if !validated_attachments.is_empty() {
            attach_files(cdp, selectors, validated_attachments)
                .await
                .map_err(StartError::from_dom)?;
        }

        let mention_to_use = if skip_mention {
            None
        } else {
            opts.mention.as_deref()
        };
        let mut trigger = if opts.template.is_some_and(TaskTemplate::is_read_only) {
            format!(
                "Please call geminix tool `get_pending_task` with task_id=\"{task_id}\" to read the full specification. Use only read-only tools and wrap the result in your final assistant message with the nonce delimiters from the task instructions."
            )
        } else if opts.allow_text_sentinel {
            format!(
                "Please call geminix tool `get_pending_task` with task_id=\"{task_id}\" to read the full specification, complete the task using geminix tools (batch edits into minimal safe_patch calls with verification), and call `report_task_done` with task_id=\"{task_id}\" when finished. If report_task_done is unavailable, end your final message with a single line: GEMINIX_DONE: {{\"task_id\":\"{task_id}\",\"status\":\"completed\",\"summary\":\"...\"}}"
            )
        } else {
            format!(
                "Please call geminix tool `get_pending_task` with task_id=\"{task_id}\" to read the full specification, complete the task using geminix tools (batch edits into minimal safe_patch calls with verification), and call `report_task_done` with task_id=\"{task_id}\" when finished."
            )
        };
        if !validated_attachments.is_empty() {
            trigger.push_str(&format!(
                " Note: {} file(s) are attached directly to this message; inspect them alongside the task instructions.",
                validated_attachments.len()
            ));
        }
        let trigger = self.redactor.redact(TextKind::Source, &trigger);
        send_prompt(cdp, selectors, mention_to_use, &trigger)
            .await
            .map_err(|err| match err {
                DomError::ApprovalRequired { .. } => StartError::from_dom(err),
                _ => StartError::Delegate(DelegateError::new(
                    DelegateErrorKind::CdpUnavailable,
                    format!("failed to send trigger prompt: {err}"),
                )),
            })?;
        Ok(baseline_replies)
    }
}

#[cfg(any(test, target_os = "macos", target_os = "linux"))]
fn desktop_notify_disabled(value: Option<&str>) -> bool {
    value.is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
}

fn notify_approval_required() {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use std::process::{Command, Stdio};

        if cfg!(test) || desktop_notify_disabled(std::env::var("GEMINIX_NO_NOTIFY").ok().as_deref())
        {
            return;
        }

        #[cfg(target_os = "macos")]
        let mut command = {
            let mut command = Command::new("osascript");
            command.args([
                "-e",
                r#"display notification "Gemini Web is waiting for your Allow / Deny decision in Chrome." with title "GemiNix - Approval Required""#,
            ]);
            command
        };

        #[cfg(target_os = "linux")]
        let mut command = {
            let mut command = Command::new("notify-send");
            command.args([
                "GemiNix - Approval Required",
                "Gemini Web is waiting for your Allow / Deny decision in Chrome.",
            ]);
            command
        };

        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // Dropping the child keeps the notification running and lets Tokio reap it.
        let _ = tokio::process::Command::from(command).spawn();
    }
}

fn is_probe_active_or_blocked(probe: &PageProbe) -> bool {
    probe.generating
        || probe.thinking
        || probe.tool_running
        || probe.continue_prompt.is_some()
        || matches!(
            probe.dom_phase,
            DomPhase::Thinking
                | DomPhase::ToolRunning
                | DomPhase::ContinuePrompt
                | DomPhase::AwaitingApproval
                | DomPhase::Blocked
        )
}

fn is_probe_idle_for_nudge(probe: &PageProbe) -> bool {
    matches!(probe.dom_phase, DomPhase::Idle | DomPhase::Unknown)
        && !is_probe_active_or_blocked(probe)
}

fn reply_requests_continue(reply_text: &str) -> bool {
    let lower = reply_text.to_ascii_lowercase();
    lower.contains("reply \"continue\"")
        || lower.contains("reply 'continue'")
        || lower.contains("reply `continue`")
        || lower.contains("reply **\"continue\"**")
        || lower.contains("reply **continue**")
}

fn build_nudge_message(task_id: &str, reply_text: &str) -> String {
    if reply_requests_continue(reply_text) {
        "continue".to_owned()
    } else {
        format!("Please call report_task_done for task_id=\"{task_id}\" now.")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NudgeWait {
    quiet_since: Instant,
    baseline_tool_calls: u64,
    baseline_acceptance_attempts: u32,
}

#[derive(Default, Debug)]
struct NudgeTracker {
    pending: Option<NudgeWait>,
    nudged_without_progress: bool,
    total_nudges: u8,
}

impl NudgeTracker {
    fn can_nudge(&self, enabled: bool) -> bool {
        enabled
            && self.pending.is_none()
            && !self.nudged_without_progress
            && self.total_nudges < MAX_TOTAL_NUDGES
    }

    fn record_sent(&mut self, now: Instant, total_tool_calls: u64, acceptance_attempts: u32) {
        self.pending = Some(NudgeWait {
            quiet_since: now,
            baseline_tool_calls: total_tool_calls,
            baseline_acceptance_attempts: acceptance_attempts,
        });
        self.nudged_without_progress = true;
        self.total_nudges = self.total_nudges.saturating_add(1);
    }

    fn clear_wait(&mut self) {
        self.pending = None;
        self.nudged_without_progress = false;
    }

    fn observe_activity(
        &mut self,
        now: Instant,
        dom_active: bool,
        total_tool_calls: u64,
        in_flight_calls: usize,
        acceptance_attempts: u32,
    ) {
        let Some(wait) = self.pending.as_mut() else {
            return;
        };
        let server_progressed = in_flight_calls > 0
            || total_tool_calls > wait.baseline_tool_calls
            || acceptance_attempts > wait.baseline_acceptance_attempts;
        if server_progressed {
            self.pending = None;
            self.nudged_without_progress = false;
        } else if dom_active {
            wait.quiet_since = now;
        }
    }

    fn is_quiet_timed_out(&self, now: Instant, timeout: Duration) -> bool {
        self.pending
            .is_some_and(|wait| now.saturating_duration_since(wait.quiet_since) >= timeout)
    }
}

#[derive(Default)]
struct ReplyStability {
    previous: Option<(usize, usize, u32, String)>,
    idle_samples: u8,
    last_idle_sample_at: Option<Instant>,
}

impl ReplyStability {
    fn observe(&mut self, probe: &PageProbe, has_new_reply: bool, busy: bool) -> bool {
        let same = self
            .previous
            .as_ref()
            .is_some_and(|(count, len, fingerprint, preview)| {
                *count == probe.reply_count
                    && *len == probe.last_reply_len
                    && *fingerprint == probe.last_reply_fingerprint
                    && *preview == probe.last_reply_preview
            });
        self.previous = Some((
            probe.reply_count,
            probe.last_reply_len,
            probe.last_reply_fingerprint,
            probe.last_reply_preview.clone(),
        ));
        if busy || is_probe_active_or_blocked(probe) || !has_new_reply || !same {
            self.reset_idle();
            return false;
        }
        if self
            .last_idle_sample_at
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(2))
        {
            self.idle_samples = self.idle_samples.saturating_add(1);
            self.last_idle_sample_at = Some(Instant::now());
        }
        self.idle_samples >= 3
    }

    fn reset_idle(&mut self) {
        self.idle_samples = 0;
        self.last_idle_sample_at = None;
    }

    fn last_preview(&self) -> &str {
        self.previous.as_ref().map_or("", |(_, _, _, text)| text)
    }
}

fn available_reply<'a>(preview: &'a str, saved_reply: Option<&'a str>) -> &'a str {
    if !preview.is_empty() {
        preview
    } else {
        saved_reply.unwrap_or("")
    }
}

async fn watchdog_loop(
    mut page: DelegatePage<'_>,
    mut baseline_replies: usize,
    mut last_seq: u64,
    session: &mut DelegateSession,
    last_saved_url: &mut String,
) -> Result<DelegateReport, DelegateError> {
    let deadline = Instant::now() + Duration::from_secs(page.opts.timeout_sec.max(5));
    let read_only = page.opts.template.is_some_and(TaskTemplate::is_read_only);
    let mut stability = ReplyStability::default();
    let mut saved_partial_reply: Option<String> = None;
    let mut nudge_tracker = NudgeTracker::default();
    let mut budget_continues: u8 = 0;
    let mut last_envelope: Option<TaskEnvelope> = None;

    loop {
        let iter_started = Instant::now();
        if iter_started >= deadline {
            page.refresh_chat_url(session, last_saved_url).await;
            let reason = "Delegation exceeded --timeout-sec";
            let blockers = [reason.to_owned()];
            let fallback =
                available_reply(stability.last_preview(), saved_partial_reply.as_deref());
            let _ = finalize_remote(
                page.opts.port,
                page.task_id,
                FinalizeRemoteInput {
                    blockers: &blockers,
                    abort_inflight: true,
                    ..FinalizeRemoteInput::new(TaskStatus::TimedOut, reason)
                },
            )
            .await;
            page.stop_generation_best_effort(STOP_GENERATION_TIMEOUT)
                .await;
            let reply = page.capture_reply(fallback).await;
            return Ok(build_final_report(
                &page.report_context(last_envelope.as_ref()),
                TaskStatus::TimedOut,
                Some(reply),
                Some(reason.into()),
            ));
        }

        let wait_path = format!(
            "/local/tasks/{}/wait?timeout_ms=2000&after_seq={last_seq}",
            page.task_id
        );
        let wait_fut = async { Ok(observe_task(page.opts.port, &wait_path).await) };
        // Break out even when the gateway long poll has yet to return.
        let probe_fut = async {
            match observe_page(&mut page.cdp, page.selectors).await {
                Ok(probe) if probe.value.approval_card_visible => Err(probe.value),
                result => Ok(result),
            }
        };
        let round = tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                let _ = cancel_remote(page.opts.port, page.task_id, true).await;
                page.stop_generation_best_effort(STOP_GENERATION_TIMEOUT).await;
                return Ok(build_final_report(
                    &page.report_context(last_envelope.as_ref()),
                    TaskStatus::Cancelled,
                    None,
                    Some("Cancelled by Ctrl+C".into()),
                ));
            }
            result = async { tokio::try_join!(wait_fut, probe_fut) } => result,
        };
        let (wait_res, probe_res) = match round {
            Ok(pair) => pair,
            Err(probe) => {
                page.observe_chat_url(&probe.url, session, last_saved_url);
                let fallback =
                    available_reply(&probe.last_reply_preview, saved_partial_reply.as_deref());
                return Ok(page
                    .finish_human(last_envelope.as_ref(), HumanBlock::ApprovalCard, fallback)
                    .await);
            }
        };

        if let Ok(probe) = &probe_res {
            page.observe_chat_url(&probe.value.url, session, last_saved_url);
        }

        let task =
            wait_res.map_err(|err| classify_http_error(&err, "Gateway observation failed"))?;
        let env = task.value;
        last_seq = env.seq;
        if env.task.status.is_terminal() {
            page.refresh_chat_url(session, last_saved_url).await;
            let status = env.task.status;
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
                page.stop_generation_best_effort(STOP_GENERATION_TIMEOUT)
                    .await;
            }
            let reply = if has_partial_output(status) {
                let preview = probe_res
                    .as_ref()
                    .map_or(stability.last_preview(), |p| &p.value.last_reply_preview);
                Some(
                    page.capture_reply(available_reply(preview, saved_partial_reply.as_deref()))
                        .await,
                )
            } else {
                None
            };
            return Ok(build_final_report(
                &page.report_context(Some(&env)),
                status,
                reply,
                None,
            ));
        }
        last_envelope = Some(env);
        let probe = match probe_res {
            Ok(probe) => probe,
            Err(err) => return Err(page.cdp_monitor_error(err).await),
        };
        if task.recovered || probe.recovered {
            stability.reset_idle();
        }
        let probe = probe.value;
        let envelope = last_envelope.as_ref();
        let fallback = available_reply(&probe.last_reply_preview, saved_partial_reply.as_deref());
        if let Some(block) = HumanBlock::from_probe(&probe) {
            if probe.web_model.is_some() {
                page.web_meta.web_model = probe.web_model.clone();
            }
            return Ok(page.finish_human(envelope, block, fallback).await);
        }

        if !probe.generating
            && let Some(ref continue_prompt) = probe.continue_prompt
        {
            let prompt_reason = if continue_prompt.prompt_text.trim().is_empty() {
                "Gemini Web paused on tool call budget (Continue prompt visible)."
            } else {
                continue_prompt.prompt_text.as_str()
            };
            let _ = transition_remote(
                page.opts.port,
                page.task_id,
                TaskStatus::ToolBudgetPaused,
                Some(prompt_reason),
            )
            .await;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if budget_continues < MAX_BUDGET_CONTINUES && remaining >= MIN_CONTINUE_REMAINING {
                match click_continue_button(
                    &page.cdp,
                    page.selectors,
                    Some(continue_prompt.fingerprint),
                )
                .await
                {
                    Ok(_) => {
                        budget_continues = budget_continues.saturating_add(1);
                        let _ = transition_remote(
                            page.opts.port,
                            page.task_id,
                            TaskStatus::Running,
                            None,
                        )
                        .await;
                        stability.reset_idle();
                        baseline_replies = probe.reply_count;
                        nudge_tracker.clear_wait();
                        sleep_remainder(iter_started, Duration::from_millis(500)).await;
                        continue;
                    }
                    Err(DomError::ApprovalRequired {
                        url,
                        last_reply_preview,
                    }) => {
                        page.observe_chat_url(&url, session, last_saved_url);
                        let fallback =
                            available_reply(&last_reply_preview, saved_partial_reply.as_deref());
                        return Ok(page
                            .finish_human(envelope, HumanBlock::ApprovalCard, fallback)
                            .await);
                    }
                    Err(err) => {
                        page.refresh_chat_url(session, last_saved_url).await;
                        let detail = format!(
                            "ToolBudgetPaused: failed to click Continue ({err}); {prompt_reason}"
                        );
                        return Ok(finish_with_fallback_reason(
                            &page,
                            envelope,
                            fallback,
                            Some(&detail),
                        )
                        .await);
                    }
                }
            }
            page.refresh_chat_url(session, last_saved_url).await;
            let detail = if budget_continues >= MAX_BUDGET_CONTINUES {
                format!(
                    "ToolBudgetPaused: exhausted automatic continue attempts ({MAX_BUDGET_CONTINUES}); {prompt_reason}"
                )
            } else {
                format!(
                    "ToolBudgetPaused: insufficient remaining time to continue; {prompt_reason}"
                )
            };
            return Ok(finish_with_fallback_reason(&page, envelope, fallback, Some(&detail)).await);
        }

        if !read_only {
            let now = Instant::now();
            let total_calls = envelope.map_or(0, |e| e.mcp_heartbeat.total_calls_for_task);
            let in_flight = envelope.map_or(0, |e| e.mcp_heartbeat.in_flight_calls);
            let acceptance_attempts = envelope.map_or(0, |e| e.task.acceptance_attempts);
            nudge_tracker.observe_activity(
                now,
                is_probe_active_or_blocked(&probe),
                total_calls,
                in_flight,
                acceptance_attempts,
            );
            if nudge_tracker.is_quiet_timed_out(now, NUDGE_QUIET_TIMEOUT) {
                page.refresh_chat_url(session, last_saved_url).await;
                return Ok(finish_with_fallback(&page, envelope, fallback).await);
            }
        }

        let heartbeat_active = envelope.is_some_and(|env| {
            env.mcp_heartbeat.in_flight_calls > 0
                || (!read_only && recent_activity(&env.mcp_heartbeat, Duration::from_secs(15)))
        });
        let has_new_reply =
            probe.reply_count > baseline_replies && (read_only || probe.last_reply_len > 0);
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
            } = match observe_reply(&mut page.cdp, page.selectors).await {
                Ok(observation) => observation,
                Err(err) => return Err(page.cdp_monitor_error(err).await),
            };
            if recovered {
                stability.reset_idle();
            }
            page.observe_chat_url(&latest.url, session, last_saved_url);
            if let Some(block) = HumanBlock::from_probe(&latest) {
                let fallback = available_reply(&reply, saved_partial_reply.as_deref());
                return Ok(page.finish_human(envelope, block, fallback).await);
            }
            let tool_busy = latest.thinking
                || latest.tool_running
                || envelope.is_some_and(|e| e.mcp_heartbeat.in_flight_calls > 0);
            if !stability.observe(&latest, latest.reply_count > baseline_replies, tool_busy) {
                sleep_remainder(iter_started, Duration::from_millis(500)).await;
                continue;
            }
            if let Some(result) = extract_nonce_result(&reply, nonce) {
                page.refresh_chat_url(session, last_saved_url).await;
                return Ok(finish_nonce_report(
                    &page,
                    envelope,
                    TaskStatus::Completed,
                    result,
                    None,
                )
                .await);
            }
            if let Some(sentinel) = matching_sentinel(&page, Some(&reply)) {
                page.refresh_chat_url(session, last_saved_url).await;
                return Ok(
                    finish_with_sentinel(&page, envelope, sentinel, Some(&reply), None).await,
                );
            }
            if saved_partial_reply.is_some() {
                let warning = "Gemini Web reply still lacks a valid nonce-delimited result after one follow-up.";
                page.refresh_chat_url(session, last_saved_url).await;
                return Ok(finish_nonce_report(
                    &page,
                    envelope,
                    TaskStatus::CompletedUnreported,
                    warning,
                    Some(reply),
                )
                .await);
            }

            let checkpoint = build_nonce_report(
                &page.report_context(envelope),
                TaskStatus::CompletedUnreported,
                "Gemini Web reply lacks a valid nonce-delimited result.",
                Some(reply.clone()),
            );
            if !checkpoint.saved_to_requested_path {
                finalize_nonce_report(&page, &checkpoint.report).await;
                return Ok(checkpoint.report);
            }
            let (open, close) = result_delimiters(nonce);
            let nudge = format!("Please resend the same result wrapped with {open} and {close}.");
            match send_follow_up(&page.cdp, page.selectors, &nudge).await {
                Ok(()) => {
                    saved_partial_reply = Some(reply);
                    baseline_replies = latest.reply_count;
                    stability.reset_idle();
                }
                Err(DomError::ApprovalRequired {
                    url,
                    last_reply_preview,
                }) => {
                    page.observe_chat_url(&url, session, last_saved_url);
                    let fallback = available_reply(&last_reply_preview, Some(reply.as_str()));
                    return Ok(page
                        .finish_human(envelope, HumanBlock::ApprovalCard, fallback)
                        .await);
                }
                Err(_) => {
                    let warning = "Gemini Web reply lacks a valid nonce-delimited result and the follow-up could not be confirmed.";
                    let latest_reply = page.capture_reply(&reply).await;
                    return Ok(finish_nonce_report(
                        &page,
                        envelope,
                        TaskStatus::CompletedUnreported,
                        warning,
                        Some(latest_reply),
                    )
                    .await);
                }
            }
            continue;
        }

        if !is_probe_idle_for_nudge(&probe) {
            sleep_remainder(iter_started, Duration::from_millis(500)).await;
            continue;
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if nudge_tracker.can_nudge(page.opts.nudge_once) && remaining >= MIN_NUDGE_REMAINING {
            let reply_text = page.capture_reply(fallback).await;
            let nudge = build_nudge_message(page.task_id, &reply_text);
            match send_follow_up(&page.cdp, page.selectors, &nudge).await {
                Ok(()) => {
                    let total_calls = envelope.map_or(0, |e| e.mcp_heartbeat.total_calls_for_task);
                    let acceptance_attempts = envelope.map_or(0, |e| e.task.acceptance_attempts);
                    baseline_replies = probe.reply_count;
                    stability.reset_idle();
                    nudge_tracker.record_sent(Instant::now(), total_calls, acceptance_attempts);
                    continue;
                }
                Err(DomError::ApprovalRequired {
                    url,
                    last_reply_preview,
                }) => {
                    page.observe_chat_url(&url, session, last_saved_url);
                    let fallback = available_reply(&last_reply_preview, Some(reply_text.as_str()));
                    return Ok(page
                        .finish_human(envelope, HumanBlock::ApprovalCard, fallback)
                        .await);
                }
                Err(err) if matches!(err, DomError::Cdp(_)) => {
                    return Err(page.cdp_monitor_error(err).await);
                }
                Err(_) => {
                    page.refresh_chat_url(session, last_saved_url).await;
                    return Ok(finish_with_fallback(&page, envelope, fallback).await);
                }
            }
        }

        page.refresh_chat_url(session, last_saved_url).await;
        return Ok(finish_with_fallback(&page, envelope, fallback).await);
    }
}

fn build_nonce_report(
    ctx: &ReportContext<'_>,
    status: TaskStatus,
    summary: &str,
    partial_reply: Option<String>,
) -> ReportPersistence {
    let risk_points = if partial_reply.is_some() {
        vec![summary.to_owned()]
    } else {
        Vec::new()
    };
    assemble_and_persist_reports(
        ctx,
        status,
        ReportAssemblyInput {
            summary: summary.to_owned(),
            git_stat: ctx
                .workspace_root
                .map(compute_git_diff_stat)
                .unwrap_or_default(),
            risk_points,
            web_reply_excerpt: partial_reply,
            allow_compact_excerpt: true,
            ..Default::default()
        },
    )
}

async fn finish_nonce_report(
    page: &DelegatePage<'_>,
    envelope: Option<&TaskEnvelope>,
    status: TaskStatus,
    summary: &str,
    partial_reply: Option<String>,
) -> DelegateReport {
    let report = build_nonce_report(
        &page.report_context(envelope),
        status,
        summary,
        partial_reply,
    )
    .report;
    finalize_nonce_report(page, &report).await;
    report
}

async fn finalize_nonce_report(page: &DelegatePage<'_>, report: &DelegateReport) {
    let _ = finalize_remote(
        page.opts.port,
        page.task_id,
        FinalizeRemoteInput {
            blockers: &report.blockers,
            risk_points: &report.risk_points,
            ..FinalizeRemoteInput::new(report.status, &report.summary)
        },
    )
    .await;
}

async fn sleep_remainder(started: Instant, min_interval: Duration) {
    let elapsed = started.elapsed();
    if elapsed < min_interval {
        tokio::time::sleep(min_interval - elapsed).await;
    }
}

fn recent_activity(hb: &McpHeartbeat, window: Duration) -> bool {
    let Some(ts) = hb.last_activity_at.as_deref() else {
        return false;
    };
    let Ok(parsed) = DateTime::parse_from_rfc3339(ts) else {
        return false;
    };
    let elapsed = Utc::now().signed_duration_since(parsed.with_timezone(&Utc));
    elapsed.to_std().is_ok_and(|d| d < window)
}

fn matching_sentinel(page: &DelegatePage<'_>, reply: Option<&str>) -> Option<SentinelDone> {
    if !page.opts.allow_text_sentinel {
        return None;
    }
    let sentinel = reply.and_then(parse_sentinel)?;
    (sentinel.task_id.as_deref() == Some(page.task_id)).then_some(sentinel)
}

async fn finish_with_sentinel(
    page: &DelegatePage<'_>,
    envelope: Option<&TaskEnvelope>,
    sentinel: SentinelDone,
    reply: Option<&str>,
    git_stat: Option<&str>,
) -> DelegateReport {
    let has_acceptance = !page.opts.acceptance_commands.is_empty()
        || envelope.is_some_and(|e| !e.task.acceptance_commands.is_empty());
    let mut risk_points = sentinel.risk_points;
    let mut blockers = sentinel.blockers;
    let status = if has_acceptance && sentinel.status == ReportStatus::Completed {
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
    let git_stat = git_stat.map(str::to_owned).unwrap_or_else(|| {
        page.workspace_root
            .map(compute_git_diff_stat)
            .unwrap_or_default()
    });
    let _ = finalize_remote(
        page.opts.port,
        page.task_id,
        FinalizeRemoteInput {
            changed_files: &sentinel.changed_files,
            verification: sentinel.verification.as_deref(),
            blockers: &blockers,
            questions: &sentinel.questions,
            ..FinalizeRemoteInput::new(status, &sentinel.summary)
        },
    )
    .await;
    assemble_and_persist_reports(
        &page.report_context(envelope),
        status,
        ReportAssemblyInput {
            summary: sentinel.summary,
            changed_files: sentinel.changed_files,
            verification: sentinel.verification,
            git_stat,
            risk_points,
            questions: sentinel.questions,
            blockers,
            web_reply_excerpt: reply.map(str::to_owned),
            action_required: None,
            allow_compact_excerpt: false,
        },
    )
    .report
}

async fn finish_with_fallback(
    page: &DelegatePage<'_>,
    envelope: Option<&TaskEnvelope>,
    reply_preview: &str,
) -> DelegateReport {
    finish_with_fallback_reason(page, envelope, reply_preview, None).await
}

async fn finish_with_fallback_reason(
    page: &DelegatePage<'_>,
    envelope: Option<&TaskEnvelope>,
    reply_preview: &str,
    reason_override: Option<&str>,
) -> DelegateReport {
    let reply = read_last_reply(&page.cdp, page.selectors).await.ok();
    let git_stat = page
        .workspace_root
        .map(compute_git_diff_stat)
        .unwrap_or_default();
    if let Some(reason) = reason_override {
        let blockers = vec![reason.to_owned()];
        let _ = finalize_remote(
            page.opts.port,
            page.task_id,
            FinalizeRemoteInput {
                blockers: &blockers,
                ..FinalizeRemoteInput::new(TaskStatus::CompletedUnreported, reason)
            },
        )
        .await;
        return assemble_and_persist_reports(
            &page.report_context(envelope),
            TaskStatus::CompletedUnreported,
            ReportAssemblyInput {
                summary: reason.to_owned(),
                git_stat,
                blockers,
                web_reply_excerpt: Some(reply.unwrap_or_else(|| reply_preview.to_owned())),
                action_required: Some(reason.to_owned()),
                allow_compact_excerpt: true,
                ..Default::default()
            },
        )
        .report;
    }
    if let Some(sentinel) = matching_sentinel(page, reply.as_deref()) {
        return finish_with_sentinel(page, envelope, sentinel, reply.as_deref(), Some(&git_stat))
            .await;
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
    let _ = finalize_remote(
        page.opts.port,
        page.task_id,
        FinalizeRemoteInput::new(status, fallback_summary),
    )
    .await;
    build_final_report(
        &page.report_context(envelope),
        status,
        Some(reply.unwrap_or_else(|| reply_preview.to_owned())),
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::{
        DomPhase, Duration, HumanBlock, Instant, NUDGE_QUIET_TIMEOUT, NudgeTracker, PageProbe,
        ReplyStability, build_nudge_message, desktop_notify_disabled,
    };
    use crate::gemini_dom::ContinuePromptInfo;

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

        // 1. Quiet for 30s with no activity triggers timeout.
        tracker.record_sent(t0, 5, 0);
        assert!(!tracker.can_nudge(true));
        tracker.observe_activity(t0 + Duration::from_secs(29), false, 5, 0, 0);
        assert!(!tracker.is_quiet_timed_out(t0 + Duration::from_secs(29), NUDGE_QUIET_TIMEOUT));
        assert!(tracker.is_quiet_timed_out(t0 + Duration::from_secs(30), NUDGE_QUIET_TIMEOUT));

        // 2. DOM activity refreshes the quiet window without killing an active turn.
        tracker.observe_activity(t0 + Duration::from_secs(20), true, 5, 0, 0);
        assert!(!tracker.is_quiet_timed_out(t0 + Duration::from_secs(49), NUDGE_QUIET_TIMEOUT));
        assert!(tracker.is_quiet_timed_out(t0 + Duration::from_secs(50), NUDGE_QUIET_TIMEOUT));

        // 3. Acceptance failure retry clears the old 30s window and allows subsequent rounds.
        tracker.observe_activity(t0 + Duration::from_secs(25), false, 5, 0, 1);
        assert!(tracker.pending.is_none());
        assert!(!tracker.is_quiet_timed_out(t0 + Duration::from_secs(120), NUDGE_QUIET_TIMEOUT));
        assert!(tracker.can_nudge(true));

        // 4. New MCP tool call clears the old 30s window so multi-tool repair is never killed.
        let t1 = t0 + Duration::from_secs(40);
        tracker.record_sent(t1, 5, 1);
        tracker.observe_activity(t1 + Duration::from_secs(28), false, 6, 0, 1);
        assert!(tracker.pending.is_none());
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
    fn desktop_notify_disabled_parses_env_values() {
        for value in ["1", "true", "TRUE", "TrUe"] {
            assert!(desktop_notify_disabled(Some(value)), "{value}");
        }
        assert!(!desktop_notify_disabled(Some("0")));
        assert!(!desktop_notify_disabled(None));
    }
}
