use std::path::PathBuf;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};

use crate::cdp::CdpClient;
use crate::gemini_dom::{
    DomError, DomPhase, DomSelectors, PageProbe, SentinelDone, parse_sentinel, ui_mode_matches,
    web_model_matches,
};
use crate::redact::{Redactor, TextKind};
use crate::task_bus::{McpHeartbeat, TaskStatus, TaskTemplate};

use super::report::{ReportAssemblyInput, ReportContext, ReportPersistence, compute_git_diff_stat};
use super::session::{DelegateSession, TaskEnvelope, WebSessionMeta, classify_dom_error};
use super::{DelegateError, DelegateErrorKind, DelegateOptions};

const DEFAULT_READY_TIMEOUT_SEC: u64 = 60;
pub(super) const STOP_GENERATION_TIMEOUT: Duration = Duration::from_millis(1500);
pub(super) const MAX_BUDGET_CONTINUES: u8 = 2;
pub(super) const MIN_CONTINUE_REMAINING: Duration = Duration::from_secs(5);
pub(super) const MIN_NUDGE_REMAINING: Duration = Duration::from_secs(6);
pub(super) const NUDGE_QUIET_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_TOTAL_NUDGES: u8 = 3;
const DEFAULT_CONNECTING_STALL_SEC: u64 = 45;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ReplyBaseline {
    pub(super) replies: usize,
    pub(super) fingerprint: u32,
    pub(super) last_len: usize,
}

impl ReplyBaseline {
    pub(super) fn from_probe(probe: &PageProbe) -> Self {
        Self {
            replies: probe.reply_count,
            fingerprint: probe.last_reply_fingerprint,
            last_len: probe.last_reply_len,
        }
    }

    pub(super) fn has_new_reply(self, probe: &PageProbe) -> bool {
        // Gemini Web virtualizes long conversations and can keep `reply_count`
        // flat (e.g. 10) after a new turn evicts the oldest rendered turn.
        probe.reply_count > self.replies
            || (probe.reply_count > 0
                && (probe.last_reply_fingerprint != self.fingerprint
                    || probe.last_reply_len != self.last_len))
    }
}

pub(super) struct ConnectingStallTracker {
    threshold: Option<Duration>,
    since: Option<Instant>,
    last_app: Option<String>,
    last_calls: u64,
    recoveries: u8,
}

impl ConnectingStallTracker {
    pub(super) fn from_config_or_env(configured: Option<u64>) -> Self {
        if let Some(secs) = configured {
            let threshold = if secs == 0 {
                None
            } else {
                Some(Duration::from_secs(secs.clamp(2, 300)))
            };
            return Self::with_threshold(threshold);
        }
        Self::from_env()
    }

    pub(super) fn from_env() -> Self {
        let threshold = match std::env::var("GEMINIX_CONNECTING_STALL_SEC") {
            Ok(raw) => match raw.trim().parse::<u64>() {
                Ok(0) => None,
                Ok(secs) => Some(Duration::from_secs(secs.clamp(2, 300))),
                Err(_) => Some(Duration::from_secs(DEFAULT_CONNECTING_STALL_SEC)),
            },
            Err(_) => Some(Duration::from_secs(DEFAULT_CONNECTING_STALL_SEC)),
        };
        Self::with_threshold(threshold)
    }

    pub(super) fn with_threshold(threshold: Option<Duration>) -> Self {
        Self {
            threshold,
            since: None,
            last_app: None,
            last_calls: 0,
            recoveries: 0,
        }
    }

    pub(super) fn observe(
        &mut self,
        probe: &PageProbe,
        has_new_reply: bool,
        envelope: Option<&TaskEnvelope>,
        now: Instant,
    ) -> Option<String> {
        let has_business_tool =
            envelope.is_some_and(|env| env.mcp_heartbeat.has_successful_business_tool);
        if has_new_reply || has_business_tool {
            self.since = None;
            self.last_app = None;
            if let Some(env) = envelope {
                self.last_calls = env.mcp_heartbeat.total_calls_for_task;
            }
            return None;
        }

        let Some(app) = probe.connecting_to_app.as_deref().filter(|_| {
            probe.generating && !probe.approval_card_visible && probe.approval_card.is_none()
        }) else {
            self.since = None;
            if let Some(env) = envelope {
                self.last_calls = env.mcp_heartbeat.total_calls_for_task;
            }
            return None;
        };

        let gateway_idle = envelope.is_none_or(|env| env.mcp_heartbeat.in_flight_calls == 0);
        if !gateway_idle {
            self.since = None;
            if let Some(env) = envelope {
                self.last_calls = env.mcp_heartbeat.total_calls_for_task;
            }
            return None;
        }

        self.last_app = Some(app.to_owned());
        let observed_calls = envelope.map_or(0, |env| env.mcp_heartbeat.total_calls_for_task);
        if observed_calls != self.last_calls {
            self.last_calls = observed_calls;
            self.since = Some(now);
            return None;
        }

        let started = *self.since.get_or_insert(now);
        let limit = self.threshold?;
        if self.recoveries == 0
            && now.saturating_duration_since(started) >= limit
            && envelope.is_none_or(|env| !recent_activity(&env.mcp_heartbeat, limit))
        {
            return Some(app.to_owned());
        }
        None
    }

    pub(super) fn mark_recovery_attempted(&mut self) {
        self.recoveries = self.recoveries.saturating_add(1);
        self.since = None;
    }

    pub(super) fn stalled_app(&self) -> Option<&str> {
        self.last_app.as_deref()
    }
}

pub(super) fn build_connecting_resume_prompt(
    task_id: &str,
    read_only: bool,
    task_claimed: bool,
) -> String {
    match (read_only, task_claimed) {
        (true, true) => format!(
            "Resume task_id=\"{task_id}\" now: continue using read-only geminix tools (re-call `get_pending_task` with task_id=\"{task_id}\" only if needed) and wrap the result in your final message with the nonce delimiters."
        ),
        (true, false) => format!(
            "Resume task_id=\"{task_id}\" now: call `get_pending_task` with task_id=\"{task_id}\", use only read-only tools, and wrap the result in your final message with the nonce delimiters."
        ),
        (false, true) => format!(
            "Resume task_id=\"{task_id}\" now: continue executing the task with geminix tools (re-call `get_pending_task` with task_id=\"{task_id}\" only if needed) and call `report_task_done` with task_id=\"{task_id}\" when finished."
        ),
        (false, false) => format!(
            "Resume task_id=\"{task_id}\" now: call `get_pending_task` with task_id=\"{task_id}\", complete the task with geminix tools, and call `report_task_done` with task_id=\"{task_id}\" when finished."
        ),
    }
}

pub(super) fn parse_ready_timeout_secs(raw: Option<&str>) -> u64 {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_READY_TIMEOUT_SEC)
        .clamp(1, 300)
}

#[derive(Clone, Copy)]
pub(super) enum HumanBlock {
    ApprovalCard,
    Login,
    Captcha,
    RateLimited(u64),
}

impl HumanBlock {
    pub(super) fn from_probe(probe: &PageProbe) -> Option<Self> {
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

    pub(super) fn reason(self) -> &'static str {
        match self {
            Self::ApprovalCard => "Gemini Web is showing an Allow/Deny approval card in Chrome.",
            Self::Login => "Chrome redirected to Google login. Sign in to Gemini Web and retry.",
            Self::Captcha => "Gemini Web displayed a captcha. Resolve it in Chrome.",
            Self::RateLimited(_) => "Gemini Web reached the selected model's rate limit.",
        }
    }
}

pub(super) enum StartError {
    NeedsHuman {
        block: HumanBlock,
        url: String,
        last_reply_preview: String,
    },
    Delegate(DelegateError),
}

impl StartError {
    pub(super) fn from_dom(err: DomError) -> Self {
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

pub(super) struct ReadyGateConfig {
    pub(super) ui_mode: Option<String>,
    pub(super) web_model_candidates: Vec<String>,
    pub(super) continue_chat: bool,
    pub(super) ready_timeout: Duration,
}

pub(super) async fn wait_ready_and_apply_gates(
    cdp: &CdpClient,
    selectors: DomSelectors,
    cfg: ReadyGateConfig,
    session: Option<DelegateSession>,
    mut current_url: String,
    mut web_meta: WebSessionMeta,
) -> Result<(ReplyBaseline, String, WebSessionMeta), StartError> {
    let ready_deadline = Instant::now() + cfg.ready_timeout;
    let has_gates = cfg.ui_mode.is_some() || !cfg.web_model_candidates.is_empty();
    let mut interactive_ready_streak: u8 = 0;
    let mut complete_without_gates_since: Option<Instant> = None;
    let mut last_ready_snapshot: Option<(String, Option<usize>, Option<usize>)> = None;
    let mut stable_ready_streak: u8 = 0;
    let mut baseline = loop {
        let probe = selectors
            .probe_page(cdp)
            .await
            .map_err(StartError::from_dom)?;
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
            cfg.continue_chat || (probe.reply_count == 0 && !probe.url.starts_with("about:"));
        let gates_mounted = (cfg.continue_chat || cfg.ui_mode.is_none() || probe.ui_mode.is_some())
            && (cfg.web_model_candidates.is_empty() || probe.web_model.is_some());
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
                    let first_seen = *complete_without_gates_since.get_or_insert_with(Instant::now);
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
                            let baseline = ReplyBaseline::from_probe(&probe);
                            web_meta.ui_mode = probe.ui_mode;
                            web_meta.web_model = probe.web_model;
                            break baseline;
                        }
                    } else {
                        let baseline = ReplyBaseline::from_probe(&probe);
                        web_meta.ui_mode = probe.ui_mode;
                        web_meta.web_model = probe.web_model;
                        break baseline;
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
                let interactive_ok =
                    interactive_ready_streak >= 2 && stability_ok && (!has_gates || gates_mounted);
                if interactive_ok {
                    let baseline = ReplyBaseline::from_probe(&probe);
                    web_meta.ui_mode = probe.ui_mode;
                    web_meta.web_model = probe.web_model;
                    break baseline;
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
                        cfg.ready_timeout.as_secs(),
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

    if let Some(req_mode) = cfg.ui_mode.as_deref() {
        if cfg.continue_chat && web_meta.ui_mode.is_none() {
            let saved_mode = session.as_ref().and_then(|s| s.ui_mode.as_deref());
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
                selectors
                    .ensure_ui_mode(cdp, req_mode)
                    .await
                    .map_err(StartError::from_dom)?,
            );
        }
    }

    if !cfg.web_model_candidates.is_empty() {
        web_meta.web_model = Some(
            selectors
                .ensure_web_model_candidates(cdp, &cfg.web_model_candidates)
                .await
                .map_err(StartError::from_dom)?,
        );
    }

    if cfg.ui_mode.is_some() || !cfg.web_model_candidates.is_empty() {
        let verify = selectors
            .probe_unblocked_page(cdp)
            .await
            .map_err(StartError::from_dom)?;
        if let Some(req_mode) = cfg.ui_mode.as_deref()
            && (!cfg.continue_chat || verify.ui_mode.is_some())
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
        if !cfg.web_model_candidates.is_empty()
            && !cfg
                .web_model_candidates
                .iter()
                .any(|c| web_model_matches(verify.web_model.as_deref(), c))
        {
            return Err(StartError::Delegate(DelegateError::new(
                DelegateErrorKind::GateMismatch,
                format!(
                    "pre-send verification failed for --web-model {:?} (observed: {:?})",
                    cfg.web_model_candidates, verify.web_model
                ),
            )));
        }
        baseline = ReplyBaseline::from_probe(&verify);
        if verify.ui_mode.is_some() {
            web_meta.ui_mode = verify.ui_mode;
        }
        if verify.web_model.is_some() {
            web_meta.web_model = verify.web_model;
        }
    }

    Ok((baseline, current_url, web_meta))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn attach_and_send_prompt(
    cdp: &CdpClient,
    selectors: DomSelectors,
    task_id: String,
    opts: DelegateOptions,
    validated_attachments: Vec<PathBuf>,
    redactor: Redactor,
    skip_mention: bool,
    attach_timeout_sec: Option<u64>,
) -> Result<(), StartError> {
    if !validated_attachments.is_empty() {
        selectors
            .attach_files_with_timeout(cdp, &validated_attachments, attach_timeout_sec)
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
    let trigger = redactor.redact(TextKind::Source, &trigger);
    selectors
        .send_prompt(cdp, mention_to_use, &trigger)
        .await
        .map_err(|err| match err {
            DomError::ApprovalRequired { .. } => StartError::from_dom(err),
            _ => StartError::Delegate(DelegateError::new(
                DelegateErrorKind::CdpUnavailable,
                format!("failed to send trigger prompt: {err}"),
            )),
        })?;
    Ok(())
}

pub(super) fn is_probe_active_or_blocked(probe: &PageProbe) -> bool {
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

pub(super) fn is_probe_idle_for_nudge(probe: &PageProbe) -> bool {
    matches!(probe.dom_phase, DomPhase::Idle | DomPhase::Unknown)
        && !is_probe_active_or_blocked(probe)
}

pub(super) fn reply_requests_continue(reply_text: &str) -> bool {
    let lower = reply_text.to_ascii_lowercase();
    lower.contains("reply \"continue\"")
        || lower.contains("reply 'continue'")
        || lower.contains("reply `continue`")
        || lower.contains("reply **\"continue\"**")
        || lower.contains("reply **continue**")
}

pub(super) fn build_nudge_message(task_id: &str, reply_text: &str) -> String {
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
pub(super) struct NudgeTracker {
    pending: Option<NudgeWait>,
    nudged_without_progress: bool,
    total_nudges: u8,
}

impl NudgeTracker {
    pub(super) fn can_nudge(&self, enabled: bool) -> bool {
        enabled
            && self.pending.is_none()
            && !self.nudged_without_progress
            && self.total_nudges < MAX_TOTAL_NUDGES
    }

    pub(super) fn record_sent(
        &mut self,
        now: Instant,
        total_tool_calls: u64,
        acceptance_attempts: u32,
    ) {
        self.pending = Some(NudgeWait {
            quiet_since: now,
            baseline_tool_calls: total_tool_calls,
            baseline_acceptance_attempts: acceptance_attempts,
        });
        self.nudged_without_progress = true;
        self.total_nudges = self.total_nudges.saturating_add(1);
    }

    pub(super) fn clear_wait(&mut self) {
        self.pending = None;
        self.nudged_without_progress = false;
    }

    pub(super) fn observe_activity(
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

    pub(super) fn is_quiet_timed_out(&self, now: Instant, timeout: Duration) -> bool {
        self.pending
            .is_some_and(|wait| now.saturating_duration_since(wait.quiet_since) >= timeout)
    }
}

#[derive(Default)]
pub(super) struct ReplyStability {
    previous: Option<(usize, usize, u32, String)>,
    pub(super) idle_samples: u8,
    pub(super) last_idle_sample_at: Option<Instant>,
}

impl ReplyStability {
    pub(super) fn observe(&mut self, probe: &PageProbe, has_new_reply: bool, busy: bool) -> bool {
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

    pub(super) fn reset_idle(&mut self) {
        self.idle_samples = 0;
        self.last_idle_sample_at = None;
    }

    pub(super) fn last_preview(&self) -> &str {
        self.previous.as_ref().map_or("", |(_, _, _, text)| text)
    }
}

pub(super) fn available_reply<'a>(preview: &'a str, saved_reply: Option<&'a str>) -> &'a str {
    if !preview.is_empty() {
        preview
    } else {
        saved_reply.unwrap_or("")
    }
}

pub(super) fn build_nonce_report(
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
    ctx.assemble_and_persist(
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

pub(super) async fn sleep_remainder(started: Instant, min_interval: Duration) {
    let elapsed = started.elapsed();
    if elapsed < min_interval {
        tokio::time::sleep(min_interval - elapsed).await;
    }
}

pub(super) fn recent_activity(hb: &McpHeartbeat, window: Duration) -> bool {
    let Some(ts) = hb.last_activity_at.as_deref() else {
        return false;
    };
    let Ok(parsed) = DateTime::parse_from_rfc3339(ts) else {
        return false;
    };
    let elapsed = Utc::now().signed_duration_since(parsed.with_timezone(&Utc));
    elapsed.to_std().is_ok_and(|d| d < window)
}

pub(super) fn matching_sentinel_for(
    task_id: &str,
    allow_text_sentinel: bool,
    reply: Option<&str>,
) -> Option<SentinelDone> {
    if !allow_text_sentinel {
        return None;
    }
    let sentinel = reply.and_then(parse_sentinel)?;
    (sentinel.task_id.as_deref() == Some(task_id)).then_some(sentinel)
}
