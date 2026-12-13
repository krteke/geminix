use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use geminix::delegate::{
    DelegateReport, EXIT_COMPLETED, exit_code_for_status, exit_reason_for_status, worktree,
};
use geminix::guard::ExecutionGuard;
use geminix::redact::TextKind;
use geminix::runtime_state::{Lease, RuntimeState, new_managed_id};
use geminix::sandbox::strip_verbatim_prefix;
use geminix::task_bus::{
    FinalizeTaskRequest, SubmitTaskRequest, TaskSnapshot, TaskStatus, TaskTemplate,
};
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

    pub(super) fn task_response(
        &self,
        snapshot: TaskSnapshot,
        ledger_summary: String,
    ) -> HttpResult<Value> {
        let report = if snapshot.task.managed
            && !self
                .managed_lease()?
                .is_some_and(|lease| lease.task_id == snapshot.task.task_id)
        {
            self.runtime()?
                .completed_report(&snapshot.task.task_id)
                .map_err(internal)?
        } else {
            None
        };
        Ok(json!({
            "task": snapshot.task, "mcp_heartbeat": snapshot.mcp_heartbeat,
            "seq": snapshot.seq, "ledger_summary": ledger_summary, "delegate_report": report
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

#[derive(Deserialize)]
struct WorkerRequest {
    pid: u32,
}

#[derive(Deserialize)]
struct CooldownRequest {
    model: String,
    retry_after_sec: u64,
}

pub(super) fn routes() -> Router<LocalAppState> {
    Router::new()
        .route(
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
        .route(
            "/local/tasks/{id}/worker",
            post(
                |State(state): State<LocalAppState>,
                 AxumPath(id): AxumPath<String>,
                 Json(req): Json<WorkerRequest>| async move {
                    let _switch = state.manager.switch_lock.lock().await;
                    let mut lease = state
                        .manager
                        .managed_lease()?
                        .filter(|lease| lease.task_id == id)
                        .ok_or_else(|| workspace_conflict("task lease is no longer active"))?;
                    if req.pid == 0 || lease.worker_pid.is_some_and(|pid| pid != req.pid) {
                        return Err(workspace_conflict("task already has a worker"));
                    }
                    lease.worker_pid = Some(req.pid);
                    state
                        .manager
                        .runtime()?
                        .set_lease(&lease)
                        .map_err(internal)?;
                    Ok(Json(json!({"task_id": id, "worker_pid": req.pid})))
                },
            ),
        )
        .route(
            "/local/tasks/{id}/finish",
            post(
                |State(state): State<LocalAppState>,
                 AxumPath(id): AxumPath<String>,
                 Json(report): Json<DelegateReport>| async move {
                    let _switch = state.manager.switch_lock.lock().await;
                    if report.task_id != id {
                        return Err(error(
                            StatusCode::BAD_REQUEST,
                            "invalid_task_id",
                            "report task ID does not match the URL",
                        ));
                    }
                    let runtime = state.manager.runtime()?;
                    if let Some(saved) = runtime.completed_report(&id).map_err(internal)? {
                        if let Some(lease) = state
                            .manager
                            .managed_lease()?
                            .filter(|lease| lease.task_id == id)
                        {
                            state.manager.release(&lease, runtime).await?;
                        }
                        return Ok(Json(saved));
                    }
                    let lease = state
                        .manager
                        .managed_lease()?
                        .filter(|lease| lease.task_id == id)
                        .ok_or_else(|| workspace_conflict("task lease is no longer active"))?;
                    state.manager.finish(&lease, report).await.map(Json)
                },
            ),
        )
}
