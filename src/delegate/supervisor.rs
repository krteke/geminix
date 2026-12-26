mod cross_review;
mod launch;
mod phase2;
mod phase2_control;
mod phase2_report;

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::gemini_dom::{ApprovalCardInfo, ApprovalDecision, DomSelectors};
use crate::guard::ExecutionGuard;
use crate::paths::AppPaths;
use crate::runtime_state::{Lease, ManagedTaskRequest, RuntimeState};
use crate::task_bus::{SubmitTaskRequest, TaskTemplate};
use crate::tools::AgentTools;

use super::attach::WorkspaceInfoResponse;
use super::report::DelegateReport;
use super::session::HealthResponse;
use super::tab_lease::{TabLease, TabLeaseState, TabLeaseStore};
use super::watchdog::parse_ready_timeout_secs;
use super::{DelegateError, DelegateErrorKind, DelegateOptions, MAX_COMPACT_REPORT_BYTES};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalPolicy {
    #[default]
    FailFast,
    Suspend,
}

#[derive(Clone, Debug)]
pub struct HostSubmitRequest {
    pub submit: SubmitTaskRequest,
    pub workspace_root: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct HostSubmittedTask {
    pub task_id: String,
    pub seq: u64,
    pub report_path: Option<PathBuf>,
    pub root: Option<PathBuf>,
    pub isolation_branch: Option<String>,
    pub base_head: Option<String>,
}

pub trait GatewayHost: Send + Sync + 'static {
    fn paths(&self) -> Option<AppPaths>;
    fn runtime(&self) -> Option<Arc<RuntimeState>>;
    fn active_tools(&self) -> Arc<AgentTools>;
    fn execution_guard(&self) -> ExecutionGuard;
    fn ledger_summary(&self) -> String;
    fn health_snapshot(&self) -> HealthResponse;
    fn workspace_info(&self) -> WorkspaceInfoResponse;
    fn switch_workspace(
        &self,
        target: PathBuf,
    ) -> BoxFuture<'static, Result<PathBuf, DelegateError>>;
    fn submit_managed_task(
        &self,
        req: HostSubmitRequest,
    ) -> BoxFuture<'static, Result<HostSubmittedTask, DelegateError>>;
    fn finish_managed_task(
        &self,
        task_id: String,
        report: DelegateReport,
    ) -> BoxFuture<'static, Result<DelegateReport, DelegateError>>;
    fn release_failed_submit(&self, task_id: String, cancel_task: bool) -> BoxFuture<'static, ()>;
    fn recover_orphaned_lease(&self, lease: Lease)
    -> BoxFuture<'static, Result<(), DelegateError>>;
    fn record_model_cooldown(
        &self,
        model: String,
        retry_after_sec: u64,
    ) -> Result<(), DelegateError>;
    fn model_cooldowns(&self) -> Result<BTreeMap<String, u64>, DelegateError>;
}

const fn default_acceptance_timeout() -> u64 {
    120
}
const fn default_max_acceptance_retries() -> u32 {
    2
}
const fn default_cdp_port() -> u16 {
    9222
}
const fn default_timeout_sec() -> u64 {
    600
}
const fn default_approval_timeout_sec() -> u64 {
    120
}
const fn default_review_timeout_sec() -> u64 {
    300
}
const fn default_max_stdout_bytes() -> usize {
    MAX_COMPACT_REPORT_BYTES
}
const fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DelegateStartRequest {
    pub prompt: String,
    #[serde(default)]
    pub constraints: Vec<String>,
    #[serde(default)]
    pub acceptance_criteria: Vec<String>,
    #[serde(default)]
    pub acceptance_commands: Vec<String>,
    #[serde(default)]
    pub acceptance_cwd: Option<String>,
    #[serde(default = "default_acceptance_timeout")]
    pub acceptance_timeout_sec: u64,
    #[serde(default = "default_max_acceptance_retries")]
    pub max_acceptance_retries: u32,
    #[serde(default)]
    pub template: Option<TaskTemplate>,
    #[serde(default)]
    pub context_files: Vec<String>,
    #[serde(default)]
    pub attachments: Vec<String>,
    #[serde(default)]
    pub attach_any: bool,
    #[serde(default)]
    pub review_feedback: Option<String>,
    #[serde(default = "default_cdp_port")]
    pub cdp_port: u16,
    #[serde(default)]
    pub mention: Option<String>,
    #[serde(default)]
    pub ui_mode: Option<String>,
    #[serde(default)]
    pub task_reasoning: Option<super::TaskReasoning>,
    #[serde(default)]
    pub web_model_candidates: Vec<String>,
    #[serde(default)]
    pub continue_chat: bool,
    #[serde(default)]
    pub force: bool,
    #[serde(default = "default_timeout_sec")]
    pub timeout_sec: u64,
    #[serde(default = "default_approval_timeout_sec")]
    pub approval_timeout_sec: u64,
    #[serde(default = "default_true")]
    pub nudge_once: bool,
    #[serde(default)]
    pub allow_text_sentinel: bool,
    #[serde(default)]
    pub selectors: Option<DomSelectors>,
    #[serde(default)]
    pub workspace: Option<PathBuf>,
    #[serde(default)]
    pub target_dir: Option<PathBuf>,
    #[serde(default)]
    pub auto_switch_workspace: bool,
    #[serde(default)]
    pub allow_cross_root: bool,
    #[serde(default)]
    pub report_path: Option<PathBuf>,
    #[serde(default = "default_max_stdout_bytes")]
    pub max_stdout_bytes: usize,
    #[serde(default)]
    pub cross_review: bool,
    #[serde(default)]
    pub review_model_candidates: Vec<String>,
    #[serde(default = "default_review_timeout_sec")]
    pub review_timeout_sec: u64,
    #[serde(default)]
    pub fail_on_review_blocker: bool,
    #[serde(default = "default_true")]
    pub persist_session: bool,
    #[serde(default)]
    pub batch_id: Option<String>,
    #[serde(default)]
    pub batch_index: Option<usize>,
    #[serde(default)]
    pub allowed_write_globs: Vec<String>,
    #[serde(default)]
    pub forbidden_paths: Vec<String>,
    #[serde(default)]
    pub managed: Option<ManagedTaskRequest>,
    #[serde(default)]
    pub detach: bool,
    #[serde(default)]
    pub approval_policy: ApprovalPolicy,
    #[serde(default)]
    pub client_cwd: Option<PathBuf>,
    #[serde(default)]
    pub ready_timeout_sec: Option<u64>,
    #[serde(default)]
    pub attach_timeout_sec: Option<u64>,
    #[serde(default)]
    pub connecting_stall_sec: Option<u64>,
    #[serde(default)]
    pub no_notify: bool,
}

impl DelegateStartRequest {
    pub(super) fn resolve_task_reasoning(&mut self) {
        if let Some(reasoning) = self.task_reasoning {
            let resolved = reasoning.resolve(&self.prompt);
            self.task_reasoning = Some(resolved);
            self.ui_mode = Some("task".to_owned());
            if self.web_model_candidates.is_empty() {
                self.web_model_candidates = resolved
                    .web_model_candidates()
                    .iter()
                    .map(|model| (*model).to_owned())
                    .collect();
            }
        }
    }

    pub fn from_delegate_options(opts: &DelegateOptions) -> Result<Self, DelegateError> {
        let selectors = if opts.selectors_path.is_some() {
            Some(
                DomSelectors::load_optional(opts.selectors_path.as_deref()).map_err(|err| {
                    DelegateError::new(DelegateErrorKind::LocalError, err.to_string())
                })?,
            )
        } else {
            None
        };
        let ready_timeout_sec = std::env::var("GEMINIX_READY_TIMEOUT_SEC")
            .ok()
            .as_deref()
            .map(|v| parse_ready_timeout_secs(Some(v)));
        let attach_timeout_sec = std::env::var("GEMINIX_ATTACH_TIMEOUT_SEC")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(|v| v.clamp(1, 120));
        let connecting_stall_sec = std::env::var("GEMINIX_CONNECTING_STALL_SEC")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok());
        let no_notify = std::env::var("GEMINIX_NO_NOTIFY")
            .ok()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
        let client_cwd = std::env::current_dir().ok();
        let workspace = opts
            .workspace
            .as_ref()
            .map(|p| match (&client_cwd, p.is_relative()) {
                (Some(cwd), true) => cwd.join(p),
                _ => p.clone(),
            });
        let target_dir = opts
            .target_dir
            .as_ref()
            .map(|p| match (&client_cwd, p.is_relative()) {
                (Some(cwd), true) => cwd.join(p),
                _ => p.clone(),
            });
        let report_path = opts
            .report_path
            .as_ref()
            .map(|p| match (&client_cwd, p.is_relative()) {
                (Some(cwd), true) => cwd.join(p),
                _ => p.clone(),
            });
        let managed = opts.managed.clone().map(|mut m| {
            // Gateway supervisor owns managed task lifetimes rather than external workers.
            m.worker_pid = None;
            m
        });

        Ok(Self {
            prompt: opts.prompt.clone(),
            constraints: opts.constraints.clone(),
            acceptance_criteria: opts.acceptance_criteria.clone(),
            acceptance_commands: opts.acceptance_commands.clone(),
            acceptance_cwd: opts.acceptance_cwd.clone(),
            acceptance_timeout_sec: opts.acceptance_timeout_sec,
            max_acceptance_retries: opts.max_acceptance_retries,
            template: opts.template,
            context_files: opts.context_files.clone(),
            attachments: opts.attachments.clone(),
            attach_any: opts.attach_any,
            review_feedback: opts.review_feedback.clone(),
            cdp_port: opts.cdp_port,
            mention: opts.mention.clone(),
            ui_mode: opts.ui_mode.clone(),
            task_reasoning: opts.task_reasoning,
            web_model_candidates: opts.web_model_candidates.clone(),
            continue_chat: opts.continue_chat,
            force: opts.force,
            timeout_sec: opts.timeout_sec,
            approval_timeout_sec: opts.approval_timeout_sec,
            nudge_once: opts.nudge_once,
            allow_text_sentinel: opts.allow_text_sentinel,
            selectors,
            workspace,
            target_dir,
            auto_switch_workspace: opts.auto_switch_workspace,
            allow_cross_root: opts.allow_cross_root,
            report_path,
            max_stdout_bytes: opts.max_stdout_bytes,
            cross_review: opts.cross_review,
            review_model_candidates: opts.review_model_candidates.clone(),
            review_timeout_sec: opts.review_timeout_sec,
            fail_on_review_blocker: opts.fail_on_review_blocker,
            persist_session: opts.persist_session,
            batch_id: opts.batch_id.clone(),
            batch_index: opts.batch_index,
            allowed_write_globs: opts.allowed_write_globs.clone(),
            forbidden_paths: opts.forbidden_paths.clone(),
            managed,
            detach: opts.detach,
            approval_policy: if opts.detach {
                ApprovalPolicy::Suspend
            } else {
                ApprovalPolicy::FailFast
            },
            client_cwd,
            ready_timeout_sec,
            attach_timeout_sec,
            connecting_stall_sec,
            no_notify,
        })
    }

    pub fn into_delegate_options(&self, port: u16) -> DelegateOptions {
        DelegateOptions {
            prompt: self.prompt.clone(),
            constraints: self.constraints.clone(),
            acceptance_criteria: self.acceptance_criteria.clone(),
            acceptance_commands: self.acceptance_commands.clone(),
            acceptance_cwd: self.acceptance_cwd.clone(),
            acceptance_timeout_sec: self.acceptance_timeout_sec,
            max_acceptance_retries: self.max_acceptance_retries,
            template: self.template,
            context_files: self.context_files.clone(),
            attachments: self.attachments.clone(),
            attach_any: self.attach_any,
            review_feedback: self.review_feedback.clone(),
            port,
            cdp_port: self.cdp_port,
            mention: self.mention.clone(),
            ui_mode: self.ui_mode.clone(),
            task_reasoning: self.task_reasoning,
            web_model_candidates: self.web_model_candidates.clone(),
            continue_chat: self.continue_chat,
            force: self.force,
            timeout_sec: self.timeout_sec,
            approval_timeout_sec: self.approval_timeout_sec,
            nudge_once: self.nudge_once,
            allow_text_sentinel: self.allow_text_sentinel,
            format: super::OutputFormat::Json,
            selectors_path: None,
            workspace: self.workspace.clone(),
            target_dir: self.target_dir.clone(),
            auto_switch_workspace: self.auto_switch_workspace,
            allow_cross_root: self.allow_cross_root,
            report_path: self.report_path.clone(),
            max_stdout_bytes: self.max_stdout_bytes,
            cross_review: self.cross_review,
            review_model_candidates: self.review_model_candidates.clone(),
            review_timeout_sec: self.review_timeout_sec,
            fail_on_review_blocker: self.fail_on_review_blocker,
            persist_session: self.persist_session,
            batch_id: self.batch_id.clone(),
            batch_index: self.batch_index,
            allowed_write_globs: self.allowed_write_globs.clone(),
            forbidden_paths: self.forbidden_paths.clone(),
            managed: self.managed.clone(),
            detach: self.detach,
            lease_owner: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DelegateStartResponse {
    pub task_id: String,
    pub status: String,
    pub target_id: String,
    pub session_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegate_report: Option<DelegateReport>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NudgeRequest {
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ApproveRequest {
    pub decision: ApprovalDecision,
    #[serde(default)]
    pub fingerprint: Option<u32>,
}

pub enum SupervisorCommand {
    Nudge {
        message: Option<String>,
        reply: oneshot::Sender<Result<Value, DelegateError>>,
    },
    Approve {
        decision: ApprovalDecision,
        expected_fingerprint: Option<u32>,
        reply: oneshot::Sender<Result<ApprovalCardInfo, DelegateError>>,
    },
    Cancel {
        abort_inflight: bool,
        reply: oneshot::Sender<Result<Value, DelegateError>>,
    },
}

struct SupervisedRunHandle {
    cancel: CancellationToken,
    cmd_tx: mpsc::Sender<SupervisorCommand>,
}

pub struct DelegateSupervisor {
    host: Arc<dyn GatewayHost>,
    tab_leases: Arc<TabLeaseStore>,
    runs: Mutex<HashMap<String, SupervisedRunHandle>>,
    approval_cards: Mutex<HashMap<String, ApprovalCardInfo>>,
    report_ready: Notify,
    delegate_config: crate::config::DelegateConfig,
}

impl DelegateSupervisor {
    pub fn new(host: Arc<dyn GatewayHost>) -> Self {
        Self::new_with_config(host, crate::config::DelegateConfig::default())
    }

    pub fn new_with_config(
        host: Arc<dyn GatewayHost>,
        delegate_config: crate::config::DelegateConfig,
    ) -> Self {
        let tab_leases = Arc::new(TabLeaseStore::new(host.runtime()));
        Self {
            host,
            tab_leases,
            runs: Mutex::new(HashMap::new()),
            approval_cards: Mutex::new(HashMap::new()),
            report_ready: Notify::new(),
            delegate_config,
        }
    }

    pub async fn reconcile_startup(self: &Arc<Self>) -> Result<(), DelegateError> {
        let crashed_tasks = self.tab_leases.reconcile_startup();
        let Some(runtime) = self.host.runtime() else {
            return Ok(());
        };
        if let Ok(Some(lease)) = runtime.lease()
            && (crashed_tasks.iter().any(|id| id == &lease.task_id) || lease.orphaned())
        {
            self.host.recover_orphaned_lease(lease).await?;
        }
        Ok(())
    }

    pub fn has_active_run(&self, task_id: &str) -> bool {
        self.runs
            .lock()
            .expect("runs mutex poisoned")
            .contains_key(task_id)
    }

    pub fn list_tabs(&self) -> Vec<TabLease> {
        self.tab_leases.snapshot()
    }

    pub(super) fn approval_card(&self, task_id: &str) -> Option<ApprovalCardInfo> {
        self.approval_cards
            .lock()
            .expect("approval_cards mutex poisoned")
            .get(task_id)
            .cloned()
    }

    pub fn task_wait_extras(
        &self,
        task_id: &str,
    ) -> (Option<ApprovalCardInfo>, bool, Option<TabLeaseState>) {
        let card = self.approval_card(task_id);
        let tab_state = self.tab_leases.tab_state_for_task(task_id);
        let can_resume = tab_state == Some(TabLeaseState::Suspended);
        (card, can_resume, tab_state)
    }

    pub fn wait_for_report_ready<'a>(
        &'a self,
        task_id: &str,
        max_wait: Duration,
    ) -> impl Future<Output = ()> + Send + 'a {
        let task_id = task_id.to_owned();
        async move {
            let deadline = tokio::time::Instant::now() + max_wait;
            while self.has_active_run(&task_id) {
                let now = tokio::time::Instant::now();
                if now >= deadline {
                    break;
                }
                let notified = self.report_ready.notified();
                if !self.has_active_run(&task_id) {
                    break;
                }
                let _ = tokio::time::timeout(deadline - now, notified).await;
            }
        }
    }

    pub async fn start_delegate(
        self: &Arc<Self>,
        mut req: DelegateStartRequest,
    ) -> Result<DelegateStartResponse, DelegateError> {
        if req.ready_timeout_sec.is_none() {
            req.ready_timeout_sec = self.delegate_config.ready_timeout_sec;
        }
        if req.attach_timeout_sec.is_none() {
            req.attach_timeout_sec = self.delegate_config.attach_timeout_sec;
        }
        if req.connecting_stall_sec.is_none() {
            req.connecting_stall_sec = self.delegate_config.connecting_stall_sec;
        }
        if !req.no_notify && self.delegate_config.no_notify == Some(true) {
            req.no_notify = true;
        }
        match launch::launch_phase1(Arc::clone(self), req, None).await? {
            launch::LaunchOutcome::Immediate(resp) => Ok(resp),
            launch::LaunchOutcome::Spawn { response, context } => {
                phase2::spawn_phase2_primary(Arc::clone(self), context);
                Ok(response)
            }
        }
    }

    pub async fn nudge(
        &self,
        task_id: &str,
        message: Option<String>,
    ) -> Result<Value, DelegateError> {
        let cmd_tx = self.sender_for(task_id)?;
        let (reply_tx, reply_rx) = oneshot::channel();
        cmd_tx
            .send(SupervisorCommand::Nudge {
                message,
                reply: reply_tx,
            })
            .await
            .map_err(|_| {
                DelegateError::new(
                    DelegateErrorKind::WorkspaceConflict,
                    format!("supervised task '{task_id}' has already exited"),
                )
            })?;
        reply_rx.await.map_err(|_| {
            DelegateError::new(
                DelegateErrorKind::WorkspaceConflict,
                format!("supervised task '{task_id}' closed before handling nudge"),
            )
        })?
    }

    pub async fn approve(
        &self,
        task_id: &str,
        decision: ApprovalDecision,
        expected_fingerprint: Option<u32>,
    ) -> Result<ApprovalCardInfo, DelegateError> {
        let cmd_tx = self.sender_for(task_id)?;
        let (reply_tx, reply_rx) = oneshot::channel();
        cmd_tx
            .send(SupervisorCommand::Approve {
                decision,
                expected_fingerprint,
                reply: reply_tx,
            })
            .await
            .map_err(|_| {
                DelegateError::new(
                    DelegateErrorKind::WorkspaceConflict,
                    format!("supervised task '{task_id}' has already exited"),
                )
            })?;
        reply_rx.await.map_err(|_| {
            DelegateError::new(
                DelegateErrorKind::WorkspaceConflict,
                format!("supervised task '{task_id}' closed before handling approve"),
            )
        })?
    }

    pub fn cancel<'a>(
        &'a self,
        task_id: &str,
        abort_inflight: bool,
    ) -> impl Future<Output = Result<bool, DelegateError>> + Send + 'a {
        let task_id = task_id.to_owned();
        async move {
            let Some((cmd_tx, cancel_tok)) = self.handle_for(&task_id) else {
                return Ok(false);
            };
            let (reply_tx, reply_rx) = oneshot::channel();
            if cmd_tx
                .send(SupervisorCommand::Cancel {
                    abort_inflight,
                    reply: reply_tx,
                })
                .await
                .is_err()
            {
                cancel_tok.cancel();
                self.wait_for_report_ready(&task_id, Duration::from_secs(5))
                    .await;
                return Ok(true);
            }
            if tokio::time::timeout(Duration::from_secs(8), reply_rx)
                .await
                .is_err()
            {
                cancel_tok.cancel();
            }
            self.wait_for_report_ready(&task_id, Duration::from_secs(5))
                .await;
            Ok(true)
        }
    }

    fn sender_for(&self, task_id: &str) -> Result<mpsc::Sender<SupervisorCommand>, DelegateError> {
        self.runs
            .lock()
            .expect("runs mutex poisoned")
            .get(task_id)
            .map(|h| h.cmd_tx.clone())
            .ok_or_else(|| {
                DelegateError::new(
                    DelegateErrorKind::LocalError,
                    format!("no active supervised run found for task '{task_id}'"),
                )
            })
    }

    fn handle_for(
        &self,
        task_id: &str,
    ) -> Option<(mpsc::Sender<SupervisorCommand>, CancellationToken)> {
        self.runs
            .lock()
            .expect("runs mutex poisoned")
            .get(task_id)
            .map(|h| (h.cmd_tx.clone(), h.cancel.clone()))
    }

    pub(super) fn register_run(
        &self,
        task_id: &str,
        cancel: CancellationToken,
        cmd_tx: mpsc::Sender<SupervisorCommand>,
    ) {
        self.runs
            .lock()
            .expect("runs mutex poisoned")
            .insert(task_id.to_owned(), SupervisedRunHandle { cancel, cmd_tx });
    }

    pub(super) fn finish_run_registration(&self, task_id: &str) {
        self.runs
            .lock()
            .expect("runs mutex poisoned")
            .remove(task_id);
        self.approval_cards
            .lock()
            .expect("approval_cards mutex poisoned")
            .remove(task_id);
        self.report_ready.notify_waiters();
    }

    pub(super) fn set_approval_card(&self, task_id: &str, card: Option<ApprovalCardInfo>) {
        let mut guard = self
            .approval_cards
            .lock()
            .expect("approval_cards mutex poisoned");
        match card {
            Some(c) => {
                guard.insert(task_id.to_owned(), c);
            }
            None => {
                guard.remove(task_id);
            }
        }
    }
}
