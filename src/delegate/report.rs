use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::guard::truncate_utf8;
use crate::redact::TextKind;
use crate::sandbox::strip_verbatim_prefix;
use crate::task_bus::{AcceptanceAttempt, TaskStatus, TaskTemplate};

use super::review::CrossReviewSummary;
use super::session::{TaskEnvelope, WebSessionMeta, is_specific_gemini_chat_url};
use super::tab_lease::TabLeaseState;
use super::{OutputFormat, exit_code_for_status, exit_reason_for_status};

const MAX_WEB_EXCERPT_BYTES: usize = 400;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FactualTaskState {
    pub web_state: String,
    pub can_resume: bool,
    pub can_continue: bool,
    pub recommended_action: String,
}

pub fn compute_factual_state(
    status: TaskStatus,
    tab_state: Option<TabLeaseState>,
    isolated: bool,
    chat_url: Option<&str>,
) -> FactualTaskState {
    let has_specific_chat = chat_url.is_some_and(is_specific_gemini_chat_url);
    let dirty = tab_state == Some(TabLeaseState::Dirty);

    let web_state = if dirty {
        "dirty"
    } else if tab_state == Some(TabLeaseState::Suspended) || status == TaskStatus::AwaitingHuman {
        "awaiting_approval"
    } else if status == TaskStatus::ToolBudgetPaused {
        "tool_budget_paused"
    } else if tab_state == Some(TabLeaseState::Busy)
        || matches!(
            status,
            TaskStatus::Pending | TaskStatus::Claimed | TaskStatus::Running
        )
    {
        "running"
    } else if status == TaskStatus::NeedsHuman {
        "blocked_human"
    } else if status == TaskStatus::RateLimited {
        "rate_limited"
    } else if status.is_terminal() {
        "idle"
    } else {
        "unknown"
    };

    let can_resume = !status.is_terminal() && !dirty;
    let can_continue = status.is_terminal()
        && !isolated
        && !dirty
        && has_specific_chat
        && matches!(
            status,
            TaskStatus::Completed
                | TaskStatus::CompletedUnreported
                | TaskStatus::NeedsInput
                | TaskStatus::NeedsHuman
                | TaskStatus::Failed
        );

    let recommended_action = match status {
        TaskStatus::AwaitingHuman => "wait_after_human_approval",
        TaskStatus::ToolBudgetPaused => "wait_or_nudge",
        TaskStatus::Pending | TaskStatus::Claimed | TaskStatus::Running => "wait",
        TaskStatus::Completed => "inspect_and_accept",
        TaskStatus::NeedsInput => {
            if can_continue {
                "clarify_and_continue"
            } else {
                "clarify_and_start_new"
            }
        }
        TaskStatus::NeedsHuman => {
            if can_continue {
                "resolve_human_gate_or_continue"
            } else {
                "resolve_human_gate_and_start_new"
            }
        }
        TaskStatus::CompletedUnreported => {
            if can_continue {
                "inspect_report_or_continue"
            } else {
                "inspect_report_or_start_new"
            }
        }
        TaskStatus::RateLimited => "wait_cooldown_or_switch_model",
        TaskStatus::TimedOut | TaskStatus::Cancelled => {
            if dirty {
                "start_new_chat_dirty_tab"
            } else {
                "narrow_scope_and_start_new"
            }
        }
        TaskStatus::Failed => {
            if can_continue {
                "inspect_blockers_or_continue"
            } else {
                "inspect_blockers_and_start_new"
            }
        }
    };

    FactualTaskState {
        web_state: web_state.to_owned(),
        can_resume,
        can_continue,
        recommended_action: recommended_action.to_owned(),
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FullDelegateReport {
    pub task_id: String,
    pub status: TaskStatus,
    pub exit_code: i32,
    pub exit_reason: String,
    pub duration_ms: u64,
    pub mcp_tool_calls: u64,
    pub chat_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_model: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requested_models: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceptance_passed: Option<bool>,
    #[serde(default)]
    pub acceptance_attempts: u32,
    #[serde(default)]
    pub acceptance_summary: Vec<String>,
    #[serde(default)]
    pub acceptance_history: Vec<AcceptanceAttempt>,
    pub summary: String,
    pub changed_files: Vec<String>,
    pub verification: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol_summary: Option<String>,
    pub git_diff_stat: String,
    pub ledger_summary: String,
    #[serde(default)]
    pub risk_points: Vec<String>,
    pub questions: Vec<String>,
    pub blockers: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub partial_output: bool,
    pub web_reply_excerpt: Option<String>,
    pub action_required: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<CrossReviewSummary>,
    #[serde(default, flatten)]
    pub isolation: Option<crate::runtime_state::IsolationResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_sec: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_resume: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_continue: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommended_action: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct DelegateReport {
    pub task_id: String,
    pub status: TaskStatus,
    pub exit_code: i32,
    pub exit_reason: String,
    pub duration_ms: u64,
    pub mcp_tool_calls: u64,
    pub chat_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_model: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requested_models: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceptance_passed: Option<bool>,
    #[serde(default)]
    pub acceptance_attempts: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acceptance_summary: Vec<String>,
    pub summary: String,
    pub changed_files: Vec<String>,
    pub git_diff_stat: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub risk_points: Vec<String>,
    pub questions: Vec<String>,
    pub blockers: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub partial_output: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_reply_excerpt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_required: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<CrossReviewSummary>,
    #[serde(default, flatten)]
    pub isolation: Option<crate::runtime_state::IsolationResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_sec: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_resume: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_continue: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommended_action: Option<String>,
}

impl DelegateReport {
    pub fn apply_factual_state(&mut self, tab_state: Option<TabLeaseState>, isolated: bool) {
        let effective_tab = tab_state.or_else(|| {
            (self.web_state.as_deref() == Some("dirty")).then_some(TabLeaseState::Dirty)
        });
        let factual = compute_factual_state(
            self.status,
            effective_tab,
            isolated || self.isolation.is_some(),
            self.chat_url.as_deref(),
        );
        self.web_state = Some(factual.web_state);
        self.can_resume = Some(factual.can_resume);
        self.can_continue = Some(factual.can_continue);
        self.recommended_action = Some(factual.recommended_action);
    }
}

pub(super) struct ReportContext<'a> {
    pub(super) task_id: &'a str,
    pub(super) started: Instant,
    pub(super) chat_url: Option<String>,
    pub(super) web_meta: &'a WebSessionMeta,
    pub(super) requested_models: &'a [String],
    pub(super) envelope: Option<&'a TaskEnvelope>,
    pub(super) workspace_root: Option<&'a Path>,
    pub(super) report_path_override: Option<&'a Path>,
    pub(super) paths: Option<&'a crate::paths::AppPaths>,
    pub(super) redactor: &'a crate::redact::Redactor,
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct ReportAssemblyInput {
    pub(super) summary: String,
    pub(super) changed_files: Vec<String>,
    pub(super) verification: Option<String>,
    pub(super) git_stat: String,
    pub(super) risk_points: Vec<String>,
    pub(super) questions: Vec<String>,
    pub(super) blockers: Vec<String>,
    pub(super) web_reply_excerpt: Option<String>,
    pub(super) action_required: Option<String>,
    pub(super) allow_compact_excerpt: bool,
}

pub(super) struct ReportPersistence {
    pub(super) report: DelegateReport,
    pub(super) saved_to_requested_path: bool,
}

impl ReportContext<'_> {
    pub(super) fn build_final_report(
        &self,
        status: TaskStatus,
        web_reply_excerpt: Option<String>,
        action_required: Option<String>,
    ) -> DelegateReport {
        let git_stat = self
            .workspace_root
            .map(compute_git_diff_stat)
            .unwrap_or_default();
        let rep = self.envelope.and_then(|e| e.task.report.as_ref());
        let raw_summary_empty = rep.is_none_or(|r| r.summary.trim().is_empty());
        let pause_reason = self
            .envelope
            .and_then(|e| e.task.pause_reason.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let summary = rep.map(|r| r.summary.clone()).unwrap_or_else(|| match status {
            TaskStatus::CompletedUnreported => "Gemini Web finished without calling report_task_done; see web_reply_excerpt and git_diff_stat.".into(),
            TaskStatus::NeedsInput => "Gemini Web asked a clarifying question; see web_reply_excerpt.".into(),
            TaskStatus::AwaitingHuman => pause_reason.map_or_else(
                || "Delegated task is awaiting human approval or intervention.".into(),
                |r| format!("Delegated task is awaiting human approval or intervention: {r}"),
            ),
            TaskStatus::ToolBudgetPaused => pause_reason.map_or_else(
                || "Delegated task is paused after reaching the tool budget.".into(),
                |r| format!("Delegated task is paused after reaching the tool budget: {r}"),
            ),
            TaskStatus::TimedOut => "Delegated task timed out.".into(),
            TaskStatus::Cancelled => "Delegated task was cancelled.".into(),
            _ => format!("Task ended with status {status:?}."),
        });
        let action_required = action_required.or_else(|| {
            if status.is_suspended() {
                pause_reason.map(str::to_owned)
            } else {
                None
            }
        });
        self.assemble_and_persist(
            status,
            ReportAssemblyInput {
                summary,
                changed_files: rep.map(|r| r.changed_files.clone()).unwrap_or_default(),
                verification: rep.and_then(|r| r.verification.clone()),
                git_stat,
                risk_points: rep.map(|r| r.risk_points.clone()).unwrap_or_default(),
                questions: rep.map(|r| r.questions.clone()).unwrap_or_default(),
                blockers: rep.map(|r| r.blockers.clone()).unwrap_or_default(),
                web_reply_excerpt,
                action_required,
                allow_compact_excerpt: raw_summary_empty,
            },
        )
        .report
    }

    pub(super) fn build_human_report(&self, reason: &str, reply: String) -> DelegateReport {
        let git_stat = self
            .workspace_root
            .map(compute_git_diff_stat)
            .unwrap_or_default();
        self.assemble_and_persist(
            TaskStatus::NeedsHuman,
            ReportAssemblyInput {
                summary: reason.to_owned(),
                git_stat,
                blockers: vec![reason.to_owned()],
                web_reply_excerpt: Some(reply),
                action_required: Some(reason.to_owned()),
                ..Default::default()
            },
        )
        .report
    }

    pub(super) fn assemble_and_persist(
        &self,
        status: TaskStatus,
        input: ReportAssemblyInput,
    ) -> ReportPersistence {
        let mut payload = serde_json::to_value(input).expect("report fields are serializable");
        self.redactor.redact_value(&mut payload);
        let input: ReportAssemblyInput =
            serde_json::from_value(payload).expect("report fields preserve their types");
        let exit_code = exit_code_for_status(status);
        let exit_reason = exit_reason_for_status(status).to_owned();
        let partial_output = has_partial_output(status);
        let duration_ms = self.started.elapsed().as_millis() as u64;
        let mcp_tool_calls = self
            .envelope
            .map_or(0, |e| e.mcp_heartbeat.total_calls_for_task);
        let ledger_summary = self
            .envelope
            .and_then(|e| e.ledger_summary.as_deref())
            .unwrap_or("")
            .to_owned();
        let acceptance_attempts = self.envelope.map_or(0, |e| e.task.acceptance_attempts);
        let mut acceptance_history = self
            .envelope
            .map(|e| e.task.acceptance_history.clone())
            .unwrap_or_default();
        for attempt in &mut acceptance_history {
            for result in &mut attempt.results {
                let kind = crate::redact::text_kind_for_command(&result.command);
                result.command = self.redactor.redact(kind, &result.command);
                result.output_tail = self.redactor.redact(kind, &result.output_tail);
            }
        }
        let acceptance_passed = if status == TaskStatus::CompletedUnreported
            && self.envelope.is_some_and(|e| {
                !e.task.acceptance_commands.is_empty()
                    && !e.task.template.is_some_and(TaskTemplate::is_read_only)
            }) {
            Some(false)
        } else {
            self.envelope
                .and_then(|e| e.task.report.as_ref().and_then(|r| r.acceptance_passed))
                .or_else(|| acceptance_history.last().map(|a| a.passed))
        };
        let acceptance_summary = format_acceptance_summary(&acceptance_history);
        let safe = |text: &str| self.redactor.redact(TextKind::Source, text);
        let chat_url = self.chat_url.as_deref().map(safe);
        let ui_mode = self.web_meta.ui_mode.as_deref().map(safe);
        let web_model = self.web_meta.web_model.as_deref().map(safe);
        let requested_models = self
            .requested_models
            .iter()
            .map(|model| safe(model))
            .collect::<Vec<_>>();

        let isolated = self
            .envelope
            .is_some_and(|e| e.task.isolation_branch.is_some());
        let tab_state = self.envelope.and_then(|e| e.tab_state);
        let factual = compute_factual_state(status, tab_state, isolated, chat_url.as_deref());

        let mut full_report = FullDelegateReport {
            task_id: self.task_id.to_owned(),
            status,
            exit_code,
            exit_reason: exit_reason.clone(),
            duration_ms,
            mcp_tool_calls,
            chat_url: chat_url.clone(),
            ui_mode: ui_mode.clone(),
            web_model: web_model.clone(),
            requested_models: requested_models.clone(),
            report_path: None,
            acceptance_passed,
            acceptance_attempts,
            acceptance_summary: acceptance_summary.clone(),
            acceptance_history,
            summary: input.summary.clone(),
            changed_files: input.changed_files.clone(),
            verification: input.verification,
            symbol_summary: self
                .envelope
                .and_then(|env| env.task.report.as_ref())
                .and_then(|report| report.symbol_summary.clone()),
            git_diff_stat: input.git_stat.clone(),
            ledger_summary,
            risk_points: input.risk_points.clone(),
            questions: input.questions.clone(),
            blockers: input.blockers.clone(),
            partial_output,
            web_reply_excerpt: input.web_reply_excerpt.clone(),
            action_required: input.action_required.clone(),
            review: None,
            isolation: None,
            retry_after_sec: None,
            web_state: Some(factual.web_state.clone()),
            can_resume: Some(factual.can_resume),
            can_continue: Some(factual.can_continue),
            recommended_action: Some(factual.recommended_action.clone()),
        };
        let saved_to_requested_path = full_report.persist_with_recovery(
            self.workspace_root,
            self.report_path_override,
            self.paths,
        );

        let compact_excerpt = if (input.allow_compact_excerpt
            && matches!(
                status,
                TaskStatus::CompletedUnreported
                    | TaskStatus::NeedsInput
                    | TaskStatus::NeedsHuman
                    | TaskStatus::AwaitingHuman
                    | TaskStatus::ToolBudgetPaused
            ))
            || (partial_output && full_report.report_path.is_none())
        {
            input
                .web_reply_excerpt
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(|s| truncate_utf8(s, MAX_WEB_EXCERPT_BYTES, "…"))
        } else {
            None
        };
        let compact_requested_models = if self.requested_models.len() > 1 {
            requested_models
        } else {
            Vec::new()
        };

        let report = DelegateReport {
            task_id: self.task_id.to_owned(),
            status,
            exit_code,
            exit_reason,
            duration_ms,
            mcp_tool_calls,
            chat_url,
            ui_mode,
            web_model,
            requested_models: compact_requested_models,
            report_path: full_report.report_path,
            acceptance_passed,
            acceptance_attempts,
            acceptance_summary,
            summary: input.summary,
            changed_files: input.changed_files,
            git_diff_stat: input.git_stat,
            risk_points: input.risk_points,
            questions: input.questions,
            blockers: full_report.blockers,
            partial_output,
            web_reply_excerpt: compact_excerpt,
            action_required: input.action_required,
            review: None,
            isolation: None,
            retry_after_sec: None,
            web_state: Some(factual.web_state),
            can_resume: Some(factual.can_resume),
            can_continue: Some(factual.can_continue),
            recommended_action: Some(factual.recommended_action),
        };
        ReportPersistence {
            report,
            saved_to_requested_path,
        }
    }
}

pub(super) fn has_partial_output(status: TaskStatus) -> bool {
    matches!(
        status,
        TaskStatus::NeedsHuman
            | TaskStatus::AwaitingHuman
            | TaskStatus::ToolBudgetPaused
            | TaskStatus::TimedOut
            | TaskStatus::CompletedUnreported
    )
}

impl DelegateReport {
    pub(super) fn update_persisted_full(&mut self) {
        let Some(path) = self.report_path.as_deref().map(Path::new) else {
            return;
        };
        if let Err(err) = self.update_managed_full(path) {
            let blocker = format!("Could not update report at {}: {err}", path.display());
            tracing::warn!(task_id = %self.task_id, path = %path.display(), error = %err, "failed to update persisted full report");
            self.blockers.insert(0, blocker);
        }
    }

    pub fn update_managed_full(&self, path: &Path) -> io::Result<()> {
        let mut full: FullDelegateReport = match fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => FullDelegateReport {
                task_id: self.task_id.clone(),
                duration_ms: self.duration_ms,
                mcp_tool_calls: self.mcp_tool_calls,
                chat_url: self.chat_url.clone(),
                ui_mode: self.ui_mode.clone(),
                web_model: self.web_model.clone(),
                requested_models: self.requested_models.clone(),
                acceptance_passed: self.acceptance_passed,
                acceptance_attempts: self.acceptance_attempts,
                acceptance_summary: self.acceptance_summary.clone(),
                summary: self.summary.clone(),
                changed_files: self.changed_files.clone(),
                git_diff_stat: self.git_diff_stat.clone(),
                risk_points: self.risk_points.clone(),
                questions: self.questions.clone(),
                blockers: self.blockers.clone(),
                partial_output: self.partial_output,
                web_reply_excerpt: self.web_reply_excerpt.clone(),
                ..Default::default()
            },
            Err(error) => return Err(error),
        };
        full.exit_code = self.exit_code;
        full.exit_reason = self.exit_reason.clone();
        full.status = self.status;
        full.action_required = self.action_required.clone();
        full.review = self.review.clone();
        full.isolation = self.isolation.clone();
        full.retry_after_sec = self.retry_after_sec;
        full.web_state = self.web_state.clone();
        full.can_resume = self.can_resume;
        full.can_continue = self.can_continue;
        full.recommended_action = self.recommended_action.clone();
        full.write_to(path)
    }
}

fn format_acceptance_summary(history: &[AcceptanceAttempt]) -> Vec<String> {
    let Some(last) = history.last() else {
        return Vec::new();
    };
    last.results
        .iter()
        .map(|r| {
            let verdict = if r.passed { "PASS" } else { "FAIL" };
            let detail = if r.timed_out {
                "timeout".to_owned()
            } else if let Some(code) = r.exit_code {
                format!("exit={code}")
            } else {
                "exit=none".to_owned()
            };
            format!("{} => {verdict} ({detail}, {}ms)", r.command, r.duration_ms)
        })
        .collect()
}

fn default_report_path(
    paths: Option<&crate::paths::AppPaths>,
    workspace_root: &Path,
    task_id: &str,
) -> PathBuf {
    let canonical_root = fs::canonicalize(workspace_root)
        .or_else(|_| std::path::absolute(workspace_root))
        .unwrap_or_else(|_| workspace_root.to_path_buf());
    let resolved;
    let paths_opt = match paths {
        Some(p) => Some(p),
        None => {
            resolved = crate::paths::AppPaths::resolve().ok();
            resolved.as_ref()
        }
    };
    paths_opt
        .map(|paths| {
            paths
                .workspace_reports_dir(&canonical_root)
                .join(format!("{task_id}.json"))
        })
        .unwrap_or_else(|| {
            std::env::temp_dir()
                .join("geminix-reports")
                .join(format!("{task_id}.json"))
        })
}

impl FullDelegateReport {
    fn persist_with_recovery(
        &mut self,
        workspace_root: Option<&Path>,
        override_path: Option<&Path>,
        paths: Option<&crate::paths::AppPaths>,
    ) -> bool {
        let root = workspace_root.unwrap_or(Path::new("."));
        let default = default_report_path(paths, root, &self.task_id);
        let requested = override_path.map_or_else(|| default.clone(), |path| root.join(path));
        let err = match self.write_to(&requested) {
            Ok(()) => return true,
            Err(err) => err,
        };
        let blocker = format!("Could not save report to {}: {err}", requested.display());
        tracing::warn!(task_id = %self.task_id, path = %requested.display(), error = %err, "failed to save full delegate report");
        self.blockers.insert(0, blocker);
        if !self.partial_output {
            return false;
        }
        if requested != default {
            match self.write_to(&default) {
                Ok(()) => return false,
                Err(err) => self.blockers.push(format!(
                    "Could not save recovery report to {}: {err}",
                    default.display()
                )),
            }
        }

        let mut recover_in_temp = || {
            let dir = tempfile::Builder::new()
                .prefix("geminix-recovery-")
                .tempdir()?;
            self.write_to(&dir.path().join("report.json"))?;
            let _ = dir.keep();
            Ok::<(), io::Error>(())
        };
        if let Err(err) = recover_in_temp() {
            let blocker = format!("Could not save a temporary recovery report: {err}");
            tracing::warn!(task_id = %self.task_id, error = %err, "failed to save temporary recovery report");
            self.blockers.push(blocker);
        }
        false
    }

    fn write_to(&mut self, target: &Path) -> io::Result<()> {
        self.report_path = None;
        let parent = target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let name = target.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "report path has no filename")
        })?;
        fs::create_dir_all(parent)?;
        let abs_target = fs::canonicalize(parent)?.join(name);
        self.report_path = Some(strip_verbatim_prefix(&abs_target).display().to_string());
        let save = || {
            let bytes = serde_json::to_vec_pretty(self)?;
            let mut temp = NamedTempFile::new_in(parent)?;
            temp.write_all(&bytes)?;
            temp.as_file().sync_all()?;
            temp.persist(&abs_target).map_err(|error| error.error)?;
            Ok(())
        };
        let result = save();
        if result.is_err() {
            self.report_path = None;
        }
        result
    }
}

impl DelegateReport {
    pub fn to_bounded_json(&self, max_bytes: usize) -> String {
        if let Ok(pretty) = serde_json::to_string_pretty(self)
            && pretty.len() <= max_bytes
        {
            return pretty;
        }
        let mut trimmed = self.clone();
        if let Ok(compact) = serde_json::to_string(&trimmed)
            && compact.len() <= max_bytes
        {
            return compact;
        }
        if let Some(ref mut excerpt) = trimmed.web_reply_excerpt {
            *excerpt = truncate_utf8(excerpt, MAX_WEB_EXCERPT_BYTES, "…");
        }
        for cap in [1024usize, 512, 256, 128, 64, 0] {
            if cap == 0 {
                trimmed.web_reply_excerpt = None;
                if let Some(ref mut rev) = trimmed.review {
                    rev.summary = None;
                }
            } else {
                if let Some(ref mut excerpt) = trimmed.web_reply_excerpt {
                    *excerpt = truncate_utf8(excerpt, cap.min(MAX_WEB_EXCERPT_BYTES), "…");
                }
                if let Some(ref mut rev) = trimmed.review
                    && let Some(ref mut rev_sum) = rev.summary
                {
                    *rev_sum = truncate_utf8(rev_sum, cap.min(256), "…");
                }
            }
            trimmed.git_diff_stat = truncate_utf8(&trimmed.git_diff_stat, cap, "…");
            if let Some(isolation) = &mut trimmed.isolation {
                isolation.diff_stat = truncate_utf8(&isolation.diff_stat, cap, "…");
            }
            trimmed.summary = truncate_utf8(&trimmed.summary, cap.max(128), "…");
            if let Some(ref mut action) = trimmed.action_required {
                *action = truncate_utf8(action, cap.max(64), "…");
            }
            if let Ok(compact) = serde_json::to_string(&trimmed)
                && compact.len() <= max_bytes
            {
                return compact;
            }
        }
        trimmed.web_reply_excerpt = None;
        trimmed.git_diff_stat.clear();
        trimmed.changed_files.truncate(8);
        trimmed.acceptance_summary.truncate(4);
        trimmed.risk_points.truncate(4);
        trimmed.questions.truncate(4);
        trimmed.blockers.truncate(4);
        trimmed.requested_models.clear();
        if let Some(ref mut rev) = trimmed.review {
            rev.summary = None;
            rev.review_chat_url = None;
            rev.review_report_path = None;
        }
        trimmed.summary = truncate_utf8(&trimmed.summary, 128, "…");
        if let Ok(compact) = serde_json::to_string(&trimmed)
            && compact.len() <= max_bytes
        {
            return compact;
        }
        trimmed.changed_files.clear();
        trimmed.acceptance_summary.clear();
        trimmed.risk_points.clear();
        trimmed.questions.clear();
        trimmed.blockers.clear();
        trimmed.action_required = None;
        trimmed.chat_url = None;
        trimmed.ui_mode = None;
        trimmed.web_model = None;
        for sum_cap in [128usize, 64, 32, 0] {
            trimmed.summary = if sum_cap == 0 {
                String::new()
            } else {
                truncate_utf8(&trimmed.summary, sum_cap, "…")
            };
            if let Ok(compact) = serde_json::to_string(&trimmed)
                && compact.len() <= max_bytes
            {
                return compact;
            }
        }
        trimmed.review = None;
        for keep_paths in [true, false] {
            if !keep_paths {
                trimmed.report_path = None;
                if let Some(isolation) = &mut trimmed.isolation {
                    isolation.patch_path = None;
                }
            }
            if let Ok(text) = serde_json::to_string(&trimmed)
                && text.len() <= max_bytes
            {
                return text;
            }
        }
        let minimal = serde_json::json!({
        "task_id": self.task_id, "status": self.status, "exit_code": self.exit_code, "exit_reason": self.exit_reason
    }).to_string();
        if minimal.len() <= max_bytes {
            minimal
        } else {
            "{}".into()
        }
    }

    pub(super) fn emit(&self, format: OutputFormat, max_stdout_bytes: usize) {
        match format {
            OutputFormat::Json => {
                println!("{}", self.to_bounded_json(max_stdout_bytes));
            }
            OutputFormat::Markdown => {
                let mut out = format!(
                    "## GemiNix Delegate Report (`{}`)\n- **Status**: `{:?}` (exit={})\n- **Duration**: {} ms\n- **MCP calls**: {}\n",
                    self.task_id,
                    self.status,
                    self.exit_code,
                    self.duration_ms,
                    self.mcp_tool_calls
                );
                if let Some(path) = &self.report_path {
                    out.push_str(&format!("- **Full Report**: `{path}`\n"));
                }
                if let Some(isolation) = &self.isolation {
                    out.push_str(&format!(
                        "- **Isolation branch** `{}`\n",
                        isolation.isolation_branch
                    ));
                    if let Some(command) = &isolation.merge_command {
                        out.push_str(&format!("- **Merge command** `{command}`\n"));
                    }
                    if let Some(path) = &isolation.patch_path {
                        out.push_str(&format!("- **Patch** `{}`\n", path.display()));
                    }
                }
                if let Some(retry) = self.retry_after_sec {
                    out.push_str(&format!("- **Retry after** {retry}s\n"));
                }
                if let Some(passed) = self.acceptance_passed {
                    out.push_str(&format!(
                        "- **Acceptance**: {} (attempts: {})\n",
                        if passed { "PASS" } else { "FAIL" },
                        self.acceptance_attempts
                    ));
                }
                if let Some(url) = &self.chat_url {
                    out.push_str(&format!("- **Chat**: {url}\n"));
                }
                if let Some(mode) = &self.ui_mode {
                    out.push_str(&format!("- **UI Mode**: `{mode}`\n"));
                }
                if let Some(model) = &self.web_model {
                    out.push_str(&format!("- **Web Model**: `{model}`\n"));
                }
                if !self.acceptance_summary.is_empty() {
                    out.push_str("\n### Acceptance Summary\n");
                    for item in &self.acceptance_summary {
                        out.push_str(&format!("- {item}\n"));
                    }
                }
                out.push_str(&format!("\n### Summary\n{}\n", self.summary));
                if !self.blockers.is_empty() {
                    out.push_str("\n### Blockers\n");
                    for blocker in &self.blockers {
                        out.push_str(&format!("- {blocker}\n"));
                    }
                }
                if self.report_path.is_none()
                    && let Some(reply) = &self.web_reply_excerpt
                {
                    out.push_str(&format!("\n### Reply Excerpt\n{reply}\n"));
                }
                if !self.risk_points.is_empty() {
                    out.push_str("\n### Risk Points\n");
                    for r in &self.risk_points {
                        out.push_str(&format!("- {r}\n"));
                    }
                }
                if !self.git_diff_stat.trim().is_empty() {
                    out.push_str(&format!(
                        "\n### Git Diff Stat\n```text\n{}\n```\n",
                        self.git_diff_stat.trim()
                    ));
                }
                if let Some(action) = &self.action_required {
                    out.push_str(&format!("\n### Action Required\n{action}\n"));
                }
                println!("{}", truncate_utf8(&out, max_stdout_bytes, "\n[truncated]"));
            }
        }
    }
}

pub(super) fn compute_git_diff_stat(root: &Path) -> String {
    let output = crate::git_diff::git_std(root)
        .args([
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--stat",
            "--",
            ".",
        ])
        .output();
    match output {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).into_owned(),
        _ => String::new(),
    }
}

pub(super) fn has_workspace_git_diff(root: &Path) -> bool {
    if !compute_git_diff_stat(root).trim().is_empty() {
        return true;
    }
    let output = crate::git_diff::git_std(root)
        .args([
            "diff",
            "--cached",
            "--no-ext-diff",
            "--no-textconv",
            "--stat",
            "--",
            ".",
        ])
        .output();
    output.ok().is_some_and(|out| {
        out.status.success() && !String::from_utf8_lossy(&out.stdout).trim().is_empty()
    })
}
