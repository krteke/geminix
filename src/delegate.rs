//! Orchestration for `geminix delegate` and `geminix task` subcommands.
pub mod attach;
mod batch;
mod doctor;
mod monitor;
mod notify;
mod report;
mod review;
mod session;
pub mod supervisor;
pub mod tab_lease;
mod watchdog;
pub mod worktree;

#[cfg(test)]
mod tests;

pub use batch::{
    BatchCliOptions, BatchDefaults, BatchDelegateReport, BatchItemCompact, BatchManifest,
    BatchTaskItem, StringOrVec, aggregate_batch_exit_code, batch_exit_code_priority,
};
pub use doctor::{DoctorCheck, DoctorCheckStatus, DoctorFormat, DoctorOptions};
pub use report::{DelegateReport, FactualTaskState, FullDelegateReport, compute_factual_state};
pub use review::{CrossReviewSummary, parse_review_findings};
pub use session::{HealthResponse, TaskEnvelope, WorkspacePreflight, is_specific_gemini_chat_url};
pub use supervisor::{
    ApprovalPolicy, ApproveRequest, BoxFuture, DelegateStartRequest, DelegateStartResponse,
    DelegateSupervisor, GatewayHost, HostSubmitRequest, HostSubmittedTask, NudgeRequest,
};
pub use tab_lease::{TabLease, TabLeaseState, TabLeaseStore};

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::cdp::{CdpClient, CdpTarget, list_targets};
use crate::gemini_dom::{DomSelectors, PageProbe};
use crate::local_http::{LocalHttpError, delete_json, get_json, post_json};
use crate::runtime_state::validate_task_id;
use crate::sandbox::strip_verbatim_prefix;
use crate::task_bus::{TaskStatus, TaskTemplate};
use crate::workspace::validate_workspace_alias;

use session::classify_http_error;

pub(crate) const GEMINI_APP_URL: &str = "https://gemini.google.com/app";
pub const MAX_COMPACT_REPORT_BYTES: usize = 3 * 1024;

pub const EXIT_COMPLETED: i32 = 0;
pub const EXIT_LOCAL_ERROR: i32 = 1;
pub const EXIT_FAILED: i32 = 2;
pub const EXIT_NEEDS_INPUT: i32 = 3;
pub const EXIT_NEEDS_HUMAN: i32 = 4;
pub const EXIT_TIMED_OUT: i32 = 5;
pub const EXIT_CANCELLED: i32 = 6;
pub const EXIT_COMPLETED_UNREPORTED: i32 = 7;
pub const EXIT_GATEWAY_UNREACHABLE: i32 = 10;
pub const EXIT_WORKSPACE_CONFLICT: i32 = 11;
pub const EXIT_CDP_UNAVAILABLE: i32 = 12;
pub const EXIT_GATE_MISMATCH: i32 = 13;
pub const EXIT_REVIEW_REJECTED: i32 = 14;
pub const EXIT_RATE_LIMITED: i32 = 15;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DelegateErrorKind {
    RateLimited,
    LocalError,
    GatewayUnreachable,
    WorkspaceConflict,
    CdpUnavailable,
    GateMismatch,
}

impl DelegateErrorKind {
    pub fn exit_code(self) -> i32 {
        match self {
            Self::RateLimited => EXIT_RATE_LIMITED,
            Self::LocalError => EXIT_LOCAL_ERROR,
            Self::GatewayUnreachable => EXIT_GATEWAY_UNREACHABLE,
            Self::WorkspaceConflict => EXIT_WORKSPACE_CONFLICT,
            Self::CdpUnavailable => EXIT_CDP_UNAVAILABLE,
            Self::GateMismatch => EXIT_GATE_MISMATCH,
        }
    }

    pub fn reason(self) -> &'static str {
        match self {
            Self::RateLimited => "rate_limited",
            Self::LocalError => "local_error",
            Self::GatewayUnreachable => "gateway_unreachable",
            Self::WorkspaceConflict => "workspace_conflict",
            Self::CdpUnavailable => "cdp_unavailable",
            Self::GateMismatch => "gate_mismatch",
        }
    }
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct DelegateError {
    pub kind: DelegateErrorKind,
    pub message: String,
    pub retry_after_sec: Option<u64>,
    pub retryable_cold_start: bool,
}

impl DelegateError {
    pub fn new(kind: DelegateErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            retry_after_sec: None,
            retryable_cold_start: false,
        }
    }

    pub fn with_retryable_cold_start(mut self) -> Self {
        self.retryable_cold_start = true;
        self
    }
}

pub fn parse_web_model_candidates(values: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in values {
        for part in raw.split(',') {
            let trimmed = part.trim();
            if !trimmed.is_empty()
                && !out
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(trimmed))
            {
                out.push(trimmed.to_owned());
            }
        }
    }
    out
}

pub fn exit_reason_for_code(code: i32) -> &'static str {
    match code {
        EXIT_COMPLETED => "completed",
        EXIT_FAILED => "failed",
        EXIT_NEEDS_INPUT => "needs_input",
        EXIT_NEEDS_HUMAN => "needs_human",
        EXIT_TIMED_OUT => "timed_out",
        EXIT_CANCELLED => "cancelled",
        EXIT_COMPLETED_UNREPORTED => "completed_unreported",
        EXIT_GATEWAY_UNREACHABLE => "gateway_unreachable",
        EXIT_WORKSPACE_CONFLICT => "workspace_conflict",
        EXIT_CDP_UNAVAILABLE => "cdp_unavailable",
        EXIT_GATE_MISMATCH => "gate_mismatch",
        EXIT_REVIEW_REJECTED => "review_rejected",
        EXIT_RATE_LIMITED => "rate_limited",
        _ => "local_error",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum OutputFormat {
    Json,
    Markdown,
}

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum TaskReasoning {
    Auto,
    Everyday,
    Deep,
}

impl TaskReasoning {
    pub fn web_model(self) -> &'static str {
        match self {
            Self::Auto | Self::Everyday => "Helium",
            Self::Deep => "Neon",
        }
    }

    pub fn web_model_candidates(self) -> &'static [&'static str] {
        match self {
            Self::Auto | Self::Everyday => &["Helium", "Hydrogen"],
            Self::Deep => &["Neon"],
        }
    }

    pub fn resolve(self, prompt: &str) -> Self {
        if self != Self::Auto {
            return self;
        }

        let prompt_lower = prompt.to_lowercase();
        let strong_signals = [
            "系统设计",
            "架构",
            "重构",
            "性能优化",
            "安全审计",
            "漏洞",
            "并发",
            "竞态",
            "根因",
            "深度审阅",
            "全面审查",
            "多模块",
            "分布式",
            "system design",
            "architecture",
            "refactor",
            "performance optimization",
            "security audit",
            "vulnerability",
            "concurrency",
            "race condition",
            "root cause",
            "deep review",
            "comprehensive review",
            "distributed",
        ];
        let work_signals = [
            "实现",
            "新增",
            "修复",
            "迁移",
            "implement",
            "feature",
            "fix",
            "migration",
            "integrate",
        ];
        let strong_score = strong_signals
            .iter()
            .filter(|signal| prompt_lower.contains(**signal))
            .count();
        let work_score = work_signals
            .iter()
            .filter(|signal| prompt_lower.contains(**signal))
            .count();
        let structured_steps = prompt_lower
            .lines()
            .filter(|line| {
                let line = line.trim_start();
                line.starts_with("- ")
                    || line.starts_with("* ")
                    || line.starts_with("1. ")
                    || line.starts_with("2. ")
                    || line.starts_with("3. ")
            })
            .count();
        let score = strong_score * 2
            + usize::from(prompt_lower.chars().count() > 1_200)
            + usize::from(structured_steps >= 3)
            + usize::from(work_score >= 2);

        if score >= 2 {
            Self::Deep
        } else {
            Self::Everyday
        }
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct DelegateOptions {
    pub prompt: String,
    pub constraints: Vec<String>,
    pub acceptance_criteria: Vec<String>,
    pub acceptance_commands: Vec<String>,
    pub acceptance_cwd: Option<String>,
    pub acceptance_timeout_sec: u64,
    pub max_acceptance_retries: u32,
    pub template: Option<TaskTemplate>,
    pub context_files: Vec<String>,
    pub attachments: Vec<String>,
    pub attach_any: bool,
    pub review_feedback: Option<String>,
    pub port: u16,
    pub cdp_port: u16,
    pub mention: Option<String>,
    pub ui_mode: Option<String>,
    #[serde(default)]
    pub task_reasoning: Option<TaskReasoning>,
    pub web_model_candidates: Vec<String>,
    pub continue_chat: bool,
    pub force: bool,
    pub timeout_sec: u64,
    pub approval_timeout_sec: u64,
    pub nudge_once: bool,
    pub allow_text_sentinel: bool,
    pub format: OutputFormat,
    pub selectors_path: Option<PathBuf>,
    pub workspace: Option<PathBuf>,
    pub target_dir: Option<PathBuf>,
    pub auto_switch_workspace: bool,
    pub allow_cross_root: bool,
    pub report_path: Option<PathBuf>,
    pub max_stdout_bytes: usize,
    pub cross_review: bool,
    pub review_model_candidates: Vec<String>,
    pub review_timeout_sec: u64,
    pub fail_on_review_blocker: bool,
    pub persist_session: bool,
    pub batch_id: Option<String>,
    pub batch_index: Option<usize>,
    pub allowed_write_globs: Vec<String>,
    pub forbidden_paths: Vec<String>,
    pub managed: Option<crate::runtime_state::ManagedTaskRequest>,
    pub detach: bool,
    #[doc(hidden)]
    pub lease_owner: Option<String>,
}

#[derive(Clone, Debug)]
pub struct TaskSubmitOptions {
    pub prompt: String,
    pub constraints: Vec<String>,
    pub acceptance_criteria: Vec<String>,
    pub acceptance_commands: Vec<String>,
    pub acceptance_cwd: Option<String>,
    pub acceptance_timeout_sec: u64,
    pub max_acceptance_retries: u32,
    pub template: Option<TaskTemplate>,
    pub context_files: Vec<String>,
    pub review_feedback: Option<String>,
    pub force: bool,
}
pub fn exit_code_for_status(status: TaskStatus) -> i32 {
    match status {
        TaskStatus::Completed => EXIT_COMPLETED,
        TaskStatus::Failed => EXIT_FAILED,
        TaskStatus::NeedsInput => EXIT_NEEDS_INPUT,
        TaskStatus::NeedsHuman => EXIT_NEEDS_HUMAN,
        TaskStatus::TimedOut => EXIT_TIMED_OUT,
        TaskStatus::RateLimited => EXIT_RATE_LIMITED,
        TaskStatus::Cancelled => EXIT_CANCELLED,
        TaskStatus::CompletedUnreported => EXIT_COMPLETED_UNREPORTED,
        TaskStatus::Pending
        | TaskStatus::Claimed
        | TaskStatus::Running
        | TaskStatus::AwaitingHuman
        | TaskStatus::ToolBudgetPaused => EXIT_LOCAL_ERROR,
    }
}

pub fn exit_reason_for_status(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::AwaitingHuman => "awaiting_human",
        TaskStatus::ToolBudgetPaused => "tool_budget_paused",
        _ => exit_reason_for_code(exit_code_for_status(status)),
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct CdpTabInfo {
    pub id: String,
    pub title: String,
    pub url: String,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct CdpProbeResult {
    pub ok: bool,
    pub cdp_port: u16,
    pub page_tabs: usize,
    pub gemini_tab_found: bool,
    pub gemini_tab: Option<CdpTabInfo>,
    pub probe: Option<PageProbe>,
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

pub async fn probe_cdp_status(
    cdp_port: u16,
    selectors_path: Option<&Path>,
) -> Result<CdpProbeResult, String> {
    let selectors = DomSelectors::load_optional(selectors_path).map_err(|err| err.to_string())?;
    let targets = match list_targets(cdp_port, Duration::from_secs(3)).await {
        Ok(t) => t,
        Err(err) => {
            return Ok(CdpProbeResult {
                ok: false,
                cdp_port,
                page_tabs: 0,
                gemini_tab_found: false,
                gemini_tab: None,
                probe: None,
                error: Some(err.to_string()),
                hint: Some(format!(
                    "Start Chrome with --remote-debugging-port={cdp_port} and a dedicated --user-data-dir (required since Chrome 136)"
                )),
            });
        }
    };
    let page_targets: Vec<&CdpTarget> =
        targets.iter().filter(|t| t.target_type == "page").collect();
    let gemini_tab = page_targets
        .iter()
        .find(|t| t.url.contains("gemini.google.com"))
        .copied();
    let mut probe_result: Option<PageProbe> = None;
    let mut probe_error: Option<String> = None;
    if let Some(tab) = gemini_tab
        && let Some(ws_url) = &tab.web_socket_debugger_url
    {
        match CdpClient::connect(ws_url, Duration::from_secs(5)).await {
            Ok(cdp) => match selectors.probe_page(&cdp).await {
                Ok(probe) => probe_result = Some(probe),
                Err(err) => probe_error = Some(err.to_string()),
            },
            Err(err) => probe_error = Some(err.to_string()),
        }
    }
    Ok(CdpProbeResult {
        ok: probe_error.is_none(),
        cdp_port,
        page_tabs: page_targets.len(),
        gemini_tab_found: gemini_tab.is_some(),
        gemini_tab: gemini_tab.map(|t| CdpTabInfo {
            id: t.id.clone(),
            title: t.title.clone(),
            url: t.url.clone(),
        }),
        probe: probe_result,
        error: probe_error,
        hint: None,
    })
}

pub async fn run_probe_cdp(cdp_port: u16, selectors_path: Option<&Path>) -> i32 {
    match probe_cdp_status(cdp_port, selectors_path).await {
        Ok(res) => {
            println!("{}", serde_json::to_string_pretty(&res).unwrap_or_default());
            if res.ok { 0 } else { 1 }
        }
        Err(err) => {
            eprintln!("geminix task probe-cdp: {err}");
            1
        }
    }
}

pub async fn run_task_status(port: u16, task_id: Option<&str>) -> i32 {
    let path = match task_id {
        Some(id) => format!("/local/tasks/{id}"),
        None => "/local/tasks".to_owned(),
    };
    match get_json::<Value>(port, &path, Duration::from_secs(5)).await {
        Ok(val) => {
            println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
            0
        }
        Err(err) => {
            eprintln!("geminix task status: {err}");
            1
        }
    }
}

pub async fn run_task_cancel(port: u16, task_id: &str, abort_inflight: bool) -> i32 {
    let path = format!("/local/tasks/{task_id}/cancel");
    match post_json::<Value>(
        port,
        &path,
        &json!({ "abort_inflight": abort_inflight }),
        Duration::from_secs(5),
    )
    .await
    {
        Ok(val) => {
            println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
            0
        }
        Err(err) => {
            eprintln!("geminix task cancel: {err}");
            1
        }
    }
}

impl TaskSubmitOptions {
    pub async fn submit(self, port: u16) -> i32 {
        match post_json::<Value>(
            port,
            "/local/tasks",
            &json!({
                "prompt": self.prompt,
                "constraints": self.constraints,
                "acceptance_criteria": self.acceptance_criteria,
                "acceptance_commands": self.acceptance_commands,
                "acceptance_cwd": self.acceptance_cwd,
                "acceptance_timeout_sec": self.acceptance_timeout_sec,
                "max_acceptance_retries": self.max_acceptance_retries,
                "template": self.template,
                "context_files": self.context_files,
                "review_feedback": self.review_feedback,
                "force": self.force,
            }),
            Duration::from_secs(5),
        )
        .await
        {
            Ok(val) => {
                println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
                0
            }
            Err(err) => {
                eprintln!("geminix task submit: {err}");
                1
            }
        }
    }
}

pub async fn run_workspace_get(port: u16) -> i32 {
    match get_json::<Value>(port, "/local/workspace", Duration::from_secs(5)).await {
        Ok(val) => {
            println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
            0
        }
        Err(err) => {
            eprintln!("geminix workspace get: {err}");
            1
        }
    }
}

pub async fn run_workspace_set(port: u16, path: &Path) -> i32 {
    if path.as_os_str().is_empty() || !path.is_dir() {
        eprintln!(
            "geminix workspace set: path must be a non-empty existing directory: {}",
            path.display()
        );
        return 1;
    }
    let canonical = match fs::canonicalize(path) {
        Ok(p) => strip_verbatim_prefix(p),
        Err(err) => {
            eprintln!(
                "geminix workspace set: cannot resolve {}: {err}",
                path.display()
            );
            return 1;
        }
    };
    match post_json::<Value>(
        port,
        "/local/workspace",
        &json!({ "root": canonical.display().to_string() }),
        Duration::from_secs(5),
    )
    .await
    {
        Ok(val) => {
            println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
            0
        }
        Err(err) => {
            eprintln!("geminix workspace set: {err}");
            1
        }
    }
}

pub async fn run_workspace_list(port: u16) -> i32 {
    match get_json::<Value>(port, "/local/workspaces", Duration::from_secs(5)).await {
        Ok(val) => {
            println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
            0
        }
        Err(err) => {
            eprintln!("geminix workspace list: {err}");
            1
        }
    }
}

pub async fn run_workspace_add(
    port: u16,
    path: &Path,
    name: Option<&str>,
    set_default: bool,
) -> i32 {
    if let Some(alias) = name
        && let Err(err) = validate_workspace_alias(alias)
    {
        eprintln!("geminix workspace add: {err}");
        return 1;
    }
    if path.as_os_str().is_empty() || !path.is_dir() {
        eprintln!(
            "geminix workspace add: path must be a non-empty existing directory: {}",
            path.display()
        );
        return 1;
    }
    let canonical = match fs::canonicalize(path) {
        Ok(p) => strip_verbatim_prefix(p),
        Err(err) => {
            eprintln!(
                "geminix workspace add: cannot resolve {}: {err}",
                path.display()
            );
            return 1;
        }
    };
    let mut payload = json!({
        "root": canonical.display().to_string(),
        "set_default": set_default,
    });
    if let Some(alias) = name {
        payload["name"] = json!(alias);
    }
    match post_json::<Value>(port, "/local/workspaces", &payload, Duration::from_secs(5)).await {
        Ok(val) => {
            println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
            0
        }
        Err(err) => {
            eprintln!("geminix workspace add: {err}");
            1
        }
    }
}

pub async fn run_workspace_remove(port: u16, name: &str) -> i32 {
    if let Err(err) = validate_workspace_alias(name) {
        eprintln!("geminix workspace remove: {err}");
        return 1;
    }
    let path = format!("/local/workspaces/{name}");
    match delete_json::<Value>(port, &path, Duration::from_secs(5)).await {
        Ok(val) => {
            println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
            0
        }
        Err(err) => {
            eprintln!("geminix workspace remove: {err}");
            1
        }
    }
}

pub async fn run_workspace_default(port: u16, name: &str) -> i32 {
    if let Err(err) = validate_workspace_alias(name) {
        eprintln!("geminix workspace default: {err}");
        return 1;
    }
    match post_json::<Value>(
        port,
        "/local/workspaces/default",
        &json!({ "name": name }),
        Duration::from_secs(5),
    )
    .await
    {
        Ok(val) => {
            println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
            0
        }
        Err(err) => {
            eprintln!("geminix workspace default: {err}");
            1
        }
    }
}

impl DelegateError {
    pub fn to_error_json(&self) -> String {
        let mut value = json!({
            "ok": false,
            "exit_code": self.kind.exit_code(),
            "reason": self.kind.reason(),
            "detail": self.message,
        });
        if let Some(retry) = self.retry_after_sec {
            value["retry_after_sec"] = retry.into();
        }
        value.to_string()
    }
}

pub async fn run_delegate_check_only(
    port: u16,
    target_dir: Option<PathBuf>,
    auto_switch_workspace: bool,
    allow_cross_root: bool,
    format: OutputFormat,
) -> i32 {
    let resolved_target = match target_dir {
        Some(dir) => dir,
        None => match std::env::current_dir() {
            Ok(dir) => dir,
            Err(err) => {
                let err = DelegateError::new(
                    DelegateErrorKind::LocalError,
                    format!("cannot determine working directory: {err}"),
                );
                eprintln!("geminix delegate: {}", err.message);
                if format == OutputFormat::Json {
                    println!("{}", err.to_error_json());
                }
                return err.kind.exit_code();
            }
        },
    };
    let result = async {
        let health = HealthResponse::fetch(port).await?;
        health.preflight_workspace(
            Some(&resolved_target),
            auto_switch_workspace,
            allow_cross_root,
        )
    }
    .await;
    match result {
        Ok(plan) => {
            println!(
                "{}",
                serde_json::to_string(&plan.preflight).unwrap_or_else(|_| "{}".into())
            );
            EXIT_COMPLETED
        }
        Err(err) => {
            eprintln!("geminix delegate: {}", err.message);
            if format == OutputFormat::Json {
                println!("{}", err.to_error_json());
            }
            err.kind.exit_code()
        }
    }
}

#[derive(Deserialize)]
struct GatewayDelegateErrorBody {
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    retry_after_sec: Option<u64>,
}

fn parse_gateway_delegate_error(err: &LocalHttpError, fallback_ctx: &str) -> DelegateError {
    if let LocalHttpError::HttpStatus { status: _, body } = err
        && let Ok(parsed) = serde_json::from_str::<GatewayDelegateErrorBody>(body)
        && parsed.error.as_deref() == Some("delegate_error")
    {
        let kind = match parsed.kind.as_deref() {
            Some("rate_limited") => DelegateErrorKind::RateLimited,
            Some("gateway_unreachable") => DelegateErrorKind::GatewayUnreachable,
            Some("workspace_conflict") => DelegateErrorKind::WorkspaceConflict,
            Some("cdp_unavailable") => DelegateErrorKind::CdpUnavailable,
            Some("gate_mismatch") => DelegateErrorKind::GateMismatch,
            _ => DelegateErrorKind::LocalError,
        };
        let mut out = DelegateError::new(kind, parsed.message.unwrap_or_else(|| body.clone()));
        out.retry_after_sec = parsed.retry_after_sec;
        return out;
    }
    classify_http_error(err, fallback_ctx)
}

impl DelegateOptions {
    pub(super) async fn execute_via_gateway(self) -> Result<Option<DelegateReport>, DelegateError> {
        let start_req = DelegateStartRequest::from_delegate_options(&self)?;
        let ready_sec = start_req.ready_timeout_sec.unwrap_or(60).clamp(1, 300);
        let attach_sec = start_req.attach_timeout_sec.unwrap_or(30).clamp(1, 120);
        let phase1_http_timeout = Duration::from_secs(ready_sec * 2 + attach_sec * 2 + 90);

        let req_payload = serde_json::to_value(&start_req)
            .map_err(|err| DelegateError::new(DelegateErrorKind::LocalError, err.to_string()))?;
        let started = post_json::<DelegateStartResponse>(
            self.port,
            "/local/delegate",
            &req_payload,
            phase1_http_timeout,
        )
        .await
        .map_err(|err| parse_gateway_delegate_error(&err, "starting delegated task"))?;

        if let Some(report) = started.delegate_report {
            if report.status == TaskStatus::NeedsHuman
                && report.blockers.iter().any(|b| b.contains("Allow/Deny"))
            {
                eprintln!(
                    "\x07[GemiNix] Action required: Gemini Web is showing an Allow/Deny approval card. Switch to the debug Chrome window to approve or deny."
                );
            }
            return Ok(Some(report));
        }

        if self.detach {
            println!(
                "{}",
                json!({
                    "task_id": started.task_id,
                    "status": started.status,
                    "target_id": started.target_id,
                    "session_url": started.session_url,
                    "isolation_branch": started.isolation_branch,
                    "report_path": started.report_path,
                })
            );
            return Ok(None);
        }

        let total_wait_sec = self
            .timeout_sec
            .saturating_add(if self.cross_review {
                self.review_timeout_sec
            } else {
                0
            })
            .saturating_add(120)
            .clamp(10, 86_400);
        let report =
            wait_for_task_report(self.port, &started.task_id, total_wait_sec, true).await?;
        if report.status == TaskStatus::NeedsHuman
            && report.blockers.iter().any(|b| b.contains("Allow/Deny"))
        {
            eprintln!(
                "\x07[GemiNix] Action required: Gemini Web is showing an Allow/Deny approval card. Switch to the debug Chrome window to approve or deny."
            );
        }
        Ok(Some(report))
    }

    pub async fn run(self) -> i32 {
        let format = self.format;
        let max_stdout_bytes = self.max_stdout_bytes;
        match self.execute_via_gateway().await {
            Ok(Some(report)) => {
                report.emit(format, max_stdout_bytes);
                report.exit_code
            }
            Ok(None) => EXIT_COMPLETED,
            Err(err) => {
                eprintln!("geminix delegate: {}", err.message);
                if format == OutputFormat::Json {
                    println!("{}", err.to_error_json());
                }
                err.kind.exit_code()
            }
        }
    }
}

async fn wait_for_task_report(
    port: u16,
    id: &str,
    timeout_sec: u64,
    cancel_on_ctrl_c: bool,
) -> Result<DelegateReport, DelegateError> {
    validate_task_id(id)
        .map_err(|e| DelegateError::new(DelegateErrorKind::LocalError, e.to_string()))?;
    let deadline = Instant::now() + Duration::from_secs(timeout_sec.clamp(1, 86_400));
    let mut seq = 0u64;
    let mut cancel_sent = false;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(DelegateReport {
                task_id: id.into(),
                status: TaskStatus::TimedOut,
                exit_code: EXIT_TIMED_OUT,
                exit_reason: "wait_timeout".into(),
                summary: "wait timed out; the delegated task may still be running".into(),
                ..Default::default()
            });
        }
        let interval = remaining.min(Duration::from_secs(25));
        let url = format!(
            "/local/tasks/{id}/wait?after_seq={seq}&timeout_ms={}",
            interval.as_millis() as u64
        );
        let req_fut = get_json::<TaskEnvelope>(port, &url, interval + Duration::from_secs(2));
        let poll_res = if cancel_on_ctrl_c && !cancel_sent {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    cancel_sent = true;
                    let _ = post_json::<Value>(
                        port,
                        &format!("/local/tasks/{id}/cancel"),
                        &json!({ "abort_inflight": true }),
                        Duration::from_secs(8),
                    )
                    .await;
                    continue;
                }
                res = req_fut => res,
            }
        } else {
            req_fut.await
        };

        let env = match poll_res {
            Ok(env) => env,
            Err(LocalHttpError::Timeout(_) | LocalHttpError::Io(_))
                if remaining > Duration::from_millis(500) =>
            {
                tokio::time::sleep(Duration::from_millis(350)).await;
                continue;
            }
            Err(err) => return Err(classify_http_error(&err, "waiting for delegated task")),
        };
        seq = env.seq;
        if let Some(report) = env.delegate_report {
            return Ok(report);
        }
        if env.task.status.is_terminal() {
            if env.task.managed {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
            let status = env.task.status;
            let mut report = DelegateReport {
                task_id: id.into(),
                status,
                exit_code: exit_code_for_status(status),
                exit_reason: exit_reason_for_status(status).into(),
                ..Default::default()
            };
            if let Some(summary) = env.task.report {
                report.summary = summary.summary;
                report.changed_files = summary.changed_files;
                report.blockers = summary.blockers;
                report.acceptance_passed = summary.acceptance_passed;
                report.acceptance_attempts = env.task.acceptance_attempts;
            }
            return Ok(report);
        }
    }
}

pub async fn run_wait(port: u16, id: &str, timeout: u64, format: OutputFormat) -> i32 {
    match wait_for_task_report(port, id, timeout, false).await {
        Ok(report) => {
            report.emit(format, MAX_COMPACT_REPORT_BYTES - 1);
            report.exit_code
        }
        Err(error) => {
            if format == OutputFormat::Json {
                println!("{}", error.to_error_json());
            } else {
                eprintln!("geminix wait: {}", error.message);
            }
            error.kind.exit_code()
        }
    }
}
