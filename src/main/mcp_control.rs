use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use geminix::config::AppConfig;
use geminix::delegate::{
    ApprovalPolicy, DelegateStartRequest, DelegateStartResponse, TaskEnvelope,
    compute_factual_state, parse_web_model_candidates,
};
use geminix::local_http::{LocalHttpError, get_json, post_json};
use geminix::runtime_state::ManagedTaskRequest;
use geminix::task_bus::TaskTemplate;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ListToolsResult, PaginatedRequestParams, ProtocolVersion, ServerCapabilities, ServerConfig,
    Tool, ToolAnnotations,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler, ServiceExt};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

const CONTROL_INSTRUCTIONS: &str = "GemiNix local bidirectional control-plane MCP (physically isolated from Gemini Web's /mcp/<key> data-plane). Use delegate_start (always suspend-on-approval) -> delegate_wait(task_id, after_seq, timeout_sec=45) to observe delegated Gemini Web tasks without tearing down suspended sessions. When status is awaiting_human or tool_budget_paused (can_resume=true), inform the user and call delegate_wait again with the same task_id and updated after_seq — NEVER start mode='continue' on a live/suspended, dirty, or isolated task. Human approval cards cannot be clicked via this MCP.";

const DEFAULT_WAIT_TIMEOUT_SEC: u64 = 45;
const MAX_WAIT_TIMEOUT_SEC: u64 = 300;
const WAIT_SLICE_MS: u64 = 25_000;

#[derive(Clone, Debug)]
pub(super) struct McpControlServer {
    default_port: u16,
    config: AppConfig,
}

impl McpControlServer {
    #[allow(dead_code)]
    pub(super) fn new(default_port: u16) -> Self {
        Self::new_with_config(default_port, AppConfig::default())
    }

    pub(super) fn new_with_config(default_port: u16, config: AppConfig) -> Self {
        Self {
            default_port,
            config,
        }
    }

    fn resolve_port(&self, override_port: Option<u16>) -> u16 {
        override_port.unwrap_or(self.default_port)
    }

    async fn handle_start(&self, args: DelegateStartArgs) -> Value {
        let port = self.resolve_port(args.port);
        let continue_chat = match args.mode.as_deref().unwrap_or("new") {
            "new" => false,
            "continue" => true,
            other => {
                return error_payload(
                    1,
                    "local_error",
                    format!("invalid mode '{other}'; expected 'new' or 'continue'"),
                    "fix_arguments",
                );
            }
        };
        let template = match args.template.as_deref() {
            None => None,
            Some("recon") => Some(TaskTemplate::Recon),
            Some("build") => Some(TaskTemplate::Build),
            Some("review") => Some(TaskTemplate::Review),
            Some("test") => Some(TaskTemplate::Test),
            Some(other) => {
                return error_payload(
                    1,
                    "local_error",
                    format!("invalid template '{other}'; expected recon, build, review, or test"),
                    "fix_arguments",
                );
            }
        };
        let task_reasoning = match args.task_reasoning.as_deref() {
            None => None,
            Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                "auto" => Some(geminix::delegate::TaskReasoning::Auto),
                "everyday" => Some(geminix::delegate::TaskReasoning::Everyday),
                "deep" => Some(geminix::delegate::TaskReasoning::Deep),
                other => {
                    return error_payload(
                        1,
                        "local_error",
                        format!(
                            "invalid task_reasoning '{other}'; expected auto, everyday, or deep"
                        ),
                        "fix_arguments",
                    );
                }
            },
        };
        let web_model_candidates = if let Some(model) = args.web_model {
            parse_web_model_candidates(&[model])
        } else {
            parse_web_model_candidates(&self.config.effective_web_models(&[]))
        };
        let mention = self
            .config
            .effective_mention(args.mention)
            .or_else(|| Some("geminix".to_owned()));
        let ui_mode = self.config.effective_ui_mode(args.ui_mode);
        let cdp_port = self.config.effective_delegate_cdp_port(args.cdp_port);
        let isolate = args.isolate.unwrap_or(false);
        let timeout_sec = args.timeout_sec.unwrap_or(600).clamp(5, 86_400);
        let approval_timeout_sec = args.approval_timeout_sec.unwrap_or(600).clamp(5, 86_400);
        let managed = isolate.then_some(ManagedTaskRequest {
            isolate: true,
            base_ref: None,
            export_patch_only: false,
            share_cargo_target: true,
            timeout_sec,
            worker_pid: None,
        });
        let target_dir = args.target_dir.map(PathBuf::from);
        let auto_switch_workspace = args.auto_switch_workspace.unwrap_or(target_dir.is_some());

        let req = DelegateStartRequest {
            prompt: args.prompt,
            constraints: args.constraints.unwrap_or_default(),
            acceptance_criteria: args.acceptance_criteria.unwrap_or_default(),
            acceptance_commands: args.acceptance.unwrap_or_default(),
            acceptance_cwd: args.acceptance_cwd,
            acceptance_timeout_sec: 120,
            max_acceptance_retries: 2,
            template,
            context_files: args.context_files.unwrap_or_default(),
            attachments: Vec::new(),
            attach_any: false,
            review_feedback: None,
            cdp_port,
            mention,
            ui_mode,
            task_reasoning,
            web_model_candidates,
            continue_chat,
            force: false,
            timeout_sec,
            approval_timeout_sec,
            nudge_once: true,
            allow_text_sentinel: false,
            selectors: None,
            workspace: None,
            target_dir,
            auto_switch_workspace,
            allow_cross_root: false,
            report_path: None,
            max_stdout_bytes: geminix::delegate::MAX_COMPACT_REPORT_BYTES,
            cross_review: args.cross_review.unwrap_or(false),
            review_model_candidates: Vec::new(),
            review_timeout_sec: 300,
            fail_on_review_blocker: false,
            persist_session: true,
            batch_id: None,
            batch_index: None,
            allowed_write_globs: Vec::new(),
            forbidden_paths: Vec::new(),
            managed,
            detach: true,
            approval_policy: ApprovalPolicy::Suspend,
            client_cwd: std::env::current_dir().ok(),
            ready_timeout_sec: self.config.effective_ready_timeout_sec(),
            attach_timeout_sec: self.config.effective_attach_timeout_sec(),
            connecting_stall_sec: self.config.effective_connecting_stall_sec(),
            no_notify: self.config.effective_no_notify(),
        };

        let http_timeout = Duration::from_secs(90);
        let body = match serde_json::to_value(&req) {
            Ok(val) => val,
            Err(err) => {
                return error_payload(
                    1,
                    "local_error",
                    format!("failed to serialize delegate request: {err}"),
                    "fix_arguments",
                );
            }
        };
        match post_json::<DelegateStartResponse>(port, "/local/delegate", &body, http_timeout).await
        {
            Ok(started) => {
                let mut payload = json!({
                    "ok": true,
                    "task_id": started.task_id,
                    "status": started.status,
                    "target_id": started.target_id,
                    "session_url": started.session_url,
                    "isolation_branch": started.isolation_branch,
                    "report_path": started.report_path,
                    "can_resume": started.delegate_report.is_none(),
                    "can_continue": false,
                    "recommended_action": if started.delegate_report.is_some() {
                        "inspect_and_accept"
                    } else {
                        "wait"
                    },
                });
                if let Some(report) = started.delegate_report {
                    payload["delegate_report"] =
                        serde_json::to_value(report).unwrap_or(Value::Null);
                }
                payload
            }
            Err(err) => classify_local_http_error(err, "delegate_start"),
        }
    }

    async fn handle_wait(&self, args: DelegateWaitArgs) -> Value {
        let port = self.resolve_port(args.port);
        let initial_after_seq = args.after_seq.unwrap_or(0);
        let total_timeout = Duration::from_secs(
            args.timeout_sec
                .unwrap_or(DEFAULT_WAIT_TIMEOUT_SEC)
                .clamp(1, MAX_WAIT_TIMEOUT_SEC),
        );
        let deadline = Instant::now() + total_timeout;
        let mut cur_seq = initial_after_seq;
        let mut last_env: Option<TaskEnvelope> = None;

        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let slice_ms = (remaining.as_millis() as u64).clamp(250, WAIT_SLICE_MS);
            let path = format!(
                "/local/tasks/{}/wait?after_seq={cur_seq}&timeout_ms={slice_ms}",
                args.task_id
            );
            let http_timeout = Duration::from_millis(slice_ms + 5_000);
            let env = match get_json::<TaskEnvelope>(port, &path, http_timeout).await {
                Ok(env) => env,
                Err(err) => return classify_local_http_error(err, "delegate_wait"),
            };

            let advanced = env.seq > cur_seq;
            cur_seq = env.seq;
            let is_terminal = env.task.status.is_terminal();
            let is_new_suspension = env.task.status.is_suspended() && env.seq > initial_after_seq;
            last_env = Some(env);

            if is_terminal {
                if last_env
                    .as_ref()
                    .is_some_and(|e| e.delegate_report.is_some())
                {
                    return format_envelope_response(last_env.expect("just stored"), false, None);
                }
                // Give supervisor a brief moment to persist completed_report if status just flipped.
                tokio::time::sleep(Duration::from_millis(200)).await;
                if let Ok(fresh) = get_json::<TaskEnvelope>(
                    port,
                    &format!("/local/tasks/{}", args.task_id),
                    Duration::from_secs(5),
                )
                .await
                {
                    return format_envelope_response(fresh, false, None);
                }
                return format_envelope_response(last_env.expect("just stored"), false, None);
            }

            if is_new_suspension {
                return format_envelope_response(last_env.expect("just stored"), false, None);
            }

            if !advanced && deadline.saturating_duration_since(Instant::now()).is_zero() {
                break;
            }
        }

        if let Some(env) = last_env {
            return format_envelope_response(env, true, None);
        }

        match get_json::<TaskEnvelope>(
            port,
            &format!("/local/tasks/{}", args.task_id),
            Duration::from_secs(5),
        )
        .await
        {
            Ok(env) => {
                let waiting = !env.task.status.is_terminal();
                format_envelope_response(env, waiting, None)
            }
            Err(err) => classify_local_http_error(err, "delegate_wait"),
        }
    }

    async fn handle_status(&self, args: DelegateStatusArgs) -> Value {
        let port = self.resolve_port(args.port);
        let tabs = if args.include_tabs.unwrap_or(false) {
            get_json::<Value>(port, "/local/tabs", Duration::from_secs(5))
                .await
                .ok()
                .and_then(|v| v.get("tabs").cloned())
        } else {
            None
        };

        let task_id = match args.task_id {
            Some(id) if !id.trim().is_empty() => Some(id),
            _ => match get_json::<Value>(port, "/local/tasks", Duration::from_secs(5)).await {
                Ok(summary) => summary
                    .get("active_task_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| {
                        summary
                            .pointer("/latest/task/task_id")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    }),
                Err(err) => return classify_local_http_error(err, "delegate_status"),
            },
        };

        let Some(task_id) = task_id else {
            let mut payload = json!({
                "ok": true,
                "active_task_id": Value::Null,
                "web_state": "idle",
                "can_resume": false,
                "can_continue": false,
                "recommended_action": "idle",
            });
            if let Some(tabs) = tabs {
                payload["tabs"] = tabs;
            }
            return payload;
        };

        match get_json::<TaskEnvelope>(
            port,
            &format!("/local/tasks/{task_id}"),
            Duration::from_secs(5),
        )
        .await
        {
            Ok(env) => format_envelope_response(env, false, tabs),
            Err(err) => classify_local_http_error(err, "delegate_status"),
        }
    }

    async fn handle_nudge(&self, args: DelegateNudgeArgs) -> Value {
        let port = self.resolve_port(args.port);
        let body = json!({ "message": args.message });
        match post_json::<Value>(
            port,
            &format!("/local/tasks/{}/nudge", args.task_id),
            &body,
            Duration::from_secs(15),
        )
        .await
        {
            Ok(resp) => json!({
                "ok": true,
                "task_id": args.task_id,
                "result": resp,
                "recommended_action": "wait",
            }),
            Err(err) => classify_local_http_error(err, "delegate_nudge"),
        }
    }

    async fn handle_cancel(&self, args: DelegateCancelArgs) -> Value {
        let port = self.resolve_port(args.port);
        let body = json!({ "abort_inflight": args.abort_inflight.unwrap_or(true) });
        match post_json::<Value>(
            port,
            &format!("/local/tasks/{}/cancel", args.task_id),
            &body,
            Duration::from_secs(20),
        )
        .await
        {
            Ok(resp) => json!({
                "ok": true,
                "task_id": args.task_id,
                "result": resp,
                "can_resume": false,
                "can_continue": false,
                "recommended_action": "narrow_scope_and_start_new",
            }),
            Err(err) => classify_local_http_error(err, "delegate_cancel"),
        }
    }
}

fn format_envelope_response(
    env: TaskEnvelope,
    timed_out_waiting: bool,
    tabs: Option<Value>,
) -> Value {
    let chat_url = env
        .delegate_report
        .as_ref()
        .and_then(|r| r.chat_url.as_deref());
    let isolated = env.task.isolation_branch.is_some()
        || env
            .delegate_report
            .as_ref()
            .is_some_and(|r| r.isolation.is_some());
    let factual = compute_factual_state(env.task.status, env.tab_state, isolated, chat_url);

    let mut payload = json!({
        "ok": true,
        "task_id": env.task.task_id,
        "status": env.task.status,
        "seq": env.seq,
        "timed_out_waiting": timed_out_waiting,
        "web_state": factual.web_state,
        "can_resume": env.can_resume || factual.can_resume,
        "can_continue": factual.can_continue,
        "recommended_action": factual.recommended_action,
        "tab_state": env.tab_state,
        "pause_reason": env.task.pause_reason,
        "mcp_tool_calls": env.mcp_heartbeat.total_calls_for_task,
        "in_flight_calls": env.mcp_heartbeat.in_flight_calls,
    });
    if let Some(card) = env.approval_card {
        payload["approval_card"] = json!({
            "title": card.title,
            "details": card.details,
            "fingerprint": card.fingerprint,
            "scope": card.scope,
        });
    }
    if let Some(report) = env.delegate_report {
        payload["delegate_report"] = serde_json::to_value(report).unwrap_or(Value::Null);
    }
    if let Some(ledger) = env.ledger_summary
        && !ledger.trim().is_empty()
    {
        payload["ledger_summary"] = Value::String(ledger);
    }
    if let Some(tabs) = tabs {
        payload["tabs"] = tabs;
    }
    payload
}

fn error_payload(
    exit_code: i32,
    exit_reason: &str,
    message: String,
    recommended_action: &str,
) -> Value {
    json!({
        "ok": false,
        "exit_code": exit_code,
        "exit_reason": exit_reason,
        "error": message,
        "can_resume": false,
        "can_continue": false,
        "recommended_action": recommended_action,
    })
}

fn classify_local_http_error(err: LocalHttpError, op: &str) -> Value {
    match err {
        LocalHttpError::HttpStatus { status, body } => {
            if let Ok(mut parsed) = serde_json::from_str::<Value>(&body)
                && let Some(obj) = parsed.as_object_mut()
            {
                obj.entry("ok".to_owned()).or_insert(Value::Bool(false));
                obj.entry("http_status".to_owned())
                    .or_insert(Value::from(status));
                return parsed;
            }
            let (code, reason, action) = match status {
                409 => (11, "workspace_conflict", "resolve_conflict_or_wait"),
                403 => (10, "gateway_unreachable", "start_gateway_with_delegate"),
                404 => (1, "not_found", "check_task_id"),
                422 => (13, "gate_mismatch", "check_gemini_web_mode_and_model"),
                502 | 503 => (12, "cdp_unavailable", "check_chrome_cdp"),
                _ => (2, "failed", "inspect_error"),
            };
            error_payload(code, reason, format!("{op}: HTTP {status}: {body}"), action)
        }
        other => error_payload(
            10,
            "gateway_unreachable",
            format!("{op}: {other}"),
            "start_gateway_with_delegate",
        ),
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DelegateStartArgs {
    /// Complete task prompt for Gemini Web.
    prompt: String,
    /// Optional target directory for workspace preflight / auto-switch.
    #[serde(default)]
    target_dir: Option<String>,
    /// Chat mode: "new" (default) or "continue" (only when a previous non-isolated task reported can_continue=true).
    #[serde(default)]
    mode: Option<String>,
    /// Optional delegation template: "recon", "build", "review", or "test".
    #[serde(default)]
    template: Option<String>,
    /// Gateway-verified local acceptance commands (e.g. ["preset:cargo_check"]).
    #[serde(default)]
    acceptance: Option<Vec<String>>,
    /// Relative working directory for acceptance commands.
    #[serde(default)]
    acceptance_cwd: Option<String>,
    /// Optional extra constraints passed to Gemini Web.
    #[serde(default)]
    constraints: Option<Vec<String>>,
    /// Optional acceptance criteria text list.
    #[serde(default)]
    acceptance_criteria: Option<Vec<String>>,
    /// Optional context files list.
    #[serde(default)]
    context_files: Option<Vec<String>>,
    /// Tool mention in Gemini Web (default "geminix").
    #[serde(default)]
    mention: Option<String>,
    /// Required Gemini Web UI mode (e.g. "task" or "chat").
    #[serde(default)]
    ui_mode: Option<String>,
    /// Reasoning level for Gemini Web Task mode ("auto", "everyday", or "deep").
    #[serde(default)]
    task_reasoning: Option<String>,
    /// Required Gemini Web model (or comma-separated candidate list).
    #[serde(default)]
    web_model: Option<String>,
    /// Run inside an isolated git worktree branch (default false).
    #[serde(default)]
    isolate: Option<bool>,
    /// Run a second read-only cross-review pass after completion (default false).
    #[serde(default)]
    cross_review: Option<bool>,
    /// Auto-switch gateway workspace to target_dir if outside current root (default true when target_dir is set).
    #[serde(default)]
    auto_switch_workspace: Option<bool>,
    /// Task timeout in seconds (default 600).
    #[serde(default)]
    timeout_sec: Option<u64>,
    /// Max seconds to stay suspended on an approval card (default 600).
    #[serde(default)]
    approval_timeout_sec: Option<u64>,
    /// Chrome CDP port (default 9222).
    #[serde(default)]
    cdp_port: Option<u16>,
    /// Optional override for local gateway port.
    #[serde(default)]
    port: Option<u16>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DelegateWaitArgs {
    /// Task ID returned by delegate_start.
    task_id: String,
    /// Wait for state/seq changes strictly greater than this sequence number (default 0).
    #[serde(default)]
    after_seq: Option<u64>,
    /// Wait slice timeout in seconds (default 45, max 300). Does not cancel the task on expiry.
    #[serde(default)]
    timeout_sec: Option<u64>,
    /// Optional override for local gateway port.
    #[serde(default)]
    port: Option<u16>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DelegateStatusArgs {
    /// Optional task ID; omit to inspect the active or latest task.
    #[serde(default)]
    task_id: Option<String>,
    /// Include live Chrome tab lease table from /local/tabs (default false).
    #[serde(default)]
    include_tabs: Option<bool>,
    /// Optional override for local gateway port.
    #[serde(default)]
    port: Option<u16>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DelegateNudgeArgs {
    /// Active task ID to nudge.
    task_id: String,
    /// Optional custom follow-up prompt; omit to send the default report_task_done reminder.
    #[serde(default)]
    message: Option<String>,
    /// Optional override for local gateway port.
    #[serde(default)]
    port: Option<u16>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DelegateCancelArgs {
    /// Task ID to cancel cleanly.
    task_id: String,
    /// Abort in-flight local MCP tool executions as well (default true).
    #[serde(default)]
    abort_inflight: Option<bool>,
    /// Optional override for local gateway port.
    #[serde(default)]
    port: Option<u16>,
}

pub(super) fn control_tool_definitions() -> Vec<Tool> {
    fn def<A: JsonSchema>(name: &'static str, description: &'static str, read_only: bool) -> Tool {
        let schema = schemars::schema_for!(A).to_value();
        Tool::new(
            name,
            description,
            schema
                .as_object()
                .expect("argument schema is an object")
                .clone(),
        )
        .with_annotations(
            ToolAnnotations::new()
                .read_only(read_only)
                .destructive(!read_only),
        )
    }

    static TOOLS: LazyLock<Vec<Tool>> = LazyLock::new(|| {
        vec![
            def::<DelegateStartArgs>(
                "delegate_start",
                "Start a delegated Gemini Web task in gateway-supervised suspend-on-approval mode and return its task_id immediately.",
                false,
            ),
            def::<DelegateWaitArgs>(
                "delegate_wait",
                "Wait up to timeout_sec (default 45s) for a delegated task to complete, pause on human approval / tool budget, or advance seq without terminating suspended tasks.",
                true,
            ),
            def::<DelegateStatusArgs>(
                "delegate_status",
                "Read the factual status, web_state, can_resume, can_continue, recommended_action, approval_card, and optional tab leases for a task.",
                true,
            ),
            def::<DelegateNudgeArgs>(
                "delegate_nudge",
                "Send a follow-up nudge into an active supervised Gemini Web chat tab (e.g. when paused on tool budget or unreported).",
                false,
            ),
            def::<DelegateCancelArgs>(
                "delegate_cancel",
                "Cancel an active delegated task cleanly (arming revocation barrier, stopping generation, and releasing tab leases).",
                false,
            ),
        ]
    });
    TOOLS.clone()
}

fn json_tool_result(value: Value) -> CallToolResponse {
    let is_error = value.get("ok").and_then(Value::as_bool) == Some(false);
    let text = serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".to_owned());
    let content = vec![ContentBlock::text(text)];
    if is_error {
        CallToolResult::error(content).into()
    } else {
        CallToolResult::success(content).into()
    }
}

fn parse_args<T: for<'de> Deserialize<'de>>(params: CallToolRequestParams) -> Result<T, McpError> {
    let value = Value::Object(params.arguments.unwrap_or_default());
    serde_json::from_value(value).map_err(|err| McpError::invalid_params(err.to_string(), None))
}

impl ServerHandler for McpControlServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_protocol_version(ProtocolVersion::V_2025_11_25)
            .with_server_info(Implementation::new(
                "geminix-mcp-control",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(CONTROL_INSTRUCTIONS)
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Owned(vec![
            ProtocolVersion::V_2025_11_25,
            ProtocolVersion::V_2025_03_26,
        ])
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(control_tool_definitions()))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        control_tool_definitions()
            .into_iter()
            .find(|tool| tool.name == name)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let started = std::time::Instant::now();
        let name = request.name.clone();
        tracing::debug!(
            tool = %name,
            port = self.default_port,
            "dispatching mcp-control tool"
        );
        let value = match name.as_ref() {
            "delegate_start" => self.handle_start(parse_args(request)?).await,
            "delegate_wait" => self.handle_wait(parse_args(request)?).await,
            "delegate_status" => self.handle_status(parse_args(request)?).await,
            "delegate_nudge" => self.handle_nudge(parse_args(request)?).await,
            "delegate_cancel" => self.handle_cancel(parse_args(request)?).await,
            other => {
                tracing::warn!(tool = %other, "unknown mcp-control tool requested");
                return Err(McpError::invalid_params(
                    format!("unknown control-plane tool: {other}"),
                    None,
                ));
            }
        };
        tracing::info!(
            tool = %name,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "mcp-control tool completed"
        );
        Ok(json_tool_result(value))
    }
}

pub(super) async fn run_mcp_control(port: u16, config: AppConfig) -> i32 {
    tracing::info!(port, "starting geminix mcp-control stdio MCP server");
    let server = McpControlServer::new_with_config(port, config);
    let running = match server.serve(rmcp::transport::io::stdio()).await {
        Ok(service) => service,
        Err(err) => {
            tracing::error!(port, error = %err, "geminix mcp-control failed to start stdio MCP server");
            return 1;
        }
    };
    if let Err(err) = running.waiting().await {
        tracing::error!(port, error = %err, "geminix mcp-control server error");
        return 1;
    }
    0
}
