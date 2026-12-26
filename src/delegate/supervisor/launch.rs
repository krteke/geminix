use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::time::timeout;

use crate::cdp::{CdpClient, CdpTarget, activate_tab, close_tab, list_targets};
use crate::gemini_dom::{ApprovalCardInfo, DomSelectors};
use crate::redact::{Redactor, TextKind};
use crate::sandbox::{ReadRootSpec, strip_verbatim_prefix};
use crate::task_bus::{FinalizeTaskRequest, SubmitTaskRequest, TaskStatus};

use super::super::attach::AttachmentPolicy;
use super::super::notify::spawn_info_approval_notification;
use super::super::report::{DelegateReport, ReportContext, has_partial_output};
use super::super::session::{
    DelegateSession, WebSessionMeta, ensure_model_not_cooling, filter_model_candidates_against,
    is_specific_gemini_chat_url,
};
use super::super::tab_lease::{TabAcquireParams, TabLeaseState};
use super::super::watchdog::{
    HumanBlock, ReadyGateConfig, ReplyBaseline, STOP_GENERATION_TIMEOUT, StartError,
    attach_and_send_prompt, wait_ready_and_apply_gates,
};
use super::super::{DelegateError, DelegateErrorKind, DelegateOptions, GEMINI_APP_URL};
use super::{
    ApprovalPolicy, DelegateStartRequest, DelegateStartResponse, DelegateSupervisor,
    HostSubmitRequest,
};

pub(super) struct SpawnContext {
    pub(super) task_id: String,
    pub(super) opts: DelegateOptions,
    pub(super) managed: bool,
    pub(super) approval_policy: ApprovalPolicy,
    pub(super) no_notify: bool,
    pub(super) connecting_stall_sec: Option<u64>,
    pub(super) paths: Option<crate::paths::AppPaths>,
    pub(super) workspace_root: Option<PathBuf>,
    pub(super) original_root: PathBuf,
    pub(super) user_report_path: Option<PathBuf>,
    pub(super) runtime_report_path: Option<PathBuf>,
    pub(super) is_cross_review_child: bool,
    pub(super) target: CdpTarget,
    pub(super) cdp: CdpClient,
    pub(super) selectors: DomSelectors,
    pub(super) current_url: String,
    pub(super) web_meta: WebSessionMeta,
    pub(super) persist_legacy_session: bool,
    pub(super) redactor: Redactor,
    pub(super) baseline: ReplyBaseline,
    pub(super) last_seq: u64,
    pub(super) started: Instant,
    pub(super) initial_approval_pending: bool,
    pub(super) initial_approval_card: Option<ApprovalCardInfo>,
}

pub(super) enum LaunchOutcome {
    Immediate(DelegateStartResponse),
    Spawn {
        response: DelegateStartResponse,
        context: Box<SpawnContext>,
    },
}

pub(super) async fn launch_phase1(
    sup: Arc<DelegateSupervisor>,
    req: DelegateStartRequest,
    lease_owner: Option<String>,
) -> Result<LaunchOutcome, DelegateError> {
    let can_retry_cold_start =
        !req.continue_chat && !req.detach && req.batch_id.is_none() && lease_owner.is_none();
    match launch_phase1_once(Arc::clone(&sup), req.clone(), lease_owner.clone()).await {
        Err(err) if can_retry_cold_start && err.retryable_cold_start => {
            tokio::time::sleep(Duration::from_secs(2)).await;
            launch_phase1_once(sup, req, lease_owner).await
        }
        other => other,
    }
}

async fn launch_phase1_once(
    sup: Arc<DelegateSupervisor>,
    mut req: DelegateStartRequest,
    lease_owner: Option<String>,
) -> Result<LaunchOutcome, DelegateError> {
    let started = Instant::now();
    req.resolve_task_reasoning();
    let health = sup.host.health_snapshot();
    if health.delegate != Some(true) {
        return Err(DelegateError::new(
            DelegateErrorKind::GatewayUnreachable,
            "gateway delegate mode is disabled; restart geminix with --enable-delegate",
        ));
    }

    let selectors = req.selectors.clone().unwrap_or_default();
    let mut workspace_root = health.root.clone().map(PathBuf::from);
    if let Some(target_ws) = &req.workspace {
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
        if current_norm.as_ref() != Some(&canonical_target) {
            workspace_root = Some(sup.host.switch_workspace(canonical_target).await?);
        }
    } else if let Some(target_dir) = req.target_dir.clone() {
        let plan = health.preflight_workspace(
            Some(&target_dir),
            req.auto_switch_workspace,
            req.allow_cross_root,
        )?;
        if req.acceptance_cwd.is_none()
            && !req.acceptance_commands.is_empty()
            && let Some(auto_cwd) = plan.auto_acceptance_cwd
        {
            req.acceptance_cwd = Some(auto_cwd);
        }
        if let Some(switch_target) = plan.will_switch_to {
            workspace_root = Some(sup.host.switch_workspace(switch_target).await?);
        }
    }

    let ws_info = sup.host.workspace_info();
    let redactor = sup.host.active_tools().redactor().clone();
    let original_root = workspace_root
        .clone()
        .unwrap_or_else(|| PathBuf::from(&ws_info.root));

    redactor.redact_list(TextKind::Source, &mut req.constraints);
    redactor.redact_list(TextKind::Source, &mut req.acceptance_criteria);
    if let Some(feedback) = &mut req.review_feedback {
        *feedback = redactor.redact(TextKind::Source, feedback);
    }

    let validated_attachments = if req.attachments.is_empty() {
        Vec::new()
    } else {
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
            attach_any: req.attach_any,
        };
        policy.resolve_with_cwd(&req.attachments, &redactor, req.client_cwd.as_deref())?
    };

    if sup.host.runtime().is_some() {
        let cooldowns = sup.host.model_cooldowns()?;
        filter_model_candidates_against(&mut req.web_model_candidates, &cooldowns)?;
    }

    let targets = list_targets(req.cdp_port, Duration::from_secs(3))
        .await
        .map_err(|err| {
            DelegateError::new(
                DelegateErrorKind::CdpUnavailable,
                format!(
                    "Chrome CDP on 127.0.0.1:{} unavailable ({err}). Launch Chrome with --remote-debugging-port={}",
                    req.cdp_port, req.cdp_port
                ),
            )
        })?;

    if req.force
        && let Some(bus) = sup.host.active_tools().task_bus()
        && let Some(prev_active) = bus.active_task_id()
        && sup.has_active_run(&prev_active)
    {
        let _ = sup.cancel(&prev_active, true).await;
    }

    let mode = if req.continue_chat { "continue" } else { "new" };
    let submit = SubmitTaskRequest {
        prompt: redactor.redact(TextKind::Source, &req.prompt),
        mode: Some(mode.to_owned()),
        constraints: req.constraints.clone(),
        acceptance_criteria: req.acceptance_criteria.clone(),
        acceptance_commands: req.acceptance_commands.clone(),
        acceptance_cwd: req.acceptance_cwd.clone(),
        acceptance_timeout_sec: Some(req.acceptance_timeout_sec),
        max_acceptance_retries: Some(req.max_acceptance_retries),
        template: req.template,
        context_files: req.context_files.clone(),
        review_feedback: req.review_feedback.clone(),
        base_head: None,
        batch_id: req.batch_id.clone(),
        batch_index: req.batch_index,
        allowed_write_globs: req.allowed_write_globs.clone(),
        forbidden_paths: req.forbidden_paths.clone(),
        managed: req.managed.clone(),
        lease_owner: lease_owner.clone(),
        workspace_root: workspace_root.clone(),
        force: req.force,
    };

    let submitted = sup
        .host
        .submit_managed_task(HostSubmitRequest {
            submit,
            workspace_root: workspace_root.clone(),
        })
        .await?;
    let task_id = submitted.task_id.clone();
    if let Some(root) = &submitted.root {
        workspace_root = Some(root.clone());
    }

    let is_managed = req.managed.is_some();
    let is_cross_review_child = lease_owner.is_some();
    let persist_legacy_session = req.persist_session && submitted.isolation_branch.is_none();
    let paths = sup.host.paths();
    let ws_for_tab = workspace_root
        .clone()
        .unwrap_or_else(|| original_root.clone());

    let acquired = match Arc::clone(&sup.tab_leases)
        .acquire_for_task(TabAcquireParams {
            cdp_port: req.cdp_port,
            targets,
            selectors: selectors.clone(),
            task_id: task_id.clone(),
            workspace_root: ws_for_tab,
            continue_chat: req.continue_chat,
            isolation_branch: submitted.isolation_branch.clone(),
            mention: req.mention.clone(),
            persist_legacy_session,
            paths: paths.clone(),
        })
        .await
    {
        Ok(tab) => tab,
        Err(err) => {
            sup.host.release_failed_submit(task_id, true).await;
            return Err(err);
        }
    };

    let target = acquired.target;
    let opened_new_tab = acquired.opened_new_tab;
    let Some(ws_url) = target.web_socket_debugger_url.as_deref() else {
        if opened_new_tab {
            let _ = close_tab(req.cdp_port, &target.id, Duration::from_secs(2)).await;
        }
        sup.tab_leases
            .release_failed_launch(&target.id, &task_id, opened_new_tab, false);
        sup.host.release_failed_submit(task_id, true).await;
        return Err(DelegateError::new(
            DelegateErrorKind::CdpUnavailable,
            "selected Chrome tab has no webSocketDebuggerUrl",
        ));
    };

    let _ = activate_tab(req.cdp_port, &target.id, Duration::from_secs(2)).await;
    let cdp = match CdpClient::connect(ws_url, Duration::from_secs(5)).await {
        Ok(client) => client,
        Err(err) => {
            if opened_new_tab {
                let _ = close_tab(req.cdp_port, &target.id, Duration::from_secs(2)).await;
            }
            sup.tab_leases
                .release_failed_launch(&target.id, &task_id, opened_new_tab, false);
            sup.host.release_failed_submit(task_id, true).await;
            return Err(DelegateError::new(
                DelegateErrorKind::CdpUnavailable,
                format!("CDP connect failed: {err}"),
            ));
        }
    };
    let _ = timeout(Duration::from_secs(2), cdp.bring_to_front()).await;

    let mut current_url = target.url.clone();
    let mut web_meta = WebSessionMeta::default();
    let ready_timeout = Duration::from_secs(req.ready_timeout_sec.unwrap_or(60).clamp(1, 300));
    let mut opts = req.into_delegate_options(0);
    opts.prompt = redactor.redact(TextKind::Source, &opts.prompt);

    let send_outcome = run_phase1_cdp(
        Arc::clone(&sup),
        &cdp,
        selectors.clone(),
        task_id.clone(),
        opts.clone(),
        validated_attachments,
        redactor.clone(),
        acquired.session_hint,
        acquired.skip_mention,
        ready_timeout,
        req.attach_timeout_sec,
        req.approval_policy == ApprovalPolicy::Suspend,
        current_url.clone(),
        web_meta.clone(),
    )
    .await;

    match send_outcome {
        Ok((baseline, prompt_sent_with_approval, updated_url, updated_meta)) => {
            current_url = updated_url;
            web_meta = updated_meta;
            sup.tab_leases.observe_url(
                &target.id,
                &task_id,
                &current_url,
                web_meta.ui_mode.as_deref(),
                web_meta.web_model.as_deref(),
                persist_legacy_session,
                paths.as_ref(),
            );
            let session_url = if !current_url.is_empty() {
                current_url.clone()
            } else {
                GEMINI_APP_URL.to_owned()
            };
            let report_path = submitted
                .report_path
                .as_ref()
                .map(|p| strip_verbatim_prefix(p).display().to_string());
            let mut initial_approval_pending = false;
            let mut initial_approval_card = None;
            if prompt_sent_with_approval {
                initial_approval_pending = true;
                if let Some(bus) = sup.host.active_tools().task_bus() {
                    let _ = bus.transition_task(
                        &task_id,
                        TaskStatus::AwaitingHuman,
                        Some(HumanBlock::ApprovalCard.reason().to_owned()),
                    );
                }
                sup.tab_leases.mark_suspended(&target.id, &task_id);
                if let Ok(probe) = selectors.probe_page(&cdp).await {
                    initial_approval_card = probe.approval_card.clone();
                    sup.set_approval_card(&task_id, probe.approval_card);
                }
            }
            tracing::info!(
                task_id = %task_id,
                target_id = %target.id,
                managed = is_managed,
                approval_policy = ?req.approval_policy,
                initial_approval_pending,
                "delegated task launched; handing off to supervisor phase 2"
            );
            Ok(LaunchOutcome::Spawn {
                response: DelegateStartResponse {
                    task_id: task_id.clone(),
                    status: "running".to_owned(),
                    target_id: target.id.clone(),
                    session_url,
                    isolation_branch: submitted.isolation_branch.clone(),
                    report_path,
                    delegate_report: None,
                },
                context: Box::new(SpawnContext {
                    task_id,
                    opts,
                    managed: is_managed,
                    approval_policy: req.approval_policy,
                    no_notify: req.no_notify,
                    connecting_stall_sec: req.connecting_stall_sec,
                    paths,
                    workspace_root,
                    original_root,
                    user_report_path: req.report_path,
                    runtime_report_path: submitted.report_path,
                    is_cross_review_child,
                    target,
                    cdp,
                    selectors,
                    current_url,
                    web_meta,
                    persist_legacy_session,
                    redactor,
                    baseline,
                    last_seq: submitted.seq,
                    started,
                    initial_approval_pending,
                    initial_approval_card,
                }),
            })
        }
        Err(StartError::NeedsHuman {
            block,
            url,
            last_reply_preview,
        }) => {
            tracing::warn!(
                task_id = %task_id,
                target_id = %target.id,
                reason = block.reason(),
                "delegated task blocked during phase 1 launch"
            );
            if !url.is_empty() {
                current_url = url;
            }
            let capture = match selectors.read_last_reply(&cdp).await {
                Ok(reply) if !reply.is_empty() => reply,
                _ => last_reply_preview,
            };
            let target_id = target.id.clone();
            let report = finish_phase1_human(
                Arc::clone(&sup),
                Phase1HumanInput {
                    task_id,
                    target_id,
                    opts,
                    managed: is_managed,
                    no_notify: req.no_notify,
                    persist_legacy_session,
                    is_cross_review_child,
                    workspace_root,
                    original_root,
                    user_report_path: req.report_path,
                    runtime_report_path: submitted.report_path,
                    current_url,
                    web_meta,
                    redactor,
                    started,
                    block,
                    capture,
                },
            )
            .await;

            Ok(LaunchOutcome::Immediate(DelegateStartResponse {
                task_id: report.task_id.clone(),
                status: report.exit_reason.clone(),
                target_id: target.id,
                session_url: report
                    .chat_url
                    .clone()
                    .unwrap_or_else(|| GEMINI_APP_URL.to_owned()),
                isolation_branch: report
                    .isolation
                    .as_ref()
                    .map(|i| i.isolation_branch.clone())
                    .or(submitted.isolation_branch),
                report_path: report.report_path.clone(),
                delegate_report: Some(report),
            }))
        }
        Err(StartError::Delegate(err)) => {
            tracing::warn!(
                task_id = %task_id,
                target_id = %target.id,
                kind = ?err.kind,
                error = %err.message,
                "delegated task failed during phase 1 launch"
            );
            let stop_ok = timeout(STOP_GENERATION_TIMEOUT, selectors.stop_generation(&cdp))
                .await
                .is_ok_and(|res| res.is_ok());
            if opened_new_tab {
                let _ = close_tab(req.cdp_port, &target.id, Duration::from_secs(2)).await;
            }
            sup.tab_leases
                .release_failed_launch(&target.id, &task_id, opened_new_tab, !stop_ok);
            sup.host.release_failed_submit(task_id, true).await;
            Err(err)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_phase1_cdp(
    sup: Arc<DelegateSupervisor>,
    cdp: &CdpClient,
    selectors: DomSelectors,
    task_id: String,
    opts: DelegateOptions,
    validated_attachments: Vec<PathBuf>,
    redactor: Redactor,
    session_hint: Option<DelegateSession>,
    skip_mention: bool,
    ready_timeout: Duration,
    attach_timeout_sec: Option<u64>,
    suspend_on_approval: bool,
    current_url: String,
    web_meta: WebSessionMeta,
) -> Result<(ReplyBaseline, bool, String, WebSessionMeta), StartError> {
    let (baseline, current_url, web_meta) = wait_ready_and_apply_gates(
        cdp,
        selectors.clone(),
        ReadyGateConfig {
            ui_mode: opts.ui_mode.clone(),
            web_model_candidates: opts.web_model_candidates.clone(),
            continue_chat: opts.continue_chat,
            ready_timeout,
        },
        session_hint,
        current_url,
        web_meta,
    )
    .await?;

    if sup.host.runtime().is_some()
        && let Some(model) = web_meta.web_model.as_deref()
    {
        let cooldowns = sup.host.model_cooldowns().map_err(StartError::Delegate)?;
        ensure_model_not_cooling(&cooldowns, model).map_err(StartError::Delegate)?;
    }

    match attach_and_send_prompt(
        cdp,
        selectors,
        task_id,
        opts,
        validated_attachments,
        redactor,
        skip_mention,
        attach_timeout_sec,
    )
    .await
    {
        Ok(()) => Ok((baseline, false, current_url, web_meta)),
        Err(StartError::NeedsHuman {
            block: HumanBlock::ApprovalCard,
            ..
        }) if suspend_on_approval => Ok((baseline, true, current_url, web_meta)),
        Err(other) => Err(other),
    }
}

struct Phase1HumanInput {
    task_id: String,
    target_id: String,
    opts: DelegateOptions,
    managed: bool,
    no_notify: bool,
    persist_legacy_session: bool,
    is_cross_review_child: bool,
    workspace_root: Option<PathBuf>,
    original_root: PathBuf,
    user_report_path: Option<PathBuf>,
    runtime_report_path: Option<PathBuf>,
    current_url: String,
    web_meta: WebSessionMeta,
    redactor: Redactor,
    started: Instant,
    block: HumanBlock,
    capture: String,
}

async fn finish_phase1_human(
    sup: Arc<DelegateSupervisor>,
    input: Phase1HumanInput,
) -> DelegateReport {
    let paths = sup.host.paths();
    let report_override = if input.is_cross_review_child {
        input.runtime_report_path.as_deref()
    } else if input.managed {
        input
            .runtime_report_path
            .as_deref()
            .or(input.user_report_path.as_deref())
    } else {
        input.user_report_path.as_deref()
    };

    let capture = input.capture;

    let mut report = if let HumanBlock::RateLimited(retry) = input.block {
        let model = input
            .web_meta
            .web_model
            .as_deref()
            .or_else(|| input.opts.web_model_candidates.first().map(String::as_str))
            .unwrap_or("*");
        let redacted_model = input.redactor.redact(TextKind::Source, model);
        let _ = sup.host.record_model_cooldown(redacted_model, retry);
        let reason = input.block.reason();
        finalize_bus_task(
            &sup,
            &input.task_id,
            TaskStatus::RateLimited,
            reason,
            Vec::new(),
            false,
        );
        let ctx = ReportContext {
            task_id: &input.task_id,
            started: input.started,
            chat_url: Some(input.current_url.clone()),
            web_meta: &input.web_meta,
            requested_models: &input.opts.web_model_candidates,
            envelope: None,
            workspace_root: input.workspace_root.as_deref(),
            report_path_override: report_override,
            paths: paths.as_ref(),
            redactor: &input.redactor,
        };
        let mut rep = ctx.build_final_report(
            TaskStatus::RateLimited,
            Some(capture),
            Some(reason.to_owned()),
        );
        rep.retry_after_sec = Some(retry);
        rep.update_persisted_full();
        rep
    } else {
        let approval_card = matches!(input.block, HumanBlock::ApprovalCard);
        if approval_card {
            let card = sup.approval_card(&input.task_id);
            spawn_info_approval_notification(card, input.redactor.clone(), input.no_notify);
        }
        let reason = input.block.reason();
        finalize_bus_task(
            &sup,
            &input.task_id,
            TaskStatus::NeedsHuman,
            reason,
            vec![reason.to_owned()],
            approval_card,
        );
        let ctx = ReportContext {
            task_id: &input.task_id,
            started: input.started,
            chat_url: Some(input.current_url.clone()),
            web_meta: &input.web_meta,
            requested_models: &input.opts.web_model_candidates,
            envelope: None,
            workspace_root: input.workspace_root.as_deref(),
            report_path_override: report_override,
            paths: paths.as_ref(),
            redactor: &input.redactor,
        };
        ctx.build_human_report(reason, capture)
    };

    let tab_state = if matches!(
        input.block,
        HumanBlock::ApprovalCard | HumanBlock::RateLimited(_)
    ) {
        TabLeaseState::Idle
    } else {
        TabLeaseState::Dirty
    };
    sup.tab_leases.finish_task(
        &input.target_id,
        &input.task_id,
        tab_state,
        Some(&input.current_url),
        input.web_meta.ui_mode.as_deref(),
        input.web_meta.web_model.as_deref(),
        input.persist_legacy_session
            && !input.managed
            && is_specific_gemini_chat_url(&input.current_url),
        paths.as_ref(),
    );

    if input.managed {
        if let Ok(managed_rep) = sup
            .host
            .finish_managed_task(input.task_id.clone(), report.clone())
            .await
        {
            report = managed_rep;
        }
        if let Some(target_path) = input.user_report_path.as_deref()
            && let Some(src_path) = report.report_path.as_deref()
        {
            let resolved = if target_path.is_relative() {
                input.original_root.join(target_path)
            } else {
                target_path.to_path_buf()
            };
            let _ = copy_report_file(&resolved, std::path::Path::new(src_path));
        }
    } else if (has_partial_output(report.status) || report.status == TaskStatus::RateLimited)
        && let Some(rt) = sup.host.runtime()
    {
        let _ = rt.set_completed_report(&report);
    }

    report
}

fn finalize_bus_task(
    sup: &Arc<DelegateSupervisor>,
    task_id: &str,
    status: TaskStatus,
    reason: &str,
    blockers: Vec<String>,
    approval_card: bool,
) {
    let Some(bus) = sup.host.active_tools().task_bus() else {
        return;
    };
    let _ = bus.finalize_task(
        task_id,
        FinalizeTaskRequest {
            status,
            summary: Some(reason.to_owned()),
            changed_files: Vec::new(),
            verification: None,
            blockers,
            questions: Vec::new(),
            risk_points: Vec::new(),
            abort_inflight: false,
            approval_card,
        },
    );
}

pub(super) fn copy_report_file(
    target: &std::path::Path,
    source: &std::path::Path,
) -> std::io::Result<()> {
    if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let abs = std::path::absolute(target)?;
    crate::runtime_state::write_atomic(&abs, &fs::read(source)?)
}
