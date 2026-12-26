use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use chrono::{SecondsFormat, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::watch;

use crate::guard::truncate_utf8;
use crate::paths::AppPaths;
use crate::redact::{Redactor, TextKind};
use crate::runtime_state::ManagedTaskRequest;
use crate::sandbox::{SandboxError, SandboxPath};
use crate::write_fence::WriteFence;

const MAX_TASK_HISTORY: usize = 20;
const MAX_RECENT_TOOLS: usize = 16;
const MAX_REPORT_SUMMARY_BYTES: usize = 8 * 1024;
const MAX_PROMPT_BYTES: usize = 64 * 1024;
pub const DEFAULT_ACCEPTANCE_TIMEOUT_SEC: u64 = 180;
pub const MAX_ACCEPTANCE_TIMEOUT_SEC: u64 = 600;
pub const DEFAULT_MAX_ACCEPTANCE_RETRIES: u32 = 3;
pub const MAX_ACCEPTANCE_RETRIES_LIMIT: u32 = 10;

fn default_acceptance_timeout_sec() -> u64 {
    DEFAULT_ACCEPTANCE_TIMEOUT_SEC
}

fn default_max_acceptance_retries() -> u32 {
    DEFAULT_MAX_ACCEPTANCE_RETRIES
}

#[derive(Debug, Error)]
pub enum TaskBusError {
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("task storage must not be a symbolic link: {0}")]
    UnsafeStorage(PathBuf),
    #[error("an active task is already running: {0}")]
    Conflict(String),
    #[error("task not found: {0}")]
    NotFound(String),
    #[error("invalid task request: {0}")]
    InvalidInput(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    #[default]
    Pending,
    Claimed,
    Running,
    AwaitingHuman,
    ToolBudgetPaused,
    Completed,
    Failed,
    NeedsInput,
    CompletedUnreported,
    NeedsHuman,
    Cancelled,
    TimedOut,
    RateLimited,
}

impl TaskStatus {
    pub fn is_terminal(self) -> bool {
        !matches!(
            self,
            Self::Pending
                | Self::Claimed
                | Self::Running
                | Self::AwaitingHuman
                | Self::ToolBudgetPaused
        )
    }

    pub fn is_suspended(self) -> bool {
        matches!(self, Self::AwaitingHuman | Self::ToolBudgetPaused)
    }

    pub fn is_claimable(self) -> bool {
        matches!(self, Self::Pending | Self::Claimed)
    }

    pub fn can_transition_to(self, next: Self) -> bool {
        if self.is_terminal() {
            return false;
        }
        next.is_terminal()
            || matches!(
                next,
                Self::Running | Self::AwaitingHuman | Self::ToolBudgetPaused
            )
            || (self == Self::Pending && next == Self::Claimed)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReportStatus {
    Completed,
    Failed,
    NeedsInput,
}

impl From<ReportStatus> for TaskStatus {
    fn from(value: ReportStatus) -> Self {
        match value {
            ReportStatus::Completed => TaskStatus::Completed,
            ReportStatus::Failed => TaskStatus::Failed,
            ReportStatus::NeedsInput => TaskStatus::NeedsInput,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum TaskTemplate {
    Recon,
    Build,
    Test,
    Review,
}

impl TaskTemplate {
    pub fn is_read_only(self) -> bool {
        matches!(self, Self::Recon | Self::Review)
    }

    pub fn instructions(self) -> &'static str {
        match self {
            Self::Recon => {
                "TEMPLATE [recon]: Strictly read-only (do NOT write files or run mutating commands; avoid Allow prompts). Return exact file_path:line_number references, key symbol signatures, call chains, and risk points."
            }
            Self::Build => {
                "TEMPLATE [build]: Read all relevant files first, then batch edits into minimal (1-2) multi-file safe_patch calls. Stay strictly within directory boundaries; do NOT run git commit/push. Ensure acceptance commands pass before submitting and populate risk_points."
            }
            Self::Test => {
                "TEMPLATE [test]: Focus on test coverage, edge cases, and deterministic tests. Batch test file writes; do NOT weaken assertions or alter unrelated production logic."
            }
            Self::Review => {
                "TEMPLATE [review]: Strictly read-only review using git_diff/batch_read/code_search. Categorize findings as BLOCKER / WARNING / NIT and conclude with APPROVE or CHANGES_REQUESTED."
            }
        }
    }
}

pub(crate) fn result_delimiters(nonce: &str) -> (String, String) {
    (
        format!("[[[GL_RESULT_{nonce}]]]"),
        format!("[[[END_GL_RESULT_{nonce}]]]"),
    )
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AcceptanceCommandResult {
    pub command: String,
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub output_tail: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AcceptanceAttempt {
    pub attempt: u32,
    pub timestamp: String,
    pub passed: bool,
    pub total_duration_ms: u64,
    pub results: Vec<AcceptanceCommandResult>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskReport {
    pub status: ReportStatus,
    pub summary: String,
    #[serde(default)]
    pub changed_files: Vec<String>,
    pub verification: Option<String>,
    #[serde(default)]
    pub blockers: Vec<String>,
    #[serde(default)]
    pub questions: Vec<String>,
    #[serde(default)]
    pub risk_points: Vec<String>,
    #[serde(default)]
    pub acceptance_passed: Option<bool>,
    pub reported_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol_summary: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ReportSubmission {
    pub status: ReportStatus,
    pub summary: String,
    pub changed_files: Vec<String>,
    pub verification: Option<String>,
    pub blockers: Vec<String>,
    pub questions: Vec<String>,
    pub risk_points: Vec<String>,
    pub acceptance_passed: Option<bool>,
    pub symbol_summary: Option<String>,
}

#[derive(Clone, Debug)]
pub struct AcceptanceRecordInput {
    pub total_duration_ms: u64,
    pub results: Vec<AcceptanceCommandResult>,
    pub summary: String,
    pub changed_files: Vec<String>,
    pub verification: Option<String>,
    pub blockers: Vec<String>,
    pub questions: Vec<String>,
    pub risk_points: Vec<String>,
    pub symbol_summary: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskRecord {
    pub task_id: String,
    pub mode: String,
    pub status: TaskStatus,
    pub prompt: String,
    #[serde(default)]
    pub prompt_redactions: usize,
    #[serde(default)]
    pub constraints: Vec<String>,
    #[serde(default)]
    pub acceptance_criteria: Vec<String>,
    #[serde(default)]
    pub acceptance_commands: Vec<String>,
    #[serde(default)]
    pub acceptance_cwd: Option<String>,
    #[serde(default = "default_acceptance_timeout_sec")]
    pub acceptance_timeout_sec: u64,
    #[serde(default = "default_max_acceptance_retries")]
    pub max_acceptance_retries: u32,
    #[serde(default)]
    pub acceptance_attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceptance_pending: Option<u32>,
    #[serde(default)]
    pub acceptance_history: Vec<AcceptanceAttempt>,
    #[serde(default)]
    pub template: Option<TaskTemplate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nonce: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exec_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revocation_reason: Option<String>,
    #[serde(default)]
    pub context_files: Vec<String>,
    #[serde(default)]
    pub allowed_write_globs: Vec<String>,
    #[serde(default)]
    pub forbidden_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation_branch: Option<String>,
    #[serde(default)]
    pub managed: bool,
    pub review_feedback: Option<String>,
    pub base_head: Option<String>,
    #[serde(default)]
    pub batch_id: Option<String>,
    #[serde(default)]
    pub batch_index: Option<usize>,
    pub created_at: String,
    pub claimed_at: Option<String>,
    pub updated_at: String,
    pub completed_at: Option<String>,
    pub report: Option<TaskReport>,
    #[serde(default)]
    pub seq: u64,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubmitTaskRequest {
    pub prompt: String,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub constraints: Vec<String>,
    #[serde(default)]
    pub acceptance_criteria: Vec<String>,
    #[serde(default)]
    pub acceptance_commands: Vec<String>,
    #[serde(default)]
    pub acceptance_cwd: Option<String>,
    #[serde(default)]
    pub acceptance_timeout_sec: Option<u64>,
    #[serde(default)]
    pub max_acceptance_retries: Option<u32>,
    #[serde(default)]
    pub template: Option<TaskTemplate>,
    #[serde(default)]
    pub context_files: Vec<String>,
    #[serde(default)]
    pub allowed_write_globs: Vec<String>,
    #[serde(default)]
    pub forbidden_paths: Vec<String>,
    #[serde(default)]
    pub managed: Option<ManagedTaskRequest>,
    #[serde(default)]
    pub lease_owner: Option<String>,
    #[serde(default)]
    pub workspace_root: Option<PathBuf>,
    #[serde(default)]
    pub review_feedback: Option<String>,
    #[serde(default)]
    pub base_head: Option<String>,
    #[serde(default)]
    pub batch_id: Option<String>,
    #[serde(default)]
    pub batch_index: Option<usize>,
    #[serde(default)]
    pub force: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelTaskRequest {
    #[serde(default)]
    pub abort_inflight: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransitionTaskRequest {
    pub status: TaskStatus,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FinalizeTaskRequest {
    pub status: TaskStatus,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub changed_files: Vec<String>,
    #[serde(default)]
    pub verification: Option<String>,
    #[serde(default)]
    pub blockers: Vec<String>,
    #[serde(default)]
    pub questions: Vec<String>,
    #[serde(default)]
    pub risk_points: Vec<String>,
    #[serde(default)]
    pub abort_inflight: bool,
    #[serde(default)]
    pub approval_card: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolTrace {
    pub tool: String,
    pub ok: bool,
    pub duration_ms: u64,
    pub timestamp: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct McpHeartbeat {
    pub in_flight_calls: usize,
    pub total_calls_for_task: u64,
    #[serde(default)]
    pub has_successful_business_tool: bool,
    pub last_tool_name: Option<String>,
    pub last_activity_at: Option<String>,
    pub recent_tools: Vec<ToolTrace>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskSnapshot {
    pub task: TaskRecord,
    pub mcp_heartbeat: McpHeartbeat,
    pub seq: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct TaskStoreData {
    tasks: Vec<TaskRecord>,
}

struct BusState {
    data: TaskStoreData,
    heartbeats: HashMap<String, McpHeartbeat>,
    unbound_heartbeat: McpHeartbeat,
    revoked_mutation_barrier: Option<(String, TaskStatus)>,
    seq: u64,
}

impl BusState {
    fn prune_heartbeats(&mut self) {
        let tasks = &self.data.tasks;
        self.heartbeats.retain(|id, hb| {
            hb.in_flight_calls > 0 || tasks.iter().any(|task| task.task_id == *id)
        });
    }
}

pub struct AcceptanceGuard<'a> {
    bus: &'a TaskBus,
    task_id: String,
    attempt: u32,
    armed: bool,
}

impl AcceptanceGuard<'_> {
    pub fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for AcceptanceGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.bus
                .clear_pending_acceptance(&self.task_id, self.attempt);
        }
    }
}

pub struct TaskBus {
    sandbox: SandboxPath,
    storage_path: PathBuf,
    state: Mutex<BusState>,
    notify_tx: watch::Sender<u64>,
    redactor: RwLock<Arc<Redactor>>,
}

impl TaskBus {
    pub fn load(root: impl AsRef<Path>) -> Result<Self, TaskBusError> {
        let sandbox = SandboxPath::new(root)?;
        let storage_path = AppPaths::resolve()?.workspace_tasks_path(sandbox.root());
        Self::load_with_sandbox(sandbox, storage_path)
    }

    pub fn load_at(
        root: impl AsRef<Path>,
        storage_path: impl Into<PathBuf>,
    ) -> Result<Self, TaskBusError> {
        let sandbox = SandboxPath::new(root)?;
        Self::load_with_sandbox(sandbox, storage_path.into())
    }

    fn load_with_sandbox(
        sandbox: SandboxPath,
        storage_path: PathBuf,
    ) -> Result<Self, TaskBusError> {
        validate_storage_path(&storage_path)?;
        let mut data = read_store(&storage_path)?.unwrap_or_default();
        let excess = data.tasks.len().saturating_sub(MAX_TASK_HISTORY);
        data.tasks.drain(..excess);
        for task in &mut data.tasks {
            task.acceptance_pending = None;
        }
        let initial_seq = data.tasks.iter().map(|task| task.seq).max().unwrap_or(0);
        let (notify_tx, _) = watch::channel(initial_seq);
        Ok(Self {
            sandbox,
            storage_path,
            state: Mutex::new(BusState {
                data,
                heartbeats: HashMap::new(),
                unbound_heartbeat: McpHeartbeat::default(),
                revoked_mutation_barrier: None,
                seq: initial_seq,
            }),
            notify_tx,
            redactor: RwLock::new(Arc::new(Redactor::default())),
        })
    }

    pub fn storage_path(&self) -> &Path {
        &self.storage_path
    }

    /// Opens the gateway store, using pre-upgrade workspace history on first use.
    pub fn with_global_storage(mut self, path: PathBuf) -> Result<Self, TaskBusError> {
        validate_storage_path(&path)?;
        if let Some(data) = read_store(&path)? {
            let guard = self.state.get_mut().expect("task bus mutex poisoned");
            guard.data = data;
            guard.seq = guard.data.tasks.iter().map(|t| t.seq).max().unwrap_or(0);
            guard.prune_heartbeats();
            self.notify_tx.send_replace(guard.seq);
        }
        self.storage_path = path;
        Ok(self)
    }

    pub fn with_unrestricted(mut self, enabled: bool) -> Self {
        self.sandbox = self.sandbox.clone().with_unrestricted(enabled);
        self
    }

    pub fn with_redactor(self, redactor: Arc<Redactor>) -> Self {
        self.set_redactor(redactor);
        self
    }

    pub fn set_redactor(&self, redactor: Arc<Redactor>) {
        *self.redactor.write().expect("task redaction lock poisoned") = redactor;
    }

    fn redactor(&self) -> Arc<Redactor> {
        self.redactor
            .read()
            .expect("task redaction lock poisoned")
            .clone()
    }

    pub fn active_write_fence(&self) -> Result<WriteFence, TaskBusError> {
        self.write_fence_for_binding(None)
    }

    pub fn write_fence_for_binding(
        &self,
        task_id: Option<&str>,
    ) -> Result<WriteFence, TaskBusError> {
        let guard = self.state.lock().expect("task bus mutex poisoned");
        let task = match task_id {
            Some(id) => guard
                .data
                .tasks
                .iter()
                .rev()
                .find(|task| task.task_id == id && !task.status.is_terminal()),
            None => guard
                .data
                .tasks
                .iter()
                .rev()
                .find(|task| !task.status.is_terminal()),
        };
        match task {
            Some(task) => task_write_fence(&task.allowed_write_globs, &task.forbidden_paths),
            None => Ok(WriteFence::default()),
        }
    }

    pub fn arm_revocation_barrier(&self, task_id: impl Into<String>, status: TaskStatus) {
        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        guard.revoked_mutation_barrier = Some((task_id.into(), status));
    }

    pub(crate) fn validate_call_binding(
        &self,
        task_id: Option<&str>,
        exec_token: Option<&str>,
        allow_idempotent_completed: bool,
    ) -> Result<Option<String>, String> {
        let guard = self.state.lock().expect("task bus mutex poisoned");
        let active = guard
            .data
            .tasks
            .iter()
            .rev()
            .find(|task| !task.status.is_terminal());

        if task_id.is_none() && exec_token.is_none() {
            return Ok(active.map(|task| task.task_id.clone()));
        }

        if allow_idempotent_completed
            && let Some(req_id) = task_id
            && let Some(found) = guard
                .data
                .tasks
                .iter()
                .rev()
                .find(|task| task.task_id == req_id)
            && (found.status == TaskStatus::Completed
                || (found.status == TaskStatus::Failed
                    && found.revoked_at.is_none()
                    && !found.acceptance_history.is_empty()))
        {
            if let Some(token) = exec_token
                && found.exec_token.as_deref() != Some(token)
            {
                return Err("exec_token does not match delegated task".to_owned());
            }
            return Ok(Some(found.task_id.clone()));
        }

        let Some(task) = active else {
            if let Some(req_id) = task_id
                && let Some(found) = guard.data.tasks.iter().rev().find(|t| t.task_id == req_id)
            {
                return Err(format!(
                    "delegated task {req_id} was terminated ({:?})",
                    found.status
                ));
            }
            if let Some((revoked_id, status)) = &guard.revoked_mutation_barrier {
                return Err(format!(
                    "delegated task {revoked_id} was terminated ({status:?})"
                ));
            }
            return Err("no active delegated task matches the provided binding".to_owned());
        };

        if let Some(req_id) = task_id
            && task.task_id != req_id
        {
            if let Some(found) = guard.data.tasks.iter().rev().find(|t| t.task_id == req_id) {
                return Err(format!(
                    "delegated task {req_id} was terminated ({:?})",
                    found.status
                ));
            }
            return Err(format!(
                "delegated task {req_id} is not the active task ({})",
                task.task_id
            ));
        }
        if let Some(token) = exec_token
            && task.exec_token.as_deref() != Some(token)
        {
            return Err("exec_token does not match the active delegated task".to_owned());
        }
        if task.status.is_suspended() {
            return Err(format!(
                "delegated task {} is suspended ({:?})",
                task.task_id, task.status
            ));
        }
        Ok(Some(task.task_id.clone()))
    }

    #[allow(dead_code)]
    pub(crate) fn check_mutation(&self, isolation_branch: Option<&str>) -> Result<(), String> {
        self.check_mutation_for_binding(isolation_branch, None, None)
    }

    pub(crate) fn check_mutation_for_binding(
        &self,
        isolation_branch: Option<&str>,
        task_id: Option<&str>,
        exec_token: Option<&str>,
    ) -> Result<(), String> {
        let guard = self.state.lock().expect("task bus mutex poisoned");
        let active = guard
            .data
            .tasks
            .iter()
            .rev()
            .find(|task| !task.status.is_terminal());

        if task_id.is_some() || exec_token.is_some() {
            let Some(task) = active else {
                if let Some(req_id) = task_id
                    && let Some(found) = guard.data.tasks.iter().rev().find(|t| t.task_id == req_id)
                {
                    return Err(format!(
                        "delegated task {req_id} was terminated ({:?})",
                        found.status
                    ));
                }
                if let Some((revoked_id, status)) = &guard.revoked_mutation_barrier {
                    return Err(format!(
                        "delegated task {revoked_id} was terminated ({status:?})"
                    ));
                }
                return Err("no active delegated task matches the provided binding".to_owned());
            };
            if let Some(req_id) = task_id
                && task.task_id != req_id
            {
                if let Some(found) = guard.data.tasks.iter().rev().find(|t| t.task_id == req_id) {
                    return Err(format!(
                        "delegated task {req_id} was terminated ({:?})",
                        found.status
                    ));
                }
                return Err(format!(
                    "delegated task {req_id} is not the active task ({})",
                    task.task_id
                ));
            }
            if let Some(token) = exec_token
                && task.exec_token.as_deref() != Some(token)
            {
                return Err("exec_token does not match the active delegated task".to_owned());
            }
            if task.status.is_suspended() {
                return Err(format!(
                    "delegated task {} is suspended ({:?})",
                    task.task_id, task.status
                ));
            }
            if task.template.is_some_and(TaskTemplate::is_read_only) {
                return Err(
                    "read-only delegated tasks cannot mutate the workspace or run mutating commands"
                        .to_owned(),
                );
            }
            if let Some(branch) = isolation_branch
                && task.isolation_branch.as_deref() != Some(branch)
            {
                return Err("isolated workspace is awaiting review or cleanup".to_owned());
            }
            return Ok(());
        }

        if let Some(branch) = isolation_branch {
            return match active {
                Some(task)
                    if task.isolation_branch.as_deref() == Some(branch)
                        && !task.status.is_suspended()
                        && !task.template.is_some_and(TaskTemplate::is_read_only) =>
                {
                    Ok(())
                }
                Some(task) if task.status.is_suspended() => Err(format!(
                    "delegated task {} is suspended ({:?})",
                    task.task_id, task.status
                )),
                _ => Err("isolated workspace is awaiting review or cleanup".to_owned()),
            };
        }

        match active {
            Some(task) if task.template.is_some_and(TaskTemplate::is_read_only) => Err(
                "read-only delegated tasks cannot mutate the workspace or run mutating commands"
                    .to_owned(),
            ),
            Some(task) if task.status.is_suspended() => Err(format!(
                "delegated task {} is suspended ({:?})",
                task.task_id, task.status
            )),
            Some(_) => Ok(()),
            None => {
                if let Some((revoked_id, status)) = &guard.revoked_mutation_barrier {
                    return Err(format!(
                        "delegated task {revoked_id} was terminated ({status:?})"
                    ));
                }
                Ok(())
            }
        }
    }

    fn report_summary(&self, text: &str) -> String {
        let (safe, _) = self.redactor().redact_counted(TextKind::Source, text);
        truncate_utf8(&safe, MAX_REPORT_SUMMARY_BYTES, "\n[summary truncated]")
    }

    fn persist(&self, data: &TaskStoreData) -> Result<(), TaskBusError> {
        let redactor = self.redactor();
        let mut safe = data.clone();
        for task in &mut safe.tasks {
            Self::redact_task(&redactor, task);
        }
        persist_store(&self.storage_path, &safe)
    }

    pub fn submit_task(&self, req: SubmitTaskRequest) -> Result<TaskRecord, TaskBusError> {
        self.submit_task_at(req, &self.sandbox, None, None)
    }

    pub fn submit_task_at(
        &self,
        req: SubmitTaskRequest,
        sandbox: &SandboxPath,
        id: Option<String>,
        isolation_branch: Option<String>,
    ) -> Result<TaskRecord, TaskBusError> {
        task_write_fence(&req.allowed_write_globs, &req.forbidden_paths)?;
        if req.template.is_some_and(TaskTemplate::is_read_only)
            && (!req.allowed_write_globs.is_empty() || !req.forbidden_paths.is_empty())
        {
            return Err(TaskBusError::InvalidInput(
                "read-only task templates cannot configure write rules".into(),
            ));
        }
        if req.prompt.trim().is_empty() {
            return Err(TaskBusError::InvalidInput(
                "prompt must not be empty".into(),
            ));
        }
        for cmd in &req.acceptance_commands {
            if cmd.trim().is_empty() || cmd.contains('\0') {
                return Err(TaskBusError::InvalidInput(
                    "acceptance_commands must not be empty or contain NUL".into(),
                ));
            }
        }
        if let Some(ref cwd) = req.acceptance_cwd {
            crate::shell::resolve_cwd_with_sandbox(sandbox, Some(cwd)).map_err(|err| {
                TaskBusError::InvalidInput(format!("invalid acceptance_cwd '{cwd}': {err}"))
            })?;
        }
        let acceptance_timeout_sec = match req.acceptance_timeout_sec {
            Some(0) => {
                return Err(TaskBusError::InvalidInput(
                    "acceptance_timeout_sec must be between 1 and 600".into(),
                ));
            }
            Some(sec) => sec.min(MAX_ACCEPTANCE_TIMEOUT_SEC),
            None => DEFAULT_ACCEPTANCE_TIMEOUT_SEC,
        };
        let max_acceptance_retries = match req.max_acceptance_retries {
            Some(n) if !(1..=MAX_ACCEPTANCE_RETRIES_LIMIT).contains(&n) => {
                return Err(TaskBusError::InvalidInput(format!(
                    "max_acceptance_retries must be between 1 and {MAX_ACCEPTANCE_RETRIES_LIMIT}"
                )));
            }
            Some(n) => n,
            None => DEFAULT_MAX_ACCEPTANCE_RETRIES,
        };
        let mode = match req.mode.as_deref().unwrap_or("new") {
            "new" => "new".to_owned(),
            "continue" => "continue".to_owned(),
            other => {
                return Err(TaskBusError::InvalidInput(format!(
                    "unsupported mode '{other}'; expected 'new' or 'continue'"
                )));
            }
        };

        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        let mut next_data = guard.data.clone();
        let timestamp = now();
        let mut next_seq = guard.seq;

        let mut force_revoked = None;
        if let Some(active) = next_data
            .tasks
            .iter_mut()
            .rev()
            .find(|task| !task.status.is_terminal())
        {
            if !req.force {
                return Err(TaskBusError::Conflict(active.task_id.clone()));
            }
            next_seq = next_seq.saturating_add(1);
            active.status = TaskStatus::Cancelled;
            active.updated_at = timestamp.clone();
            active.completed_at = Some(timestamp.clone());
            active.revoked_at = Some(timestamp.clone());
            active.revocation_reason = Some("superseded by force submit".into());
            active.acceptance_pending = None;
            active.seq = next_seq;
            force_revoked = Some((active.task_id.clone(), TaskStatus::Cancelled));
        }

        next_seq = next_seq.saturating_add(1);
        let (safe_prompt, prompt_redactions) = self
            .redactor()
            .redact_counted(TextKind::Source, &req.prompt);
        let record = TaskRecord {
            task_id: id.unwrap_or_else(generate_task_id),
            mode,
            status: TaskStatus::Pending,
            prompt: truncate_utf8(&safe_prompt, MAX_PROMPT_BYTES, "\n[prompt truncated]"),
            prompt_redactions,
            constraints: req.constraints,
            acceptance_criteria: req.acceptance_criteria,
            acceptance_commands: req.acceptance_commands,
            acceptance_cwd: req.acceptance_cwd,
            acceptance_timeout_sec,
            max_acceptance_retries,
            acceptance_attempts: 0,
            acceptance_pending: None,
            acceptance_history: Vec::new(),
            template: req.template,
            nonce: req
                .template
                .filter(|t| t.is_read_only())
                .map(|_| generate_nonce()),
            exec_token: Some(generate_exec_token()),
            pause_reason: None,
            paused_at: None,
            revoked_at: None,
            revocation_reason: None,
            context_files: req.context_files,
            allowed_write_globs: req.allowed_write_globs,
            forbidden_paths: req.forbidden_paths,
            isolation_branch,
            managed: req.managed.is_some(),
            review_feedback: req.review_feedback,
            base_head: req.base_head,
            batch_id: req.batch_id,
            batch_index: req.batch_index,
            created_at: timestamp.clone(),
            claimed_at: None,
            updated_at: timestamp,
            completed_at: None,
            report: None,
            seq: next_seq,
        };
        next_data.tasks.push(record.clone());
        let mut excess = next_data
            .tasks
            .iter()
            .filter(|task| !task.managed)
            .count()
            .saturating_sub(MAX_TASK_HISTORY);
        next_data.tasks.retain(|task| {
            if !task.managed && excess > 0 {
                excess -= 1;
                false
            } else {
                true
            }
        });

        self.persist(&next_data)?;
        guard.data = next_data;
        guard.seq = next_seq;
        guard
            .heartbeats
            .insert(record.task_id.clone(), McpHeartbeat::default());
        guard.prune_heartbeats();
        if let Some(revoked) = force_revoked {
            guard.revoked_mutation_barrier = Some(revoked);
        }
        if !record.template.is_some_and(TaskTemplate::is_read_only) {
            guard.revoked_mutation_barrier = None;
        }
        let _ = self.notify_tx.send(next_seq);
        Ok(record)
    }
    pub fn claim_pending_task(
        &self,
        task_id: Option<&str>,
    ) -> Result<Option<TaskRecord>, TaskBusError> {
        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        let mut next_data = guard.data.clone();
        let can_claim = |task: &TaskRecord| {
            task.status.is_claimable()
                || (task.claimed_at.is_none() && task.status == TaskStatus::AwaitingHuman)
        };
        let index = match task_id {
            Some(id) => next_data
                .tasks
                .iter()
                .rposition(|task| task.task_id == id && can_claim(task)),
            None => next_data.tasks.iter().rposition(can_claim),
        };
        let Some(index) = index else {
            return Ok(None);
        };
        let task = &mut next_data.tasks[index];
        let pending = task.status == TaskStatus::Pending
            || (task.claimed_at.is_none() && task.status == TaskStatus::AwaitingHuman);
        let needs_nonce =
            task.nonce.is_none() && task.template.is_some_and(TaskTemplate::is_read_only);
        let needs_exec_token = task.exec_token.is_none();
        let dirty = pending || needs_nonce || needs_exec_token;
        let next_seq = guard.seq.saturating_add(1);
        if dirty {
            let timestamp = now();
            if pending {
                task.status = TaskStatus::Claimed;
                task.claimed_at = Some(timestamp.clone());
                task.pause_reason = None;
                task.paused_at = None;
            }
            if needs_nonce {
                task.nonce = Some(generate_nonce());
            }
            if needs_exec_token {
                task.exec_token = Some(generate_exec_token());
            }
            task.updated_at = timestamp;
            task.seq = next_seq;
        }
        let record = task.clone();
        if dirty {
            self.persist(&next_data)?;
            guard.data = next_data;
            guard.seq = next_seq;
            let _ = self.notify_tx.send(next_seq);
        }
        Ok(Some(record))
    }

    pub fn transition_task(
        &self,
        task_id: &str,
        target: TaskStatus,
        reason: Option<String>,
    ) -> Result<TaskRecord, TaskBusError> {
        if !matches!(
            target,
            TaskStatus::Running | TaskStatus::AwaitingHuman | TaskStatus::ToolBudgetPaused
        ) {
            return Err(TaskBusError::InvalidInput(format!(
                "transition target must be running, awaiting_human, or tool_budget_paused, got {target:?}"
            )));
        }
        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        let mut next_data = guard.data.clone();
        let index = next_data
            .tasks
            .iter()
            .rposition(|task| task.task_id == task_id)
            .ok_or_else(|| TaskBusError::NotFound(task_id.to_owned()))?;
        let current = next_data.tasks[index].status;
        if !current.can_transition_to(target) {
            return Err(TaskBusError::Conflict(format!(
                "cannot transition task {task_id} from {current:?} to {target:?}"
            )));
        }
        let timestamp = now();
        let next_seq = guard.seq.saturating_add(1);
        let task = &mut next_data.tasks[index];
        task.status = target;
        task.updated_at = timestamp.clone();
        task.seq = next_seq;
        if target.is_suspended() {
            task.paused_at = Some(timestamp);
            task.pause_reason = reason
                .map(|r| self.redactor().redact(TextKind::Source, &r))
                .filter(|r| !r.trim().is_empty());
        } else {
            task.pause_reason = None;
        }
        let record = task.clone();
        self.persist(&next_data)?;
        guard.data = next_data;
        guard.seq = next_seq;
        let _ = self.notify_tx.send(next_seq);
        Ok(record)
    }

    /// Resume a suspended task (`AwaitingHuman` / `ToolBudgetPaused`) cleanly:
    /// - If it has never been claimed (`claimed_at.is_none()`), restore `Pending`
    ///   so `get_pending_task` can claim it normally.
    /// - Otherwise restore `Running`.
    pub fn resume_task(&self, task_id: &str) -> Result<TaskRecord, TaskBusError> {
        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        let mut next_data = guard.data.clone();
        let index = next_data
            .tasks
            .iter()
            .rposition(|task| task.task_id == task_id)
            .ok_or_else(|| TaskBusError::NotFound(task_id.to_owned()))?;
        let current = next_data.tasks[index].status;
        if current.is_terminal() {
            return Err(TaskBusError::Conflict(format!(
                "cannot resume terminal task {task_id} ({current:?})"
            )));
        }
        let timestamp = now();
        let next_seq = guard.seq.saturating_add(1);
        let task = &mut next_data.tasks[index];
        task.status = if task.claimed_at.is_none() {
            TaskStatus::Pending
        } else {
            TaskStatus::Running
        };
        task.updated_at = timestamp;
        task.seq = next_seq;
        task.pause_reason = None;
        task.paused_at = None;
        let record = task.clone();
        self.persist(&next_data)?;
        guard.data = next_data;
        guard.seq = next_seq;
        let _ = self.notify_tx.send(next_seq);
        Ok(record)
    }

    pub fn report_task_done(
        &self,
        task_id: &str,
        submission: ReportSubmission,
    ) -> Result<TaskRecord, TaskBusError> {
        let ReportSubmission {
            status,
            summary,
            changed_files,
            verification,
            blockers,
            questions,
            risk_points,
            acceptance_passed,
            symbol_summary,
        } = submission;
        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        let mut next_data = guard.data.clone();
        let index = next_data
            .tasks
            .iter()
            .rposition(|task| task.task_id == task_id)
            .ok_or_else(|| TaskBusError::NotFound(task_id.to_owned()))?;
        let target_status: TaskStatus = status.into();
        let current = next_data.tasks[index].status;
        if current == target_status {
            return Ok(next_data.tasks[index].clone());
        }
        if current.is_terminal() {
            return Err(TaskBusError::Conflict(format!(
                "task {task_id} is already finalized with status {current:?}"
            )));
        }
        let timestamp = now();
        let next_seq = guard.seq.saturating_add(1);
        let task = &mut next_data.tasks[index];
        task.status = target_status;
        task.updated_at = timestamp.clone();
        task.completed_at = Some(timestamp.clone());
        task.seq = next_seq;
        task.report = Some(TaskReport {
            status,
            summary: self.report_summary(&summary),
            changed_files,
            verification,
            blockers,
            questions,
            risk_points,
            acceptance_passed,
            symbol_summary,
            reported_at: timestamp,
        });
        let record = task.clone();
        self.persist(&next_data)?;
        guard.data = next_data;
        guard.seq = next_seq;
        if target_status == TaskStatus::Completed {
            guard.revoked_mutation_barrier = None;
        }
        let _ = self.notify_tx.send(next_seq);
        Ok(record)
    }

    pub fn begin_acceptance(
        &self,
        task_id: &str,
        attempt: u32,
    ) -> Result<AcceptanceGuard<'_>, TaskBusError> {
        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        let mut next_data = guard.data.clone();
        let index = next_data
            .tasks
            .iter()
            .rposition(|task| task.task_id == task_id)
            .ok_or_else(|| TaskBusError::NotFound(task_id.to_owned()))?;
        let task = &mut next_data.tasks[index];
        if task.status.is_terminal() {
            return Err(TaskBusError::Conflict(format!(
                "task {task_id} is already finalized with status {:?}",
                task.status
            )));
        }
        if task.status.is_suspended() {
            return Err(TaskBusError::Conflict(format!(
                "task {task_id} is suspended ({:?})",
                task.status
            )));
        }
        if task.revoked_at.is_some() {
            return Err(TaskBusError::Conflict(format!(
                "task {task_id} was revoked"
            )));
        }
        if let Some(pending) = task.acceptance_pending {
            return Err(TaskBusError::Conflict(format!(
                "acceptance attempt {pending} is already running for task {task_id}"
            )));
        }
        let expected = task.acceptance_attempts.saturating_add(1);
        if attempt == 0 || attempt != expected {
            return Err(TaskBusError::InvalidInput(format!(
                "unexpected acceptance_attempt {attempt}; next expected attempt is {expected}"
            )));
        }
        task.acceptance_pending = Some(attempt);
        self.persist(&next_data)?;
        guard.data = next_data;
        Ok(AcceptanceGuard {
            bus: self,
            task_id: task_id.to_owned(),
            attempt,
            armed: true,
        })
    }

    fn clear_pending_acceptance(&self, task_id: &str, attempt: u32) {
        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        let mut next_data = guard.data.clone();
        let Some(task) = next_data
            .tasks
            .iter_mut()
            .rev()
            .find(|task| task.task_id == task_id)
        else {
            return;
        };
        if task.acceptance_pending != Some(attempt) {
            return;
        }
        task.acceptance_pending = None;
        if let Err(err) = self.persist(&next_data) {
            tracing::warn!(task_id, attempt, error = %err, "failed to clear pending acceptance state");
        }
        guard.data = next_data;
    }

    pub fn record_acceptance_pass_and_complete(
        &self,
        task_id: &str,
        input: AcceptanceRecordInput,
    ) -> Result<TaskRecord, TaskBusError> {
        let AcceptanceRecordInput {
            total_duration_ms,
            results,
            summary,
            changed_files,
            verification,
            blockers,
            questions,
            risk_points,
            symbol_summary,
        } = input;
        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        let mut next_data = guard.data.clone();
        let index = next_data
            .tasks
            .iter()
            .rposition(|task| task.task_id == task_id)
            .ok_or_else(|| TaskBusError::NotFound(task_id.to_owned()))?;
        let current = next_data.tasks[index].status;
        if current == TaskStatus::Completed {
            return Ok(next_data.tasks[index].clone());
        }
        if current.is_terminal() {
            return Err(TaskBusError::Conflict(format!(
                "task {task_id} is already finalized with status {current:?}"
            )));
        }
        let timestamp = now();
        let next_seq = guard.seq.saturating_add(1);
        let task = &mut next_data.tasks[index];
        task.acceptance_pending = None;
        task.acceptance_attempts = task.acceptance_attempts.saturating_add(1);
        task.acceptance_history.push(AcceptanceAttempt {
            attempt: task.acceptance_attempts,
            timestamp: timestamp.clone(),
            passed: true,
            total_duration_ms,
            results,
        });
        task.status = TaskStatus::Completed;
        task.updated_at = timestamp.clone();
        task.completed_at = Some(timestamp.clone());
        task.seq = next_seq;
        task.report = Some(TaskReport {
            status: ReportStatus::Completed,
            summary: self.report_summary(&summary),
            changed_files,
            verification,
            blockers,
            questions,
            risk_points,
            acceptance_passed: Some(true),
            symbol_summary,
            reported_at: timestamp,
        });
        let record = task.clone();
        self.persist(&next_data)?;
        guard.data = next_data;
        guard.seq = next_seq;
        guard.revoked_mutation_barrier = None;
        let _ = self.notify_tx.send(next_seq);
        Ok(record)
    }

    pub fn record_acceptance_failure(
        &self,
        task_id: &str,
        input: AcceptanceRecordInput,
    ) -> Result<(TaskRecord, bool, u32), TaskBusError> {
        let AcceptanceRecordInput {
            total_duration_ms,
            results,
            summary,
            changed_files,
            verification,
            mut blockers,
            questions,
            risk_points,
            symbol_summary,
        } = input;
        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        let mut next_data = guard.data.clone();
        let index = next_data
            .tasks
            .iter()
            .rposition(|task| task.task_id == task_id)
            .ok_or_else(|| TaskBusError::NotFound(task_id.to_owned()))?;
        let current = next_data.tasks[index].status;
        if current.is_terminal() {
            return Err(TaskBusError::Conflict(format!(
                "task {task_id} is already finalized with status {current:?}"
            )));
        }
        let timestamp = now();
        let next_seq = guard.seq.saturating_add(1);
        let task = &mut next_data.tasks[index];
        task.acceptance_pending = None;
        task.acceptance_attempts = task.acceptance_attempts.saturating_add(1);
        let attempt_num = task.acceptance_attempts;
        let exhausted = attempt_num >= task.max_acceptance_retries;
        let failed_summary: Vec<String> = results
            .iter()
            .filter(|r| !r.passed)
            .map(|r| {
                if r.timed_out {
                    format!("{} (timed out after {}ms)", r.command, r.duration_ms)
                } else {
                    format!("{} (exit={:?})", r.command, r.exit_code)
                }
            })
            .collect();
        task.acceptance_history.push(AcceptanceAttempt {
            attempt: attempt_num,
            timestamp: timestamp.clone(),
            passed: false,
            total_duration_ms,
            results,
        });
        task.updated_at = timestamp.clone();
        task.seq = next_seq;
        if exhausted {
            task.status = TaskStatus::Failed;
            task.completed_at = Some(timestamp.clone());
            blockers.push(format!(
                "Acceptance gate failed {attempt_num}/{} times: {}",
                task.max_acceptance_retries,
                failed_summary.join("; ")
            ));
            task.report = Some(TaskReport {
                status: ReportStatus::Failed,
                summary: self.report_summary(&summary),
                changed_files,
                verification,
                blockers,
                questions,
                risk_points,
                acceptance_passed: Some(false),
                symbol_summary,
                reported_at: timestamp,
            });
        } else if task.status != TaskStatus::Running {
            task.status = TaskStatus::Running;
        }
        let record = task.clone();
        self.persist(&next_data)?;
        guard.data = next_data;
        guard.seq = next_seq;
        let _ = self.notify_tx.send(next_seq);
        Ok((record, exhausted, attempt_num))
    }

    pub fn cancel_task(&self, task_id: &str) -> Result<TaskRecord, TaskBusError> {
        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        let mut next_data = guard.data.clone();
        let index = next_data
            .tasks
            .iter()
            .rposition(|task| task.task_id == task_id)
            .ok_or_else(|| TaskBusError::NotFound(task_id.to_owned()))?;
        let previous = next_data.tasks[index].status;
        if previous.is_terminal() {
            return Ok(next_data.tasks[index].clone());
        }
        let timestamp = now();
        let next_seq = guard.seq.saturating_add(1);
        let task = &mut next_data.tasks[index];
        task.status = TaskStatus::Cancelled;
        task.acceptance_pending = None;
        task.updated_at = timestamp.clone();
        task.completed_at = Some(timestamp.clone());
        task.revoked_at = Some(timestamp);
        task.revocation_reason = Some("cancelled".into());
        task.seq = next_seq;
        let record = task.clone();
        self.persist(&next_data)?;
        guard.data = next_data;
        guard.seq = next_seq;
        if previous != TaskStatus::Pending {
            guard.revoked_mutation_barrier = Some((record.task_id.clone(), TaskStatus::Cancelled));
        }
        let _ = self.notify_tx.send(next_seq);
        Ok(record)
    }

    pub fn finalize_task(
        &self,
        task_id: &str,
        req: FinalizeTaskRequest,
    ) -> Result<TaskRecord, TaskBusError> {
        if !req.status.is_terminal() {
            return Err(TaskBusError::InvalidInput(format!(
                "finalize status must be terminal, got {:?}",
                req.status
            )));
        }
        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        let mut next_data = guard.data.clone();
        let index = next_data
            .tasks
            .iter()
            .rposition(|task| task.task_id == task_id)
            .ok_or_else(|| TaskBusError::NotFound(task_id.to_owned()))?;
        let current = next_data.tasks[index].status;
        if current.is_terminal() {
            return Ok(next_data.tasks[index].clone());
        }
        let timestamp = now();
        let next_seq = guard.seq.saturating_add(1);
        let revokes = is_revocation_status(req.status);
        let task = &mut next_data.tasks[index];
        task.status = req.status;
        task.acceptance_pending = None;
        task.updated_at = timestamp.clone();
        task.completed_at = Some(timestamp.clone());
        if revokes {
            task.revoked_at = Some(timestamp.clone());
            task.revocation_reason = req
                .summary
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| Some(format!("finalized as {:?}", req.status)));
        }
        task.seq = next_seq;
        if req.summary.is_some()
            || !req.changed_files.is_empty()
            || req.verification.is_some()
            || !req.blockers.is_empty()
            || !req.questions.is_empty()
        {
            let report_status = match req.status {
                TaskStatus::Completed | TaskStatus::CompletedUnreported => ReportStatus::Completed,
                TaskStatus::NeedsInput => ReportStatus::NeedsInput,
                _ => ReportStatus::Failed,
            };
            task.report = Some(TaskReport {
                status: report_status,
                summary: self.report_summary(req.summary.as_deref().unwrap_or("")),
                changed_files: req.changed_files,
                verification: req.verification,
                blockers: req.blockers,
                questions: req.questions,
                risk_points: req.risk_points,
                acceptance_passed: None,
                symbol_summary: None,
                reported_at: timestamp,
            });
        }
        let record = task.clone();
        self.persist(&next_data)?;
        guard.data = next_data;
        guard.seq = next_seq;
        if revokes {
            guard.revoked_mutation_barrier = Some((record.task_id.clone(), req.status));
        } else if req.status == TaskStatus::Completed {
            guard.revoked_mutation_barrier = None;
        }
        let _ = self.notify_tx.send(next_seq);
        Ok(record)
    }

    pub fn get_task(&self, task_id: &str) -> Result<TaskSnapshot, TaskBusError> {
        let guard = self.state.lock().expect("task bus mutex poisoned");
        let task = guard
            .data
            .tasks
            .iter()
            .rev()
            .find(|task| task.task_id == task_id)
            .cloned()
            .ok_or_else(|| TaskBusError::NotFound(task_id.to_owned()))?;
        let mcp_heartbeat = guard.heartbeats.get(task_id).cloned().unwrap_or_default();
        Ok(TaskSnapshot {
            task,
            mcp_heartbeat,
            seq: guard.seq,
        })
    }

    pub fn latest_task(&self) -> Option<TaskSnapshot> {
        let guard = self.state.lock().expect("task bus mutex poisoned");
        let task = guard.data.tasks.last().cloned()?;
        let mcp_heartbeat = guard
            .heartbeats
            .get(&task.task_id)
            .cloned()
            .unwrap_or_default();
        Some(TaskSnapshot {
            task,
            mcp_heartbeat,
            seq: guard.seq,
        })
    }

    pub fn public_snapshot(&self, mut snapshot: TaskSnapshot) -> TaskSnapshot {
        Self::redact_task(&self.redactor(), &mut snapshot.task);
        snapshot.task.exec_token = None;
        snapshot
    }

    fn redact_task(redactor: &Redactor, task: &mut TaskRecord) {
        task.prompt = redactor.redact(TextKind::Source, &task.prompt);
        redactor.redact_list(TextKind::Source, &mut task.constraints);
        redactor.redact_list(TextKind::Source, &mut task.acceptance_criteria);
        redactor.redact_list(TextKind::Output, &mut task.acceptance_commands);
        redactor.redact_list(TextKind::Source, &mut task.context_files);
        if let Some(feedback) = &mut task.review_feedback {
            *feedback = redactor.redact(TextKind::Source, feedback);
        }
        if let Some(reason) = &mut task.pause_reason {
            *reason = redactor.redact(TextKind::Source, reason);
        }
        if let Some(reason) = &mut task.revocation_reason {
            *reason = redactor.redact(TextKind::Source, reason);
        }
        if let Some(report) = &mut task.report {
            report.summary = redactor.redact(TextKind::Source, &report.summary);
            redactor.redact_list(TextKind::Source, &mut report.changed_files);
            redactor.redact_list(TextKind::Source, &mut report.blockers);
            redactor.redact_list(TextKind::Source, &mut report.questions);
            redactor.redact_list(TextKind::Source, &mut report.risk_points);
            if let Some(value) = &mut report.verification {
                *value = redactor.redact(TextKind::Output, value);
            }
            if let Some(value) = &mut report.symbol_summary {
                *value = redactor.redact(TextKind::Source, value);
            }
        }
        for attempt in &mut task.acceptance_history {
            for result in &mut attempt.results {
                let kind = crate::redact::text_kind_for_command(&result.command);
                result.command = redactor.redact(kind, &result.command);
                result.output_tail = redactor.redact(kind, &result.output_tail);
            }
        }
    }

    pub async fn wait_for_change(
        &self,
        task_id: &str,
        after_seq: u64,
        timeout: Duration,
    ) -> Result<TaskSnapshot, TaskBusError> {
        let mut rx = self.notify_tx.subscribe();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let snapshot = self.get_task(task_id)?;
            if snapshot.task.status.is_terminal() || snapshot.seq > after_seq {
                return Ok(snapshot);
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Ok(snapshot);
            }
            match tokio::time::timeout(remaining, rx.changed()).await {
                Ok(Ok(())) => continue,
                Ok(Err(_)) | Err(_) => return self.get_task(task_id),
            }
        }
    }

    pub fn on_tool_start(&self, tool_name: &str, task_id: Option<String>) {
        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        let timestamp = now();
        let mut should_notify = false;
        let known_task_index = task_id
            .as_deref()
            .and_then(|id| guard.data.tasks.iter().rposition(|task| task.task_id == id));
        let bound_id =
            task_id.filter(|id| known_task_index.is_some() || guard.heartbeats.contains_key(id));
        if let Some(id) = bound_id {
            let hb = guard.heartbeats.entry(id).or_default();
            hb.in_flight_calls = hb.in_flight_calls.saturating_add(1);
            hb.total_calls_for_task = hb.total_calls_for_task.saturating_add(1);
            hb.last_tool_name = Some(tool_name.to_owned());
            hb.last_activity_at = Some(timestamp.clone());
            if let Some(index) = known_task_index
                && guard.data.tasks[index].status == TaskStatus::Claimed
                && tool_name != "get_pending_task"
                && tool_name != "report_task_done"
            {
                let next_seq = guard.seq.saturating_add(1);
                let active = &mut guard.data.tasks[index];
                active.status = TaskStatus::Running;
                active.updated_at = timestamp;
                active.seq = next_seq;
                guard.seq = next_seq;
                // Avoid sync fsync under std::sync::Mutex on Tokio async worker threads.
                should_notify = true;
            }
        } else {
            guard.unbound_heartbeat.in_flight_calls =
                guard.unbound_heartbeat.in_flight_calls.saturating_add(1);
            guard.unbound_heartbeat.total_calls_for_task = guard
                .unbound_heartbeat
                .total_calls_for_task
                .saturating_add(1);
            guard.unbound_heartbeat.last_tool_name = Some(tool_name.to_owned());
            guard.unbound_heartbeat.last_activity_at = Some(timestamp);
        }
        if should_notify {
            let _ = self.notify_tx.send(guard.seq);
        }
    }

    pub fn on_tool_finish(
        &self,
        tool_name: &str,
        task_id: Option<String>,
        ok: bool,
        duration_ms: u64,
    ) {
        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        let timestamp = now();
        let trace = ToolTrace {
            tool: tool_name.to_owned(),
            ok,
            duration_ms,
            timestamp: timestamp.clone(),
        };
        let is_business_success = ok && tool_name != "get_pending_task";
        let mut prune = false;
        if let Some(id) = task_id.as_deref()
            && let Some(hb) = guard.heartbeats.get_mut(id)
        {
            hb.in_flight_calls = hb.in_flight_calls.saturating_sub(1);
            if is_business_success {
                hb.has_successful_business_tool = true;
            }
            hb.last_tool_name = Some(tool_name.to_owned());
            hb.last_activity_at = Some(timestamp);
            hb.recent_tools.push(trace);
            let excess = hb.recent_tools.len().saturating_sub(MAX_RECENT_TOOLS);
            hb.recent_tools.drain(..excess);
            prune = hb.in_flight_calls == 0;
        } else {
            guard.unbound_heartbeat.in_flight_calls =
                guard.unbound_heartbeat.in_flight_calls.saturating_sub(1);
            if is_business_success {
                guard.unbound_heartbeat.has_successful_business_tool = true;
            }
            guard.unbound_heartbeat.last_tool_name = Some(tool_name.to_owned());
            guard.unbound_heartbeat.last_activity_at = Some(timestamp);
            guard.unbound_heartbeat.recent_tools.push(trace);
            let excess = guard
                .unbound_heartbeat
                .recent_tools
                .len()
                .saturating_sub(MAX_RECENT_TOOLS);
            guard.unbound_heartbeat.recent_tools.drain(..excess);
        }
        if prune {
            guard.prune_heartbeats();
        }
        let next_seq = guard.seq.saturating_add(1);
        guard.seq = next_seq;
        let _ = self.notify_tx.send(next_seq);
    }

    pub fn active_task_id(&self) -> Option<String> {
        let guard = self.state.lock().expect("task bus mutex poisoned");
        guard
            .data
            .tasks
            .iter()
            .rev()
            .find(|task| !task.status.is_terminal())
            .map(|task| task.task_id.clone())
    }

    pub fn in_flight_calls(&self) -> usize {
        let guard = self.state.lock().expect("task bus mutex poisoned");
        let bound: usize = guard.heartbeats.values().map(|hb| hb.in_flight_calls).sum();
        bound.saturating_add(guard.unbound_heartbeat.in_flight_calls)
    }
}

fn is_revocation_status(status: TaskStatus) -> bool {
    matches!(
        status,
        TaskStatus::Cancelled
            | TaskStatus::TimedOut
            | TaskStatus::NeedsHuman
            | TaskStatus::Failed
            | TaskStatus::RateLimited
    )
}
fn task_write_fence(allowed: &[String], forbidden: &[String]) -> Result<WriteFence, TaskBusError> {
    WriteFence::new(allowed.iter().cloned(), forbidden.iter().cloned())
        .map_err(|error| TaskBusError::InvalidInput(error.to_string()))
}

fn validate_storage_path(path: &Path) -> Result<(), TaskBusError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        match fs::symlink_metadata(parent) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => return Err(TaskBusError::UnsafeStorage(parent.to_path_buf())),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => Ok(()),
        Ok(_) => Err(TaskBusError::UnsafeStorage(path.to_path_buf())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn read_store(path: &Path) -> Result<Option<TaskStoreData>, TaskBusError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => {
            Ok(Some(serde_json::from_slice(&fs::read(path)?)?))
        }
        Ok(_) => Err(TaskBusError::UnsafeStorage(path.to_path_buf())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn persist_store(path: &Path, data: &TaskStoreData) -> Result<(), TaskBusError> {
    validate_storage_path(path)?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| TaskBusError::UnsafeStorage(path.to_path_buf()))?;
    fs::create_dir_all(parent)?;
    validate_storage_path(path)?;
    crate::runtime_state::write_json(path, data)?;
    Ok(())
}

fn generate_task_id() -> String {
    let mut bytes = [0u8; 3];
    rand::fill(&mut bytes);
    format!(
        "task_{}_{:02x}{:02x}{:02x}",
        Utc::now().format("%Y%m%d_%H%M%S"),
        bytes[0],
        bytes[1],
        bytes[2]
    )
}

fn generate_nonce() -> String {
    let mut bytes = [0u8; 8];
    rand::fill(&mut bytes);
    format!("{:016x}", u64::from_be_bytes(bytes))
}

fn generate_exec_token() -> String {
    let mut bytes = [0u8; 16];
    rand::fill(&mut bytes);
    format!("{:032x}", u128::from_be_bytes(bytes))
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tempfile::tempdir;

    fn sample_req(prompt: &str, force: bool) -> SubmitTaskRequest {
        SubmitTaskRequest {
            prompt: prompt.into(),
            mode: None,
            constraints: vec!["no unwrap".into()],
            acceptance_criteria: vec!["cargo test passes".into()],
            acceptance_commands: vec![],
            acceptance_cwd: None,
            acceptance_timeout_sec: None,
            max_acceptance_retries: None,
            template: None,
            context_files: vec!["src/main.rs".into()],
            allowed_write_globs: vec![],
            forbidden_paths: vec![],
            managed: None,
            lease_owner: None,
            workspace_root: None,
            review_feedback: None,
            base_head: Some("abc1234".into()),
            batch_id: None,
            batch_index: None,
            force,
        }
    }

    #[test]
    fn read_only_result_nonce_is_unique_and_survives_claim_and_reload() {
        let temp = tempdir().unwrap();
        let state = tempdir().unwrap();
        let store = state.path().join("tasks.json");
        let bus = TaskBus::load_at(temp.path(), &store).unwrap();
        assert_eq!(bus.storage_path(), store.as_path());
        let mut recon = sample_req("Recon", false);
        recon.template = Some(TaskTemplate::Recon);
        let first = bus.submit_task(recon).unwrap();
        assert!(!temp.path().join(".mcp-trash").exists());
        let nonce = first.nonce.as_deref().unwrap();
        assert_eq!(nonce.len(), 16);
        assert!(nonce.bytes().all(|b| b.is_ascii_hexdigit()));
        let claimed = bus
            .claim_pending_task(Some(&first.task_id))
            .unwrap()
            .unwrap();
        assert_eq!(claimed.nonce, first.nonce);
        let reloaded = TaskBus::load_at(temp.path(), &store).unwrap();
        let reclaimed = reloaded
            .claim_pending_task(Some(&first.task_id))
            .unwrap()
            .unwrap();
        assert_eq!(reclaimed.nonce, first.nonce);

        let mut review = sample_req("Review", true);
        review.template = Some(TaskTemplate::Review);
        let second = reloaded.submit_task(review).unwrap().nonce.unwrap();
        assert_eq!(second.len(), 16);
        assert_ne!(second, nonce);

        let mut build = sample_req("Build", true);
        build.template = Some(TaskTemplate::Build);
        assert!(reloaded.submit_task(build).unwrap().nonce.is_none());
    }

    #[test]
    fn readonly_templates_block_mutation_until_terminal() {
        let temp = tempdir().unwrap();
        let state = tempdir().unwrap();
        let bus = TaskBus::load_at(temp.path(), state.path().join("tasks.json")).unwrap();
        for template in [TaskTemplate::Recon, TaskTemplate::Review] {
            let mut request = sample_req("Read-only task", false);
            request.template = Some(template);
            let task = bus.submit_task(request).unwrap();
            assert_eq!(
                bus.check_mutation(None),
                Err(
                    "read-only delegated tasks cannot mutate the workspace or run mutating commands"
                        .to_owned()
                )
            );
            bus.claim_pending_task(Some(&task.task_id)).unwrap();
            assert!(bus.check_mutation(None).is_err());
            bus.finalize_task(
                &task.task_id,
                FinalizeTaskRequest {
                    status: TaskStatus::Completed,
                    summary: None,
                    changed_files: vec![],
                    verification: None,
                    blockers: vec![],
                    questions: vec![],
                    risk_points: vec![],
                    abort_inflight: false,
                    approval_card: false,
                },
            )
            .unwrap();
            assert_eq!(bus.check_mutation(None), Ok(()));
        }
        assert_eq!(bus.check_mutation(None), Ok(()));
    }

    #[test]
    fn readonly_templates_reject_write_fence_configuration() {
        let temp = tempdir().unwrap();
        let state = tempdir().unwrap();
        let bus = TaskBus::load_at(temp.path(), state.path().join("tasks.json")).unwrap();
        for template in [TaskTemplate::Recon, TaskTemplate::Review] {
            let mut allowed = sample_req("Read-only task", false);
            allowed.template = Some(template);
            allowed.allowed_write_globs.push("src/**".into());
            assert!(matches!(
                bus.submit_task(allowed),
                Err(TaskBusError::InvalidInput(_))
            ));

            let mut forbidden = sample_req("Read-only task", false);
            forbidden.template = Some(template);
            forbidden.forbidden_paths.push("secrets/**".into());
            assert!(matches!(
                bus.submit_task(forbidden),
                Err(TaskBusError::InvalidInput(_))
            ));
        }
        let mut allowed_acceptance = sample_req("Read-only task", false);
        allowed_acceptance.template = Some(TaskTemplate::Recon);
        allowed_acceptance
            .acceptance_commands
            .push("cargo test".into());
        assert!(bus.submit_task(allowed_acceptance).is_ok());
    }

    #[test]
    fn completed_task_is_not_overridden_by_approval_card_finalize() {
        let temp = tempdir().unwrap();
        let state = tempdir().unwrap();
        let bus = TaskBus::load_at(temp.path(), state.path().join("tasks.json")).unwrap();
        let id = bus.submit_task(sample_req("Build", false)).unwrap().task_id;
        let completed = bus
            .record_acceptance_pass_and_complete(
                &id,
                AcceptanceRecordInput {
                    total_duration_ms: 12,
                    results: vec![AcceptanceCommandResult {
                        command: "preset:cargo_check".into(),
                        passed: true,
                        exit_code: Some(0),
                        timed_out: false,
                        duration_ms: 12,
                        output_tail: "ok".into(),
                    }],
                    summary: "Built cleanly".into(),
                    changed_files: vec!["src/lib.rs".into()],
                    verification: Some("cargo check".into()),
                    blockers: vec![],
                    questions: vec![],
                    risk_points: vec![],
                    symbol_summary: None,
                },
            )
            .unwrap();
        assert_eq!(completed.status, TaskStatus::Completed);
        assert_eq!(
            completed.report.as_ref().and_then(|r| r.acceptance_passed),
            Some(true)
        );

        for request in [
            r#"{"status":"needs_human","approval_card":true,"summary":"Allow/Deny card"}"#,
            r#"{"status":"needs_human"}"#,
            r#"{"status":"cancelled"}"#,
            r#"{"status":"timed_out"}"#,
        ] {
            let finalized = bus
                .finalize_task(&id, serde_json::from_str(request).unwrap())
                .unwrap();
            assert_eq!(finalized.status, TaskStatus::Completed);
            assert_eq!(
                finalized.report.as_ref().and_then(|r| r.acceptance_passed),
                Some(true)
            );
        }
        assert!(bus.active_task_id().is_none());
    }

    #[tokio::test]
    async fn submit_claim_report_wakes_waiter_immediately() {
        let temp = tempdir().unwrap();
        let state = tempdir().unwrap();
        let bus = Arc::new(TaskBus::load_at(temp.path(), state.path().join("tasks.json")).unwrap());
        let created = bus
            .submit_task(sample_req("Implement feature", false))
            .unwrap();
        assert_eq!(created.status, TaskStatus::Pending);
        assert_eq!(
            bus.active_task_id().as_deref(),
            Some(created.task_id.as_str())
        );

        let claimed = bus
            .claim_pending_task(Some(&created.task_id))
            .unwrap()
            .unwrap();
        assert_eq!(claimed.status, TaskStatus::Claimed);
        assert!(claimed.claimed_at.is_some());

        let waiter_bus = bus.clone();
        let task_id = created.task_id.clone();
        let seq = claimed.seq;
        let waiter = tokio::spawn(async move {
            waiter_bus
                .wait_for_change(&task_id, seq, Duration::from_secs(5))
                .await
        });

        tokio::time::sleep(Duration::from_millis(20)).await;
        let started = tokio::time::Instant::now();
        bus.report_task_done(
            &created.task_id,
            ReportSubmission {
                status: ReportStatus::Completed,
                summary: "All done".into(),
                changed_files: vec!["src/lib.rs".into()],
                verification: Some("cargo check ok".into()),
                blockers: vec![],
                questions: vec![],
                risk_points: vec![],
                acceptance_passed: None,
                symbol_summary: None,
            },
        )
        .unwrap();

        let snap = waiter.await.unwrap().unwrap();
        assert!(started.elapsed() < Duration::from_millis(200));
        assert_eq!(snap.task.status, TaskStatus::Completed);
        assert_eq!(snap.task.report.unwrap().summary, "All done");
    }

    #[test]
    fn conflict_and_force_override_work() {
        let temp = tempdir().unwrap();
        let state = tempdir().unwrap();
        let bus = TaskBus::load_at(temp.path(), state.path().join("tasks.json")).unwrap();
        let first = bus.submit_task(sample_req("First", false)).unwrap();
        let err = bus.submit_task(sample_req("Second", false)).unwrap_err();
        assert!(matches!(err, TaskBusError::Conflict(id) if id == first.task_id));

        let second = bus.submit_task(sample_req("Second", true)).unwrap();
        assert_ne!(second.task_id, first.task_id);
        let old = bus.get_task(&first.task_id).unwrap();
        assert_eq!(old.task.status, TaskStatus::Cancelled);
        assert_eq!(
            bus.active_task_id().as_deref(),
            Some(second.task_id.as_str())
        );
    }

    #[test]
    fn corrupt_tasks_json_fails_closed() {
        let temp = tempdir().unwrap();
        let state = tempdir().unwrap();
        let store = state.path().join("tasks.json");
        fs::write(&store, "{not-valid-json").unwrap();
        assert!(TaskBus::load_at(temp.path(), &store).is_err());
        assert_eq!(fs::read_to_string(&store).unwrap(), "{not-valid-json");
    }

    #[test]
    fn heartbeat_tracks_inflight_and_promotes_claimed_to_running() {
        let temp = tempdir().unwrap();
        let state = tempdir().unwrap();
        let bus = TaskBus::load_at(temp.path(), state.path().join("tasks.json")).unwrap();
        let task = bus.submit_task(sample_req("Analyze", false)).unwrap();
        bus.claim_pending_task(None).unwrap();
        bus.on_tool_start("code_search", Some(task.task_id.clone()));
        assert_eq!(bus.in_flight_calls(), 1);
        let snap = bus.get_task(&task.task_id).unwrap();
        assert_eq!(snap.task.status, TaskStatus::Running);
        assert_eq!(snap.mcp_heartbeat.total_calls_for_task, 1);
        bus.on_tool_finish("code_search", Some(task.task_id.clone()), true, 42);
        assert_eq!(bus.in_flight_calls(), 0);
        let snap = bus.get_task(&task.task_id).unwrap();
        assert_eq!(snap.mcp_heartbeat.recent_tools.len(), 1);
        assert_eq!(snap.mcp_heartbeat.recent_tools[0].tool, "code_search");
    }

    #[test]
    fn suspended_states_transition_rules_and_mutation_blocking() {
        assert!(!TaskStatus::AwaitingHuman.is_terminal());
        assert!(!TaskStatus::ToolBudgetPaused.is_terminal());
        assert!(TaskStatus::AwaitingHuman.is_suspended());
        assert!(TaskStatus::ToolBudgetPaused.is_suspended());
        assert!(!TaskStatus::Running.is_suspended());
        assert!(TaskStatus::Pending.is_claimable());
        assert!(TaskStatus::Claimed.is_claimable());
        assert!(!TaskStatus::Running.is_claimable());
        assert!(!TaskStatus::AwaitingHuman.is_claimable());
        assert!(!TaskStatus::ToolBudgetPaused.is_claimable());
        assert!(TaskStatus::Pending.can_transition_to(TaskStatus::Claimed));
        assert!(!TaskStatus::Running.can_transition_to(TaskStatus::Claimed));
        assert!(TaskStatus::Running.can_transition_to(TaskStatus::AwaitingHuman));
        assert!(TaskStatus::AwaitingHuman.can_transition_to(TaskStatus::Running));
        assert!(TaskStatus::Running.can_transition_to(TaskStatus::ToolBudgetPaused));
        assert!(!TaskStatus::Completed.can_transition_to(TaskStatus::NeedsHuman));
        assert!(!TaskStatus::Cancelled.can_transition_to(TaskStatus::Running));

        let temp = tempdir().unwrap();
        let state = tempdir().unwrap();
        let bus = TaskBus::load_at(temp.path(), state.path().join("tasks.json")).unwrap();
        let task = bus.submit_task(sample_req("Build", false)).unwrap();
        let claimed = bus
            .claim_pending_task(Some(&task.task_id))
            .unwrap()
            .unwrap();
        assert!(claimed.exec_token.is_some());

        let paused = bus
            .transition_task(
                &task.task_id,
                TaskStatus::AwaitingHuman,
                Some("Allow/Deny confirmation card".into()),
            )
            .unwrap();
        assert_eq!(paused.status, TaskStatus::AwaitingHuman);
        assert!(paused.paused_at.is_some());
        assert_eq!(
            paused.pause_reason.as_deref(),
            Some("Allow/Deny confirmation card")
        );
        assert_eq!(bus.active_task_id().as_deref(), Some(task.task_id.as_str()));
        assert!(
            bus.claim_pending_task(Some(&task.task_id))
                .unwrap()
                .is_none()
        );
        assert!(bus.check_mutation(None).is_err());

        let resumed = bus
            .transition_task(&task.task_id, TaskStatus::Running, None)
            .unwrap();
        assert_eq!(resumed.status, TaskStatus::Running);
        assert!(resumed.pause_reason.is_none());
        assert!(bus.check_mutation(None).is_ok());

        let budget_paused = bus
            .transition_task(
                &task.task_id,
                TaskStatus::ToolBudgetPaused,
                Some("tool budget reached".into()),
            )
            .unwrap();
        assert_eq!(budget_paused.status, TaskStatus::ToolBudgetPaused);
        assert!(bus.check_mutation(None).is_err());

        assert!(matches!(
            bus.transition_task(&task.task_id, TaskStatus::Completed, None),
            Err(TaskBusError::InvalidInput(_))
        ));

        bus.cancel_task(&task.task_id).unwrap();
        assert!(matches!(
            bus.transition_task(&task.task_id, TaskStatus::Running, None),
            Err(TaskBusError::Conflict(_))
        ));
    }

    #[test]
    fn resume_task_restores_pending_before_claim_and_running_after_claim() {
        let temp = tempdir().unwrap();
        let state = tempdir().unwrap();
        let bus = TaskBus::load_at(temp.path(), state.path().join("tasks.json")).unwrap();

        let pre = bus.submit_task(sample_req("pre-claim", false)).unwrap();
        bus.transition_task(&pre.task_id, TaskStatus::AwaitingHuman, Some("card".into()))
            .unwrap();
        let resumed_pre = bus.resume_task(&pre.task_id).unwrap();
        assert_eq!(resumed_pre.status, TaskStatus::Pending);
        assert!(resumed_pre.paused_at.is_none());
        let claimed = bus.claim_pending_task(Some(&pre.task_id)).unwrap();
        assert!(claimed.is_some());

        bus.transition_task(
            &pre.task_id,
            TaskStatus::AwaitingHuman,
            Some("card2".into()),
        )
        .unwrap();
        let resumed_post = bus.resume_task(&pre.task_id).unwrap();
        assert_eq!(resumed_post.status, TaskStatus::Running);
        assert!(
            bus.claim_pending_task(Some(&pre.task_id))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn revocation_barrier_blocks_unbound_mutations_until_next_writable_task() {
        let temp = tempdir().unwrap();
        let state = tempdir().unwrap();
        let bus = TaskBus::load_at(temp.path(), state.path().join("tasks.json")).unwrap();
        let first = bus.submit_task(sample_req("First", false)).unwrap();
        bus.claim_pending_task(Some(&first.task_id)).unwrap();
        bus.cancel_task(&first.task_id).unwrap();
        let err = bus.check_mutation(None).unwrap_err();
        assert!(
            err.contains(&first.task_id) && err.contains("was terminated"),
            "unexpected barrier error: {err}"
        );

        let second = bus.submit_task(sample_req("Second", false)).unwrap();
        assert!(bus.check_mutation(None).is_ok());
        bus.finalize_task(
            &second.task_id,
            FinalizeTaskRequest {
                status: TaskStatus::TimedOut,
                summary: Some("timeout".into()),
                changed_files: vec![],
                verification: None,
                blockers: vec![],
                questions: vec![],
                risk_points: vec![],
                abort_inflight: true,
                approval_card: false,
            },
        )
        .unwrap();
        let err2 = bus.check_mutation(None).unwrap_err();
        assert!(
            err2.contains(&second.task_id) && err2.contains("TimedOut"),
            "unexpected timeout barrier error: {err2}"
        );
    }

    #[tokio::test]
    async fn heartbeats_are_isolated_per_task_and_tool_finish_wakes_waiter() {
        let temp = tempdir().unwrap();
        let state = tempdir().unwrap();
        let bus = Arc::new(TaskBus::load_at(temp.path(), state.path().join("tasks.json")).unwrap());
        let first = bus.submit_task(sample_req("Task A", false)).unwrap();
        bus.claim_pending_task(Some(&first.task_id)).unwrap();
        bus.on_tool_start("code_search", Some(first.task_id.clone()));

        let second = bus.submit_task(sample_req("Task B", true)).unwrap();
        assert_eq!(bus.in_flight_calls(), 1);
        let snap_b = bus.get_task(&second.task_id).unwrap();
        assert_eq!(snap_b.mcp_heartbeat.in_flight_calls, 0);
        assert_eq!(snap_b.mcp_heartbeat.total_calls_for_task, 0);

        let wait_bus = bus.clone();
        let wait_id = second.task_id.clone();
        let wait_seq = snap_b.seq;
        let waiter = tokio::spawn(async move {
            wait_bus
                .wait_for_change(&wait_id, wait_seq, Duration::from_secs(5))
                .await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        let started = tokio::time::Instant::now();
        bus.on_tool_finish("code_search", Some(first.task_id.clone()), true, 33);

        let woken = waiter.await.unwrap().unwrap();
        assert!(started.elapsed() < Duration::from_millis(200));
        assert!(woken.seq > wait_seq);
        assert_eq!(bus.in_flight_calls(), 0);
        assert!(woken.mcp_heartbeat.recent_tools.is_empty());

        let snap_a = bus.get_task(&first.task_id).unwrap();
        assert_eq!(snap_a.mcp_heartbeat.in_flight_calls, 0);
        assert_eq!(snap_a.mcp_heartbeat.recent_tools.len(), 1);
        assert_eq!(snap_a.mcp_heartbeat.recent_tools[0].tool, "code_search");
    }

    #[test]
    fn legacy_tasks_json_deserializes_with_serde_defaults() {
        let temp = tempdir().unwrap();
        let state = tempdir().unwrap();
        let store = state.path().join("tasks.json");
        let legacy = serde_json::json!({
            "tasks": [{
                "task_id": "task_legacy_1",
                "mode": "new",
                "status": "completed",
                "prompt": "Legacy prompt",
                "constraints": [],
                "acceptance_criteria": ["old note"],
                "context_files": [],
                "review_feedback": null,
                "base_head": null,
                "created_at": "2026-01-01T00:00:00Z",
                "claimed_at": null,
                "updated_at": "2026-01-01T00:00:00Z",
                "completed_at": "2026-01-01T00:01:00Z",
                "report": {
                    "status": "completed",
                    "summary": "Done",
                    "changed_files": [],
                    "verification": null,
                    "blockers": [],
                    "questions": [],
                    "reported_at": "2026-01-01T00:01:00Z"
                },
                "seq": 1
            }]
        });
        fs::write(&store, serde_json::to_string_pretty(&legacy).unwrap()).unwrap();
        let bus = TaskBus::load_at(temp.path(), &store).unwrap();
        let snap = bus.get_task("task_legacy_1").unwrap();
        assert_eq!(
            snap.task.acceptance_timeout_sec,
            DEFAULT_ACCEPTANCE_TIMEOUT_SEC
        );
        assert_eq!(
            snap.task.max_acceptance_retries,
            DEFAULT_MAX_ACCEPTANCE_RETRIES
        );
        assert!(snap.task.acceptance_commands.is_empty());
        assert!(snap.task.template.is_none());
        let rep = snap.task.report.unwrap();
        assert!(rep.risk_points.is_empty());
        assert!(rep.acceptance_passed.is_none());
    }

    #[test]
    fn acceptance_cwd_validation_enforces_sandbox_and_unrestricted_mode() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        let sub = root.join("sub");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let store = temp.path().join("tasks.json");
        let sandbox_bus = TaskBus::load_at(&root, &store).unwrap();
        let mut bad_rel = sample_req("bad cwd", false);
        bad_rel.acceptance_cwd = Some("../outside".into());
        assert!(matches!(
            sandbox_bus.submit_task(bad_rel),
            Err(TaskBusError::InvalidInput(_))
        ));

        let mut missing = sample_req("missing cwd", false);
        missing.acceptance_cwd = Some("nope".into());
        assert!(matches!(
            sandbox_bus.submit_task(missing),
            Err(TaskBusError::InvalidInput(_))
        ));

        let mut good = sample_req("good cwd", true);
        good.acceptance_cwd = Some("sub".into());
        assert!(sandbox_bus.submit_task(good).is_ok());

        let unrestricted_bus = TaskBus::load_at(&root, &store)
            .unwrap()
            .with_unrestricted(true);
        let mut abs = sample_req("abs cwd", true);
        abs.acceptance_cwd = Some(outside.display().to_string());
        assert!(unrestricted_bus.submit_task(abs).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_task_storage_and_parent() {
        let temp = tempdir().unwrap();
        let state = tempdir().unwrap();
        let real_file = state.path().join("real.json");
        fs::write(&real_file, "{\"tasks\":[]}").unwrap();
        let link_file = state.path().join("link-tasks.json");
        std::os::unix::fs::symlink(&real_file, &link_file).unwrap();
        assert!(matches!(
            TaskBus::load_at(temp.path(), &link_file),
            Err(TaskBusError::UnsafeStorage(_))
        ));

        let real_dir = state.path().join("real-dir");
        fs::create_dir(&real_dir).unwrap();
        let link_dir = state.path().join("link-dir");
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
        assert!(matches!(
            TaskBus::load_at(temp.path(), link_dir.join("tasks.json")),
            Err(TaskBusError::UnsafeStorage(_))
        ));
    }

    #[test]
    fn result_delimiters_avoid_html_angle_brackets() {
        let (open, close) = result_delimiters("9ca1047b3875d62e");
        assert_eq!(open, "[[[GL_RESULT_9ca1047b3875d62e]]]");
        assert_eq!(close, "[[[END_GL_RESULT_9ca1047b3875d62e]]]");
        assert!(!open.contains('<') && !open.contains('>'));
        assert!(!close.contains('<') && !close.contains('>'));
    }

    #[test]
    fn begin_acceptance_guard_blocks_concurrent_attempt_and_clears_on_drop() {
        let temp = tempdir().unwrap();
        let state = tempdir().unwrap();
        let store = state.path().join("tasks.json");
        let bus = TaskBus::load_at(temp.path(), &store).unwrap();
        let task = bus.submit_task(sample_req("Guard test", false)).unwrap();

        {
            let _guard = bus.begin_acceptance(&task.task_id, 1).unwrap();
            assert_eq!(
                bus.get_task(&task.task_id).unwrap().task.acceptance_pending,
                Some(1)
            );
            assert!(matches!(
                bus.begin_acceptance(&task.task_id, 1),
                Err(TaskBusError::Conflict(_))
            ));
        }

        assert_eq!(
            bus.get_task(&task.task_id).unwrap().task.acceptance_pending,
            None
        );
        let guard2 = bus.begin_acceptance(&task.task_id, 1).unwrap();
        guard2.disarm();
        // Reloading from disk clears any stale pending marker left by a crashed process.
        let reloaded = TaskBus::load_at(temp.path(), &store).unwrap();
        assert_eq!(
            reloaded
                .get_task(&task.task_id)
                .unwrap()
                .task
                .acceptance_pending,
            None
        );
    }

    #[test]
    fn begin_acceptance_rejects_zero_and_skipped_attempts() {
        let temp = tempdir().unwrap();
        let state = tempdir().unwrap();
        let bus = TaskBus::load_at(temp.path(), state.path().join("tasks.json")).unwrap();
        let task = bus
            .submit_task(sample_req("Attempt bounds", false))
            .unwrap();

        assert!(matches!(
            bus.begin_acceptance(&task.task_id, 0),
            Err(TaskBusError::InvalidInput(_))
        ));
        assert!(matches!(
            bus.begin_acceptance(&task.task_id, 2),
            Err(TaskBusError::InvalidInput(_))
        ));
    }
}
