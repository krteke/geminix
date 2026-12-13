use std::path::PathBuf;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};

use crate::cdp::CdpClient;
use crate::gemini_dom::{
    DomError, DomPhase, DomSelectors, PageProbe, SentinelDone, attach_files_with_timeout,
    ensure_ui_mode, ensure_web_model_candidates, parse_sentinel, probe_page, probe_unblocked_page,
    send_prompt, ui_mode_matches, web_model_matches,
};
use crate::redact::{Redactor, TextKind};
use crate::task_bus::{McpHeartbeat, TaskStatus, TaskTemplate};

use super::report::{
    ReportAssemblyInput, ReportContext, ReportPersistence, assemble_and_persist_reports,
    compute_git_diff_stat,
};
use super::session::{DelegateSession, WebSessionMeta, classify_dom_error};
use super::{DelegateError, DelegateErrorKind, DelegateOptions};

const DEFAULT_READY_TIMEOUT_SEC: u64 = 60;
pub(super) const STOP_GENERATION_TIMEOUT: Duration = Duration::from_millis(1500);
pub(super) const MAX_BUDGET_CONTINUES: u8 = 2;
pub(super) const MIN_CONTINUE_REMAINING: Duration = Duration::from_secs(5);
pub(super) const MIN_NUDGE_REMAINING: Duration = Duration::from_secs(6);
pub(super) const NUDGE_QUIET_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_TOTAL_NUDGES: u8 = 3;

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
) -> Result<(usize, String, WebSessionMeta), StartError> {
    let ready_deadline = Instant::now() + cfg.ready_timeout;
    let has_gates = cfg.ui_mode.is_some() || !cfg.web_model_candidates.is_empty();
    let mut interactive_ready_streak: u8 = 0;
    let mut complete_without_gates_since: Option<Instant> = None;
    let mut last_ready_snapshot: Option<(String, Option<usize>, Option<usize>)> = None;
    let mut stable_ready_streak: u8 = 0;
    let mut baseline_replies = loop {
        let probe = probe_page(cdp, &selectors)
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
                let interactive_ok =
                    interactive_ready_streak >= 2 && stability_ok && (!has_gates || gates_mounted);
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
                ensure_ui_mode(cdp, &selectors, req_mode)
                    .await
                    .map_err(StartError::from_dom)?,
            );
        }
    }

    if !cfg.web_model_candidates.is_empty() {
        web_meta.web_model = Some(
            ensure_web_model_candidates(cdp, &selectors, &cfg.web_model_candidates)
                .await
                .map_err(StartError::from_dom)?,
        );
    }

    if cfg.ui_mode.is_some() || !cfg.web_model_candidates.is_empty() {
        let verify = probe_unblocked_page(cdp, &selectors)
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
        if verify.ui_mode.is_some() {
            web_meta.ui_mode = verify.ui_mode;
        }
        if verify.web_model.is_some() {
            web_meta.web_model = verify.web_model;
        }
        baseline_replies = verify.reply_count;
    }

    Ok((baseline_replies, current_url, web_meta))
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
        attach_files_with_timeout(cdp, &selectors, &validated_attachments, attach_timeout_sec)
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
    send_prompt(cdp, &selectors, mention_to_use, &trigger)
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

#[cfg(any(test, target_os = "macos", target_os = "linux"))]
fn desktop_notify_disabled(value: Option<&str>) -> bool {
    value.is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
}

pub(super) fn notify_approval_required_with(no_notify: bool) {
    if no_notify {
        return;
    }
    notify_approval_required();
}

pub(super) fn notify_approval_required() {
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
        let _ = tokio::process::Command::from(command).spawn();
    }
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
    idle_samples: u8,
    last_idle_sample_at: Option<Instant>,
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

        tracker.record_sent(t0, 5, 0);
        assert!(!tracker.can_nudge(true));
        tracker.observe_activity(t0 + Duration::from_secs(29), false, 5, 0, 0);
        assert!(!tracker.is_quiet_timed_out(t0 + Duration::from_secs(29), NUDGE_QUIET_TIMEOUT));
        assert!(tracker.is_quiet_timed_out(t0 + Duration::from_secs(30), NUDGE_QUIET_TIMEOUT));

        tracker.observe_activity(t0 + Duration::from_secs(20), true, 5, 0, 0);
        assert!(!tracker.is_quiet_timed_out(t0 + Duration::from_secs(49), NUDGE_QUIET_TIMEOUT));
        assert!(tracker.is_quiet_timed_out(t0 + Duration::from_secs(50), NUDGE_QUIET_TIMEOUT));

        tracker.observe_activity(t0 + Duration::from_secs(25), false, 5, 0, 1);
        assert!(tracker.pending.is_none());
        assert!(!tracker.is_quiet_timed_out(t0 + Duration::from_secs(120), NUDGE_QUIET_TIMEOUT));
        assert!(tracker.can_nudge(true));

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
