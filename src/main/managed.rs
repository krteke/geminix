use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use geminix::delegate::attach::WorkspaceInfoResponse;
use geminix::delegate::{
    BoxFuture, DelegateError, DelegateErrorKind, DelegateReport, DelegateSupervisor,
    EXIT_COMPLETED, GatewayHost, HealthResponse, HostSubmitRequest, HostSubmittedTask,
    exit_code_for_status, exit_reason_for_status, worktree,
};
use geminix::guard::ExecutionGuard;
use geminix::paths::AppPaths;
use geminix::redact::TextKind;
use geminix::runtime_state::{Lease, RuntimeState, new_managed_id};
use geminix::sandbox::strip_verbatim_prefix;
use geminix::task_bus::{
    FinalizeTaskRequest, SubmitTaskRequest, TaskSnapshot, TaskStatus, TaskTemplate,
};
use geminix::tools::{AgentTools, McpServer};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::server::{LocalAppState, WorkspaceManager, resolve_git_head, task_bus_status};

type HttpError = (StatusCode, Json<Value>);
type HttpResult<T> = Result<T, HttpError>;

fn error(status: StatusCode, code: &str, message: impl std::fmt::Display) -> HttpError {
    (
        status,
        Json(json!({"error": code, "message": message.to_string()})),
    )
}

fn internal(message: impl std::fmt::Display) -> HttpError {
    error(StatusCode::INTERNAL_SERVER_ERROR, "runtime_error", message)
}

pub(super) fn workspace_conflict(message: impl std::fmt::Display) -> HttpError {
    error(StatusCode::CONFLICT, "workspace_conflict", message)
}

impl WorkspaceManager {
    pub(super) fn managed_lease(&self) -> HttpResult<Option<Lease>> {
        self.runtime
            .as_ref()
            .map_or(Ok(None), |runtime| runtime.lease())
            .map_err(internal)
    }

    fn runtime(&self) -> HttpResult<&RuntimeState> {
        self.runtime.as_deref().ok_or_else(|| {
            error(
                StatusCode::FORBIDDEN,
                "delegate_disabled",
                "managed tasks require --enable-delegate",
            )
        })
    }

    pub(super) async fn submit_task(
        &self,
        mut req: SubmitTaskRequest,
        guard: &ExecutionGuard,
    ) -> HttpResult<Value> {
        let _switch = self.switch_lock.lock().await;
        let current = self.current_tools();
        let bus = current.task_bus().ok_or_else(|| {
            error(
                StatusCode::FORBIDDEN,
                "delegate_disabled",
                "restart with --enable-delegate",
            )
        })?;
        if let Some(expected) = &req.workspace_root
            && std::fs::canonicalize(expected).ok().as_deref() != Some(current.root())
        {
            return Err(workspace_conflict(
                "gateway workspace changed during delegate preflight",
            ));
        }
        match self.managed_lease()? {
            Some(lease)
                if req.lease_owner.as_deref() == Some(&lease.task_id)
                    && req.template == Some(TaskTemplate::Review)
                    && req.managed.is_none()
                    && !req.force
                    && bus
                        .get_task(&lease.task_id)
                        .is_ok_and(|snapshot| snapshot.task.status == TaskStatus::Completed) => {}
            Some(lease) => {
                return Err(workspace_conflict(format!(
                    "workspace is leased to task {}",
                    lease.task_id
                )));
            }
            None if req.lease_owner.is_some() => {
                return Err(workspace_conflict("managed task lease is no longer active"));
            }
            None => {}
        }
        let map_bus = |e: geminix::task_bus::TaskBusError| {
            // Keep the original task-bus error shape for callers.
            let text = current.redactor().redact(TextKind::Source, &e.to_string());
            (task_bus_status(&e), Json(json!({"error": text})))
        };
        let force = req.force;
        let previous_active = bus.active_task_id();
        let Some(request) = req.managed.clone() else {
            if req.base_head.is_none() {
                req.base_head = resolve_git_head(current.root());
            }
            let runtime = req
                .lease_owner
                .as_ref()
                .map(|_| self.runtime())
                .transpose()?;
            let record = bus
                .submit_task_at(req, current.sandbox(), None, None)
                .map_err(map_bus)?;
            if force && previous_active.is_some() {
                guard.cancel_all();
            }
            let mut response = json!({
                "task_id": record.task_id,
                "status": record.status,
                "seq": record.seq,
                "base_head": record.base_head,
            });
            if let Some(runtime) = runtime {
                // The review report must survive removal of the leased worktree.
                let path = runtime
                    .full_report_path(&record.task_id)
                    .map_err(internal)?;
                response["report_path"] = json!(strip_verbatim_prefix(path));
            }
            return Ok(response);
        };

        let runtime = self.runtime()?;
        let _mutation = current
            .mutation_lock()
            .try_lock()
            .map_err(|_| workspace_conflict("a workspace mutation is in progress"))?;
        if bus.in_flight_calls() != 0 || bus.active_task_id().is_some_and(|_| !req.force) {
            return Err(workspace_conflict(
                "a delegated task or tool call is in progress",
            ));
        }
        let id = new_managed_id();
        let lease = worktree::prepare(current.root(), &id, &request)
            .await
            .map_err(|e| error(StatusCode::BAD_REQUEST, "invalid_isolation", e))?;
        runtime.set_lease(&lease).map_err(internal)?;
        let prepared = async {
            worktree::create(&lease, runtime).await.map_err(internal)?;
            let tools = match &lease.isolation {
                Some(isolation) => Some(
                    self.build_tools(&lease.active_root).map_err(internal)?
                        .with_isolation(isolation.branch.clone(), isolation.cargo_target_dir.clone()),
                ),
                None => None,
            };
            req.base_head = lease.isolation.as_ref().map(|i| i.base.clone()).or_else(|| resolve_git_head(current.root()));
            let sandbox = tools.as_ref().map_or(current.sandbox(), |tools| tools.sandbox());
            let branch = lease.isolation.as_ref().map(|isolation| isolation.branch.clone());
            let record = bus.submit_task_at(req, sandbox, Some(id.clone()), branch).map_err(map_bus)?;
            if force && previous_active.is_some() {
                guard.cancel_all();
            }
            if let Some(tools) = tools {
                self.replace_tools(tools);
            }
            Ok(json!({
                "task_id": record.task_id, "status": record.status, "seq": record.seq, "base_head": record.base_head,
                "report_path": strip_verbatim_prefix(runtime.full_report_path(&id).map_err(internal)?),
                "root": strip_verbatim_prefix(&lease.active_root),
                "isolation_branch": record.isolation_branch,
            }))
        }.await;
        if prepared.is_err() {
            // Keep the lease on disk if Git is temporarily unable to remove
            // the checkout. The recovery loop will retry once it expires.
            if worktree::remove(&lease, runtime).await.is_ok() {
                runtime.clear_lease().map_err(internal)?;
            } else {
                let mut lease = lease;
                lease.worker_pid = None;
                lease.expires_at = chrono::Utc::now();
                runtime.set_lease(&lease).map_err(internal)?;
            }
        }
        prepared
    }

    pub(super) fn task_response_with_extras(
        &self,
        snapshot: TaskSnapshot,
        ledger_summary: String,
        supervisor: Option<&DelegateSupervisor>,
    ) -> HttpResult<Value> {
        let report = if snapshot.task.status.is_terminal()
            && (!snapshot.task.managed
                || !self
                    .managed_lease()?
                    .is_some_and(|lease| lease.task_id == snapshot.task.task_id))
        {
            self.runtime
                .as_ref()
                .and_then(|rt| rt.completed_report(&snapshot.task.task_id).ok().flatten())
        } else {
            None
        };
        let (approval_card, _, tab_state) = supervisor
            .map(|sup| sup.task_wait_extras(&snapshot.task.task_id))
            .unwrap_or((None, false, None));
        let factual = geminix::delegate::compute_factual_state(
            snapshot.task.status,
            tab_state,
            snapshot.task.isolation_branch.is_some(),
            report.as_ref().and_then(|r| r.chat_url.as_deref()),
        );
        Ok(json!({
            "task": snapshot.task,
            "mcp_heartbeat": snapshot.mcp_heartbeat,
            "seq": snapshot.seq,
            "ledger_summary": ledger_summary,
            "delegate_report": report,
            "approval_card": approval_card,
            "can_resume": factual.can_resume,
            "can_continue": factual.can_continue,
            "web_state": factual.web_state,
            "recommended_action": factual.recommended_action,
            "tab_state": tab_state,
        }))
    }

    pub(super) async fn resume_managed_workspace(&self) -> super::AppResult<()> {
        let Some(runtime) = &self.runtime else {
            return Ok(());
        };
        if let Some(lease) = runtime.lease()? {
            let (root, isolation) = if lease.active_root.is_dir() && !lease.orphaned() {
                (&lease.active_root, lease.isolation.as_ref())
            } else {
                (&lease.original_root, None)
            };
            let mut tools = self.build_tools(root)?;
            if let Some(isolation) = isolation {
                tools = tools
                    .with_isolation(isolation.branch.clone(), isolation.cargo_target_dir.clone());
            }
            self.replace_tools(tools);
        }
        Ok(())
    }

    pub(super) fn monitor_managed_tasks(
        self: &Arc<Self>,
        guard: ExecutionGuard,
        shutdown: CancellationToken,
        supervisor: Option<Arc<DelegateSupervisor>>,
    ) {
        if self.runtime.is_none() {
            return;
        }
        let manager = Arc::clone(self);
        tokio::spawn(async move {
            let mut timer = tokio::time::interval(Duration::from_secs(2));
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => return,
                    _ = timer.tick() => {
                        let _switch = manager.switch_lock.lock().await;
                        if let Ok(Some(lease)) = manager.managed_lease()
                            && lease.orphaned()
                            && !supervisor
                                .as_ref()
                                .is_some_and(|sup| sup.has_active_run(&lease.task_id))
                        {
                            let _ = manager.recover(&lease, &guard).await;
                        }
                    }
                }
            }
        });
    }

    async fn recover(&self, lease: &Lease, guard: &ExecutionGuard) -> HttpResult<()> {
        let runtime = self.runtime()?;
        let current = self.current_tools();
        let bus = current
            .task_bus()
            .ok_or_else(|| internal("task bus is unavailable"))?;
        if let Some(active) = bus.active_task_id()
            && active != lease.task_id
        {
            bus.cancel_task(&active).map_err(internal)?;
        }
        bus.arm_revocation_barrier(&lease.task_id, TaskStatus::TimedOut);
        guard.cancel_all();
        if runtime
            .completed_report(&lease.task_id)
            .map_err(internal)?
            .is_some()
        {
            return self.release(lease, runtime).await;
        }
        if bus.get_task(&lease.task_id).is_err() {
            // The gateway may have stopped after creating the lease but
            // before the task was inserted.
            return self.release(lease, runtime).await;
        }
        let status = TaskStatus::TimedOut;
        self.finish(
            lease,
            DelegateReport {
                task_id: lease.task_id.clone(),
                status,
                exit_code: exit_code_for_status(status),
                exit_reason: exit_reason_for_status(status).into(),
                summary: "The gateway recovered the managed task lease with no active worker."
                    .into(),
                partial_output: true,
                ..Default::default()
            },
        )
        .await?;
        Ok(())
    }

    async fn finish(
        &self,
        lease: &Lease,
        mut report: DelegateReport,
    ) -> HttpResult<DelegateReport> {
        let runtime = self.runtime()?;
        let current = self.current_tools();
        let bus = current
            .task_bus()
            .ok_or_else(|| internal("task bus is unavailable"))?;
        let _mutation = current.mutation_lock().lock().await;
        let mut value = serde_json::to_value(&report).map_err(internal)?;
        // Preserve identifiers used by the runtime protocol.
        for field in [
            "summary",
            "changed_files",
            "git_diff_stat",
            "acceptance_summary",
            "blockers",
            "questions",
            "risk_points",
            "review",
            "web_reply_excerpt",
            "action_required",
        ] {
            if let Some(field) = value.get_mut(field) {
                current.redactor().redact_value(field);
            }
        }
        report = serde_json::from_value(value).map_err(internal)?;
        if !report.status.is_terminal() {
            return Err(error(
                StatusCode::BAD_REQUEST,
                "invalid_status",
                "terminal report required",
            ));
        }
        let snapshot = bus.get_task(&lease.task_id).map_err(internal)?;
        let success =
            report.exit_code == EXIT_COMPLETED && snapshot.task.status == TaskStatus::Completed;
        report.isolation = worktree::collect(lease, runtime, success, current.redactor())
            .await
            .map_err(internal)?;
        report.apply_factual_state(None, lease.isolation.is_some());
        if !snapshot.task.status.is_terminal() {
            bus.finalize_task(
                &lease.task_id,
                FinalizeTaskRequest {
                    status: report.status,
                    summary: Some(report.summary.clone()),
                    changed_files: report.changed_files.clone(),
                    verification: None,
                    blockers: report.blockers.clone(),
                    questions: report.questions.clone(),
                    risk_points: report.risk_points.clone(),
                    abort_inflight: false,
                    approval_card: false,
                },
            )
            .map_err(internal)?;
        }
        let full_path = runtime.full_report_path(&lease.task_id).map_err(internal)?;
        geminix::delegate::update_managed_full_report(&full_path, &report).map_err(internal)?;
        report.report_path = Some(strip_verbatim_prefix(&full_path).display().to_string());
        runtime.set_completed_report(&report).map_err(internal)?;
        self.release(lease, runtime).await?;
        Ok(report)
    }

    async fn release(&self, lease: &Lease, runtime: &RuntimeState) -> HttpResult<()> {
        if self.current_tools().root() != Path::new(&lease.original_root) {
            let tools = self.build_tools(&lease.original_root).map_err(internal)?;
            self.replace_tools(tools);
        }
        worktree::remove(lease, runtime).await.map_err(internal)?;
        runtime.clear_lease().map_err(internal)
    }
}

pub(super) struct ManagedHost {
    pub(super) manager: Arc<WorkspaceManager>,
    pub(super) server: McpServer,
}

fn map_http_error(err: HttpError) -> DelegateError {
    let (status, Json(body)) = err;
    let msg = body
        .get("message")
        .or_else(|| body.get("error"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| body.to_string());
    let kind = match status {
        StatusCode::CONFLICT => DelegateErrorKind::WorkspaceConflict,
        StatusCode::FORBIDDEN => DelegateErrorKind::GatewayUnreachable,
        StatusCode::TOO_MANY_REQUESTS => DelegateErrorKind::RateLimited,
        _ => DelegateErrorKind::LocalError,
    };
    DelegateError::new(kind, msg)
}

impl GatewayHost for ManagedHost {
    fn paths(&self) -> Option<AppPaths> {
        Some(self.manager.paths.clone())
    }

    fn runtime(&self) -> Option<Arc<RuntimeState>> {
        self.manager.runtime.clone()
    }

    fn active_tools(&self) -> Arc<AgentTools> {
        self.manager.current_tools()
    }

    fn execution_guard(&self) -> ExecutionGuard {
        self.server.execution_guard()
    }

    fn ledger_summary(&self) -> String {
        self.server.ledger_summary()
    }

    fn health_snapshot(&self) -> HealthResponse {
        let tools = self.manager.current_tools();
        let unrestricted_fs = tools.is_unrestricted();
        HealthResponse {
            status: "ok".to_owned(),
            version: Some(env!("CARGO_PKG_VERSION").to_owned()),
            tools: None,
            delegate: Some(self.manager.enable_delegate),
            redaction: Some(tools.redactor().is_enabled()),
            root: Some(strip_verbatim_prefix(tools.root()).display().to_string()),
            workspaces: self.manager.registry.list(),
            fs_mode: Some(if unrestricted_fs {
                "unrestricted".to_owned()
            } else {
                "sandbox".to_owned()
            }),
            unrestricted_fs: Some(unrestricted_fs),
        }
    }

    fn workspace_info(&self) -> WorkspaceInfoResponse {
        let tools = self.manager.current_tools();
        WorkspaceInfoResponse {
            root: strip_verbatim_prefix(tools.root()).display().to_string(),
            unrestricted_fs: tools.is_unrestricted(),
            read_roots: tools
                .read_roots()
                .iter()
                .map(|rr| geminix::delegate::attach::WorkspaceReadRoot {
                    alias: rr.alias.clone(),
                    root: strip_verbatim_prefix(&rr.root).display().to_string(),
                })
                .collect(),
            protected_paths: tools
                .protected_paths()
                .iter()
                .map(|p| strip_verbatim_prefix(p).display().to_string())
                .collect(),
            redaction: tools.redaction_config().clone(),
            redaction_key_file: None,
        }
    }

    fn switch_workspace(
        &self,
        target: PathBuf,
    ) -> BoxFuture<'static, Result<PathBuf, DelegateError>> {
        let manager = Arc::clone(&self.manager);
        Box::pin(async move {
            let resp = manager.switch_root(&target).await.map_err(map_http_error)?;
            Ok(resp
                .get("root")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .unwrap_or(target))
        })
    }

    fn submit_managed_task(
        &self,
        req: HostSubmitRequest,
    ) -> BoxFuture<'static, Result<HostSubmittedTask, DelegateError>> {
        let manager = Arc::clone(&self.manager);
        let guard = self.server.execution_guard();
        Box::pin(async move {
            let mut submit = req.submit;
            if submit.workspace_root.is_none() {
                submit.workspace_root = req.workspace_root;
            }
            let value = manager
                .submit_task(submit, &guard)
                .await
                .map_err(map_http_error)?;
            Ok(HostSubmittedTask {
                task_id: value
                    .get("task_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                seq: value.get("seq").and_then(Value::as_u64).unwrap_or(0),
                report_path: value
                    .get("report_path")
                    .and_then(Value::as_str)
                    .map(PathBuf::from),
                root: value.get("root").and_then(Value::as_str).map(PathBuf::from),
                isolation_branch: value
                    .get("isolation_branch")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                base_head: value
                    .get("base_head")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            })
        })
    }

    fn finish_managed_task(
        &self,
        task_id: String,
        report: DelegateReport,
    ) -> BoxFuture<'static, Result<DelegateReport, DelegateError>> {
        let manager = Arc::clone(&self.manager);
        Box::pin(async move {
            let _switch = manager.switch_lock.lock().await;
            let runtime = manager.runtime().map_err(map_http_error)?;
            if let Some(saved) = runtime
                .completed_report(&task_id)
                .map_err(|e| DelegateError::new(DelegateErrorKind::LocalError, e.to_string()))?
            {
                if let Some(lease) = manager
                    .managed_lease()
                    .map_err(map_http_error)?
                    .filter(|lease| lease.task_id == task_id)
                {
                    manager
                        .release(&lease, runtime)
                        .await
                        .map_err(map_http_error)?;
                }
                return Ok(saved);
            }
            let Some(lease) = manager
                .managed_lease()
                .map_err(map_http_error)?
                .filter(|lease| lease.task_id == task_id)
            else {
                return Ok(report);
            };
            manager.finish(&lease, report).await.map_err(map_http_error)
        })
    }

    fn release_failed_submit(&self, task_id: String, cancel_task: bool) -> BoxFuture<'static, ()> {
        let manager = Arc::clone(&self.manager);
        let guard = self.server.execution_guard();
        Box::pin(async move {
            let _switch = manager.switch_lock.lock().await;
            if cancel_task && let Some(bus) = manager.current_tools().task_bus() {
                if let Ok(rec) = bus.cancel_task(&task_id)
                    && rec.status == TaskStatus::Cancelled
                {
                    bus.arm_revocation_barrier(&task_id, TaskStatus::Cancelled);
                }
                guard.cancel_all();
            }
            if let Ok(runtime) = manager.runtime()
                && let Ok(Some(lease)) = manager.managed_lease()
                && lease.task_id == task_id
            {
                let _ = manager.release(&lease, runtime).await;
            }
        })
    }

    fn recover_orphaned_lease(
        &self,
        lease: Lease,
    ) -> BoxFuture<'static, Result<(), DelegateError>> {
        let manager = Arc::clone(&self.manager);
        let guard = self.server.execution_guard();
        Box::pin(async move {
            let _switch = manager.switch_lock.lock().await;
            if manager
                .managed_lease()
                .map_err(map_http_error)?
                .is_some_and(|current| current.task_id == lease.task_id)
            {
                manager
                    .recover(&lease, &guard)
                    .await
                    .map_err(map_http_error)?;
            }
            Ok(())
        })
    }

    fn record_model_cooldown(
        &self,
        model: String,
        retry_after_sec: u64,
    ) -> Result<(), DelegateError> {
        let redacted = self
            .manager
            .current_tools()
            .redactor()
            .redact(TextKind::Source, &model);
        let runtime = self.manager.runtime().map_err(map_http_error)?;
        runtime
            .record_cooldown(&redacted, retry_after_sec)
            .map_err(|e| DelegateError::new(DelegateErrorKind::LocalError, e.to_string()))
    }

    fn model_cooldowns(&self) -> Result<BTreeMap<String, u64>, DelegateError> {
        let runtime = self.manager.runtime().map_err(map_http_error)?;
        runtime
            .cooldowns()
            .map_err(|e| DelegateError::new(DelegateErrorKind::LocalError, e.to_string()))
    }
}

#[derive(Deserialize)]
struct CooldownRequest {
    model: String,
    retry_after_sec: u64,
}

pub(super) fn routes() -> Router<LocalAppState> {
    Router::new().route(
        "/local/models/cooldowns",
        get(|State(state): State<LocalAppState>| async move {
            state
                .manager
                .runtime()?
                .cooldowns()
                .map(Json)
                .map_err(internal)
        })
        .post(
            |State(state): State<LocalAppState>, Json(req): Json<CooldownRequest>| async move {
                let model = state
                    .manager
                    .current_tools()
                    .redactor()
                    .redact(TextKind::Source, &req.model);
                state
                    .manager
                    .runtime()?
                    .record_cooldown(&model, req.retry_after_sec)
                    .map_err(internal)?;
                Ok::<_, HttpError>(Json(json!({"recorded": true})))
            },
        ),
    )
}
