use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use rmcp::{ErrorData as McpError, RoleServer, ServerHandler, model::*, service::RequestContext};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use tokio_util::sync::CancellationToken;

use crate::config::{AppConfig, FileOpsConfig, LimitsConfig};
use crate::exec::AllowlistExecutor;
pub use crate::git_diff::GitDiffArgs;
use crate::guard::{ExecutionGuard, HARD_TIMEOUT_MS, MAX_GUARD_TIMEOUT_MS};
use crate::paths::AppPaths;
use crate::redact::{RedactionConfig, Redactor};
use crate::sandbox::{ReadRoot, ReadRootSpec, SandboxPath};
use crate::snapshot::SnapshotManager;
use crate::state::WorkspaceLedger;
use crate::task_bus::{ReportStatus, TaskBus};
use crate::workspace::{WorkspaceEntry, WorkspaceRegistry};
use crate::write_fence::WriteFence;

mod args;
mod context_files;
mod exec_delegate;
mod file_ops;
mod helpers;
mod patch;
mod read;
#[cfg(test)]
mod tests;

pub use args::*;
pub use file_ops::{MAX_COPY_BYTES, MAX_COPY_FILES, MAX_OPS_PER_CALL};
pub(crate) use helpers::{reject_reserved, reject_reserved_with_mode};
pub const TOOL_RESPONSE_BYTES: usize = crate::config::DEFAULT_RESPONSE_BYTES;
const MUTATION_RESPONSE_BYTES: usize = 32 * 1024;
const TRUNCATED: &str =
    "\n[output truncated at configured byte limit; narrow the requested range/subpath]";
const EXCLUDED: &[&str] = &[".git", "target", "node_modules"];
type ToolError = Box<dyn std::error::Error + Send + Sync>;
type ToolResult<T> = Result<T, ToolError>;

pub const SERVER_INSTRUCTIONS: &str = "This MCP server provides path-checked tools for local workspace(s). Start with workspace_snapshot or code_outline, then code_search and batch_read. Follow BATCH_READ_TRUNCATION JSON remaining line ranges for continuation; read-only output defaults to 96 KiB (configurable). When multiple workspaces are registered, pass optional workspace=\"<name>\" on any workspace tool (omitted targets the default workspace). Use git_diff for full per-file working-tree/staged/base-ref patches. Combine text edits into safe_patch with optional verify='<preset>' using a read-only preset configured in config.toml; use file_ops to batch mkdir, move, or copy files and directories (including binary assets like images, optionally across registered workspaces with from_workspace/to_workspace and dry_run=true); rollback_last only undoes snapshotted patches, NOT file_ops or commands. scoped_exec remains a no-shell allowlist (with optional workspace-relative subpath). shell_exec is unrestricted OS shell access (bash/sh), not a sandbox: obtain approval, avoid secrets in commands (logged locally), and inspect exit_code/timed_out/cancelled and the retained output tail.";

pub const DELEGATE_INSTRUCTIONS: &str = " Delegation mode is enabled: call get_pending_task to read the active delegated task and follow its completion instructions.";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ToolOptions {
    pub allow_shell_exec: bool,
    pub enable_delegate: bool,
    pub allow_read_image: bool,
}

const MAX_SCHEMA_DEPTH: usize = 16;

/// Normalize `schemars` Draft 2020-12 output into a flat, single-type JSON Schema
/// compatible with Gemini Web Connected Apps `FunctionDeclaration` compilation:
/// - strips root `$schema` and schema-level `title` metadata,
/// - inlines `$defs` / `$ref` (preserving field-level `description` / `default`),
/// - collapses optional nullable unions (`type: ["T", "null"]` and `anyOf`/`oneOf: [X, {type: "null"}]`),
/// - removes Rust-specific integer `format` annotations (`uint*`, `int8`, `int16`, `int`).
pub(crate) fn normalize_mcp_input_schema(schema: &mut serde_json::Value) {
    let defs = schema
        .as_object_mut()
        .and_then(|root| {
            root.remove("$schema");
            root.remove("title");
            let legacy = root.remove("definitions");
            let modern = root.remove("$defs");
            match (legacy, modern) {
                (
                    Some(serde_json::Value::Object(mut base)),
                    Some(serde_json::Value::Object(ext)),
                ) => {
                    base.extend(ext);
                    Some(base)
                }
                (_, Some(serde_json::Value::Object(map)))
                | (Some(serde_json::Value::Object(map)), _) => Some(map),
                _ => None,
            }
        })
        .unwrap_or_default();
    normalize_schema_node(schema, &defs, false, 0);
}

fn is_null_branch(node: &serde_json::Value) -> bool {
    node.as_object().is_some_and(|obj| {
        obj.get("type").and_then(serde_json::Value::as_str) == Some("null")
            && obj.keys().all(|k| k == "type")
    })
}

fn replace_preserving_metadata(node: &mut serde_json::Value, mut replacement: serde_json::Value) {
    if let (Some(prev), Some(next)) = (node.as_object(), replacement.as_object_mut()) {
        for key in ["description", "default"] {
            if let Some(val) = prev.get(key) {
                next.insert(key.to_owned(), val.clone());
            }
        }
    }
    *node = replacement;
}

fn normalize_schema_node(
    node: &mut serde_json::Value,
    defs: &serde_json::Map<String, serde_json::Value>,
    is_required: bool,
    depth: usize,
) {
    if depth > MAX_SCHEMA_DEPTH {
        return;
    }
    if matches!(node, serde_json::Value::Bool(true)) {
        *node = serde_json::json!({ "type": "object" });
        return;
    }

    if let Some(ref_target) = node
        .as_object()
        .and_then(|obj| obj.get("$ref"))
        .and_then(serde_json::Value::as_str)
        .and_then(|s| {
            s.strip_prefix("#/$defs/")
                .or_else(|| s.strip_prefix("#/definitions/"))
        })
        .map(str::to_owned)
        && let Some(resolved) = defs.get(&ref_target).cloned()
    {
        replace_preserving_metadata(node, resolved);
        normalize_schema_node(node, defs, is_required, depth + 1);
        return;
    }

    if !is_required {
        for union_key in ["anyOf", "oneOf"] {
            let collapsed = node
                .as_object()
                .and_then(|obj| obj.get(union_key))
                .and_then(serde_json::Value::as_array)
                .and_then(|branches| {
                    let non_null: Vec<&serde_json::Value> = branches
                        .iter()
                        .filter(|branch| !is_null_branch(branch))
                        .collect();
                    (non_null.len() < branches.len() && non_null.len() == 1)
                        .then(|| non_null[0].clone())
                });
            if let Some(single) = collapsed {
                replace_preserving_metadata(node, single);
                normalize_schema_node(node, defs, is_required, depth + 1);
                return;
            }
        }
    }

    let Some(obj) = node.as_object_mut() else {
        return;
    };
    obj.remove("title");

    if !is_required && let Some(types) = obj.get("type").and_then(serde_json::Value::as_array) {
        let non_null: Vec<&str> = types
            .iter()
            .filter_map(serde_json::Value::as_str)
            .filter(|t| *t != "null")
            .collect();
        if non_null.len() == 1 && non_null.len() < types.len() {
            obj.insert(
                "type".into(),
                serde_json::Value::String(non_null[0].to_owned()),
            );
        }
    }

    if let Some(fmt) = obj.get("format").and_then(serde_json::Value::as_str)
        && (fmt.starts_with("uint") || matches!(fmt, "int" | "int8" | "int16"))
    {
        obj.remove("format");
    }

    let required_fields: Vec<String> = obj
        .get("required")
        .and_then(serde_json::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    if let Some(props) = obj
        .get_mut("properties")
        .and_then(serde_json::Value::as_object_mut)
    {
        for (prop_name, prop_schema) in props.iter_mut() {
            let prop_required = required_fields.iter().any(|r| r == prop_name);
            normalize_schema_node(prop_schema, defs, prop_required, depth + 1);
        }
    }
    if let Some(items) = obj.get_mut("items") {
        match items {
            serde_json::Value::Array(arr) => {
                for item in arr {
                    normalize_schema_node(item, defs, true, depth + 1);
                }
            }
            other => normalize_schema_node(other, defs, true, depth + 1),
        }
    }
    if let Some(add_props) = obj.get_mut("additionalProperties")
        && add_props.is_object()
    {
        normalize_schema_node(add_props, defs, false, depth + 1);
    }
    for key in ["anyOf", "oneOf", "allOf"] {
        if let Some(arr) = obj.get_mut(key).and_then(serde_json::Value::as_array_mut) {
            for branch in arr {
                normalize_schema_node(branch, defs, is_required, depth + 1);
            }
        }
    }
}

fn build_input_schema<A: JsonSchema>(with_workspace: bool) -> JsonObject {
    let mut schema = schemars::schema_for!(A).to_value();
    if with_workspace
        && let Some(props) = schema
            .get_mut("properties")
            .and_then(serde_json::Value::as_object_mut)
    {
        props.insert(
            "workspace".to_owned(),
            serde_json::json!({
                "description": "Optional registered workspace alias to target (defaults to the primary workspace).",
                "type": "string"
            }),
        );
    }
    normalize_mcp_input_schema(&mut schema);
    schema
        .as_object()
        .expect("argument schema is an object")
        .clone()
}

impl ToolOptions {
    pub fn with_shell_exec(allow_shell_exec: bool) -> Self {
        Self {
            allow_shell_exec,
            enable_delegate: false,
            allow_read_image: false,
        }
    }

    pub fn definitions(self) -> Vec<Tool> {
        fn definition<A: JsonSchema>(
            name: &'static str,
            description: &'static str,
            read_only: bool,
        ) -> Tool {
            Tool::new(name, description, build_input_schema::<A>(true)).with_annotations(
                ToolAnnotations::new()
                    .read_only(read_only)
                    .destructive(!read_only),
            )
        }
        static DEFINITIONS: LazyLock<Vec<Tool>> = LazyLock::new(|| {
            vec![
                definition::<WorkspaceSnapshotArgs>(
                    "workspace_snapshot",
                    "Read a bounded workspace tree, scoped git status/diff and recent workspace ledger.",
                    true,
                ),
                definition::<CodeOutlineArgs>(
                    "code_outline",
                    "Read Rust (.rs) and TypeScript/TSX top-level types, functions, exported function components and class methods with 1-based source lines; no bodies. Skips .d.ts, dist and node_modules.",
                    true,
                ),
                definition::<CodeSearchArgs>(
                    "code_search",
                    "Search workspace text by regex, optional glob/subpath and bounded context; default response cap 96 KiB, configurable via [limits] max_response_size.",
                    true,
                ),
                definition::<BatchReadArgs>(
                    "batch_read",
                    "Read up to 8 targeted file fragments with 1-based inclusive line ranges. Default 96 KiB (configurable); truncation preserves complete lines and ends with BATCH_READ_TRUNCATION JSON listing every unread path, last_output_line and remaining_start_line/remaining_end_line for exact continuation.",
                    true,
                ),
                definition::<GitDiffArgs>(
                    "git_diff",
                    "Read a unified Git diff filtered by literal workspace-relative paths. staged defaults false; optional base_ref commit, context_lines default 3, max_bytes defaults to configured 96 KiB. Includes truncation file/hunk location and an untracked-file notice; no external diff/textconv.",
                    true,
                ),
                definition::<SafePatchArgs>(
                    "safe_patch",
                    "Apply exact-match edits to existing files or create new files with create=true (requires empty old_str, omitted expect, and non-existent target), with a recovery snapshot and unified diff; optionally set verify='<preset>' to run a read-only verification preset from config.toml. A failed verification keeps edits for rollback_last.",
                    false,
                ),
                definition::<FileOpsArgs>(
                    "file_ops",
                    "Batch path-checked filesystem operations (mkdir, move, copy) for files (including binary assets) and directories within or across registered workspaces (via optional from_workspace/to_workspace). Validates the full batch before writing (supports dry_run=true), blocks symlinks, reserved dirs (.git/target/node_modules), sensitive files, and silent overwrites (overwrite defaults false, file-to-file only). Copy budget defaults to 256 files / 128 MiB per call (configurable in config.toml); not undone by rollback_last.",
                    false,
                ),
                definition::<ScopedExecArgs>(
                    "scoped_exec",
                    "Run a configured allowlist preset without a shell; accepts only permitted arguments, optional workspace-relative subpath, and bounded execution/output.",
                    false,
                ),
                definition::<ShellExecArgs>(
                    "shell_exec",
                    "Execute an unrestricted shell command (NOT an OS sandbox, no rollback). command required; optional workspace-relative subpath; shell sh (default); timeout_ms default 60000, maximum 300000. Linux/Unix UTF-8; entire process group terminated on timeout/cancel. Returns JSON exit_code/stdout/stderr/duration_ms/timed_out/cancelled. Each stream keeps 8 KiB head + 56 KiB tail and marks omitted bytes; command/result recorded in workspace ledger.",
                    false,
                ),
                definition::<RollbackLastArgs>(
                    "rollback_last",
                    "Restore the most recent recovery snapshot or a specified snapshot_id, restoring modified files' contents and permissions and removing files created by that patch. The previous compiler check becomes stale.",
                    false,
                ),
            ]
        });
        let mut tools = DEFINITIONS.clone();
        if !self.allow_shell_exec {
            // Safe-by-default: omit shell_exec entirely unless explicitly enabled.
            tools.retain(|tool| tool.name != "shell_exec");
        }
        if self.enable_delegate {
            static DELEGATE_DEFINITIONS: LazyLock<Vec<Tool>> = LazyLock::new(|| {
                let get_tool = Tool::new(
                    "get_pending_task",
                    "Read the currently pending delegated task specification, constraints, acceptance criteria and context files. Pure read-only.",
                    build_input_schema::<GetPendingTaskArgs>(false),
                )
                .with_annotations(
                    ToolAnnotations::new()
                        .read_only(true)
                        .destructive(false)
                        .idempotent(true),
                );

                let report_tool = Tool::new(
                    "report_task_done",
                    "Report completion, failure, or clarifying questions for build, test, or untemplated delegated tasks. When acceptance_commands are configured, pass acceptance_attempt (default 1, or the returned next_acceptance_attempt after fixing a failure).",
                    build_input_schema::<ReportTaskDoneArgs>(false),
                )
                .with_annotations(
                    ToolAnnotations::new()
                        .read_only(false)
                        .destructive(false)
                        .idempotent(true),
                );
                vec![get_tool, report_tool]
            });
            tools.extend(DELEGATE_DEFINITIONS.iter().cloned());
        }
        if self.allow_read_image {
            static READ_IMAGE_DEFINITION: LazyLock<Tool> = LazyLock::new(|| {
                Tool::new(
                    "read_image",
                    "Read a local PNG, JPEG, WebP, or GIF image file (inside workspace root or configured @alias extra_read_roots) and return metadata plus image content. Bypasses max_response_size; capped by max_bytes (default 2 MiB, max configurable via [limits] max_image_size, default 8 MiB).",
                    build_input_schema::<ReadImageArgs>(true),
                )
                .with_annotations(
                    ToolAnnotations::new()
                        .read_only(true)
                        .destructive(false)
                        .idempotent(true)
                        .open_world(false),
                )
            });
            tools.push(READ_IMAGE_DEFINITION.clone());
        }
        tools
    }
}

/// Every stateless HTTP request shares the same workspace registry, per-workspace mutation locks, and execution guard.
#[derive(Clone)]
pub struct McpServer {
    registry: WorkspaceRegistry,
    guard: ExecutionGuard,
    next_call: Arc<AtomicU64>,
    allow_shell_exec: bool,
    enable_delegate: bool,
    allow_read_image: bool,
}

#[derive(Clone, Debug, Default)]
pub(super) struct TaskBinding {
    pub(super) task_id: Option<String>,
    pub(super) exec_token: Option<String>,
}

struct HeartbeatGuard {
    bus: Arc<TaskBus>,
    tool_name: String,
    task_id: Option<String>,
    started: std::time::Instant,
    finished: bool,
}

impl HeartbeatGuard {
    fn start(bus: Arc<TaskBus>, tool_name: String, task_id: Option<String>) -> Self {
        bus.on_tool_start(&tool_name, task_id.clone());
        Self {
            bus,
            tool_name,
            task_id,
            started: std::time::Instant::now(),
            finished: false,
        }
    }
    fn finish(mut self, ok: bool) {
        self.finished = true;
        self.bus.on_tool_finish(
            &self.tool_name,
            self.task_id.clone(),
            ok,
            self.started.elapsed().as_millis() as u64,
        );
    }
}

impl Drop for HeartbeatGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.bus.on_tool_finish(
                &self.tool_name,
                self.task_id.clone(),
                false,
                self.started.elapsed().as_millis() as u64,
            );
        }
    }
}

struct ActiveCall {
    guard: ExecutionGuard,
    id: String,
    cancel: CancellationToken,
}

impl Drop for ActiveCall {
    fn drop(&mut self) {
        // Also runs if rmcp drops the handler future; do not leak registry entries
        // or leave a detached verifier running after its HTTP call has gone away.
        self.cancel.cancel();
        self.guard.remove(&self.id);
    }
}

impl McpServer {
    pub fn new(core: AgentTools, guard: ExecutionGuard) -> Self {
        let allow_shell_exec = core.allow_shell_exec();
        let enable_delegate = core.enable_delegate();
        let allow_read_image = core.allow_read_image();
        Self {
            registry: WorkspaceRegistry::from_single(core),
            guard,
            next_call: Arc::new(AtomicU64::new(1)),
            allow_shell_exec,
            enable_delegate,
            allow_read_image,
        }
    }

    pub fn from_registry(
        registry: WorkspaceRegistry,
        guard: ExecutionGuard,
        options: ToolOptions,
    ) -> Self {
        Self {
            registry,
            guard,
            next_call: Arc::new(AtomicU64::new(1)),
            allow_shell_exec: options.allow_shell_exec,
            enable_delegate: options.enable_delegate,
            allow_read_image: options.allow_read_image,
        }
    }

    pub fn registry(&self) -> &WorkspaceRegistry {
        &self.registry
    }

    pub fn core(&self) -> Arc<AgentTools> {
        self.registry.default_tools()
    }

    pub fn execution_guard(&self) -> ExecutionGuard {
        self.guard.clone()
    }

    /// Whether this server advertises and permits the `shell_exec` tool.
    pub fn allow_shell_exec(&self) -> bool {
        self.allow_shell_exec
    }

    /// Whether this server advertises and permits delegation task bus tools.
    pub fn enable_delegate(&self) -> bool {
        self.enable_delegate
    }

    /// Whether this server advertises and permits the `read_image` tool.
    pub fn allow_read_image(&self) -> bool {
        self.allow_read_image
    }

    pub fn tool_options(&self) -> ToolOptions {
        ToolOptions {
            allow_shell_exec: self.allow_shell_exec,
            enable_delegate: self.enable_delegate,
            allow_read_image: self.allow_read_image,
        }
    }

    pub fn task_bus(&self) -> Option<Arc<TaskBus>> {
        self.core().task_bus()
    }

    pub fn ledger_summary(&self) -> String {
        self.core().ledger_summary()
    }

    pub fn root(&self) -> PathBuf {
        self.core().root().to_path_buf()
    }

    async fn guarded_call(
        &self,
        mut request: CallToolRequestParams,
        client_cancel: CancellationToken,
    ) -> Result<CallToolResponse, McpError> {
        if request.name == "shell_exec" && !self.allow_shell_exec {
            return Err(McpError::new(
                ErrorCode::METHOD_NOT_FOUND,
                "shell_exec is disabled in safe mode; restart with --enable-shell-exec or set allow_shell_exec = true",
                None,
            ));
        }
        if matches!(
            request.name.as_ref(),
            "get_pending_task" | "report_task_done"
        ) && !self.enable_delegate
        {
            return Err(McpError::new(
                ErrorCode::METHOD_NOT_FOUND,
                "delegate tools are disabled; restart with --enable-delegate or set enable_delegate = true",
                None,
            ));
        }
        if request.name == "read_image" && !self.allow_read_image {
            return Err(McpError::new(
                ErrorCode::METHOD_NOT_FOUND,
                "read_image is disabled; restart with --enable-read-image or set allow_read_image = true",
                None,
            ));
        }
        if !self
            .tool_options()
            .definitions()
            .iter()
            .any(|tool| tool.name == request.name)
        {
            return Err(McpError::new(
                ErrorCode::METHOD_NOT_FOUND,
                "unknown tool",
                None,
            ));
        }
        let is_shell = request.name == "shell_exec";
        let uses_json = matches!(
            request.name.as_ref(),
            "shell_exec" | "get_pending_task" | "report_task_done"
        );
        let requested_workspace = extract_workspace(&mut request)?;
        let binding = extract_task_binding(&mut request)?;
        let (workspace_name, core) = match self.registry.get(requested_workspace.as_deref()) {
            Ok(resolved) => resolved,
            Err(err) => {
                let failure = ToolOutput::failure(&err, uses_json);
                return Ok(CallToolResult::error(failure.content).into());
            }
        };
        let workspaces_snapshot = self.registry.list();
        let heartbeat_task_id = match core.task_bus() {
            Some(bus) => {
                if request.name == "get_pending_task" {
                    if let Some(token) = binding.exec_token.as_deref()
                        && let Err(err) = bus.validate_call_binding(
                            binding.task_id.as_deref(),
                            Some(token),
                            false,
                        )
                    {
                        let failure = ToolOutput::failure(&err, uses_json);
                        return Ok(CallToolResult::error(failure.content).into());
                    }
                    binding.task_id.clone().or_else(|| bus.active_task_id())
                } else {
                    let allow_idempotent_completed = request.name == "report_task_done"
                        && request
                            .arguments
                            .as_ref()
                            .and_then(|a| a.get("status"))
                            .and_then(|v| v.as_str())
                            == Some("completed");
                    match bus.validate_call_binding(
                        binding.task_id.as_deref(),
                        binding.exec_token.as_deref(),
                        allow_idempotent_completed,
                    ) {
                        Ok(resolved) => resolved,
                        Err(err) => {
                            let failure = ToolOutput::failure(&err, uses_json);
                            return Ok(CallToolResult::error(failure.content).into());
                        }
                    }
                }
            }
            None => {
                if binding.task_id.is_some() || binding.exec_token.is_some() {
                    let failure = ToolOutput::failure(
                        "delegate task bus is not enabled for task binding",
                        uses_json,
                    );
                    return Ok(CallToolResult::error(failure.content).into());
                }
                None
            }
        };
        let heartbeat = core
            .task_bus()
            .map(|bus| HeartbeatGuard::start(bus, request.name.to_string(), heartbeat_task_id));
        // JSON-RPC request IDs can be reused by different stateless clients.
        let started = std::time::Instant::now();
        let tool_name = request.name.to_string();
        let log_workspace = workspace_name.clone();
        tracing::debug!(tool = %tool_name, workspace = %log_workspace, "dispatching MCP tool");
        let id = format!("tool-{}", self.next_call.fetch_add(1, Ordering::Relaxed));
        let cancel = client_cancel.child_token();
        let _active = ActiveCall {
            guard: self.guard.clone(),
            id: id.clone(),
            cancel: cancel.clone(),
        };
        let worker_cancel = cancel.clone();
        let runtime = tokio::runtime::Handle::current();
        let timeout_ms = if is_shell {
            // The process deadline starts after acquiring the mutation lock.
            // Reserve cleanup time without extending other tools' 20s contract.
            request
                .arguments
                .as_ref()
                .and_then(|a| a.get("timeout_ms"))
                .and_then(|v| v.as_u64())
                .filter(|&ms| ms > 0)
                .unwrap_or(core.limits.shell_timeout_ms)
                .min(crate::shell::MAX_TIMEOUT_MS)
                .saturating_add(5_000)
        } else if request.name == "report_task_done" {
            let parsed = request.arguments.clone().and_then(|a| {
                serde_json::from_value::<ReportTaskDoneArgs>(serde_json::Value::Object(a)).ok()
            });
            if let Some(args) = parsed
                && args.status == ReportStatus::Completed
                && let Some(bus) = core.task_bus()
                && let Ok(snap) = bus.get_task(&args.task_id)
                && !snap.task.acceptance_commands.is_empty()
            {
                acceptance_guard_timeout_ms(
                    snap.task.acceptance_timeout_sec,
                    snap.task.acceptance_commands.len(),
                )
            } else {
                HARD_TIMEOUT_MS
            }
        } else if request.name == "file_ops" {
            let scaled = if core.file_ops.max_copy_bytes()
                > crate::config::DEFAULT_FILE_OPS_MAX_COPY_BYTES
            {
                MAX_GUARD_TIMEOUT_MS
            } else {
                core.max_exec_timeout_ms().saturating_add(2_000)
            };
            scaled.clamp(HARD_TIMEOUT_MS, MAX_GUARD_TIMEOUT_MS)
        } else if matches!(
            request.name.as_ref(),
            "scoped_exec" | "safe_patch" | "git_diff"
        ) {
            core.max_exec_timeout_ms()
                .saturating_add(2_000)
                .clamp(HARD_TIMEOUT_MS, MAX_GUARD_TIMEOUT_MS)
        } else {
            HARD_TIMEOUT_MS
        };
        let registry = self.registry.clone();
        let output = self.guard.run_with_limit(id, timeout_ms, async move {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Ok(ToolOutput::failure("execution was cancelled", uses_json)),
                output = async move {
                    // Filesystem/AST work must not block the timer or /abort on
                    // a Tokio runtime thread. Blocking I/O cancellation remains
                    // cooperative; commit's non-awaiting atomic section finishes
                    // consistently rather than being interrupted mid-rename.
                    tokio::task::spawn_blocking(move || runtime.block_on(async move {
                        if is_shell {
                            // Let the supervised process handle cancellation and
                            // persist its final audit record even if HTTP drops.
                            return dispatch_tool(core, &registry, &workspace_name, &workspaces_snapshot, request, binding, worker_cancel).await;
                        }
                        tokio::select! {
                            biased;
                            _ = worker_cancel.cancelled() => Ok(ToolOutput::failure("execution was cancelled", uses_json)),
                            output = dispatch_tool(core, &registry, &workspace_name, &workspaces_snapshot, request, binding, worker_cancel.clone()) => output,
                        }
                    })).await.map_err(|_| McpError::internal_error("tool worker failed", None))?
                } => output,
            }
        }).await;
        let tool_output = match output {
            Ok(res) => res?,
            Err(error) => {
                tracing::warn!(
                    tool = %tool_name,
                    workspace = %log_workspace,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    error = %error,
                    "MCP tool guard interrupted call"
                );
                ToolOutput::failure(
                    &format!("{error}; inspect workspace_snapshot before retrying a mutation"),
                    uses_json,
                )
            }
        };
        if let Some(hb) = heartbeat {
            hb.finish(!tool_output.is_error);
        }
        let elapsed_ms = started.elapsed().as_millis() as u64;
        if tool_output.is_error {
            tracing::warn!(
                tool = %tool_name,
                workspace = %log_workspace,
                elapsed_ms,
                "MCP tool returned error"
            );
        } else {
            tracing::info!(
                tool = %tool_name,
                workspace = %log_workspace,
                elapsed_ms,
                "MCP tool completed"
            );
        }
        let result = if tool_output.is_error {
            CallToolResult::error(tool_output.content)
        } else {
            CallToolResult::success(tool_output.content)
        };
        Ok(result.into())
    }
}

struct ToolOutput {
    content: Vec<ContentBlock>,
    is_error: bool,
}

impl ToolOutput {
    fn failure(message: &str, json: bool) -> Self {
        if json {
            Self::json(serde_json::json!({ "error": message }).to_string())
        } else {
            Self::text(format!("[ERROR] {message}"))
        }
    }

    fn json(text: String) -> Self {
        let mut output = Self::text(text);
        output.is_error |= output
            .content
            .first()
            .and_then(|block| block.as_text())
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text.text).ok())
            .is_some_and(|value| value["error"].is_string());
        output
    }

    fn text(text: String) -> Self {
        let is_error = text.starts_with("[ERROR]");
        Self {
            content: vec![ContentBlock::text(text)],
            is_error,
        }
    }

    fn blocks(result: ToolResult<Vec<ContentBlock>>) -> Self {
        match result {
            Ok(content) => Self {
                content,
                is_error: false,
            },
            Err(error) => Self::text(format!("[ERROR] {error}")),
        }
    }
}

/// Text tool output after redaction and before the response byte budget.
#[derive(Debug)]
pub(crate) struct ToolText {
    pub text: String,
    /// Secrets the redaction shield removed from the raw output.
    pub redacted: usize,
}

impl From<String> for ToolText {
    fn from(text: String) -> Self {
        Self { text, redacted: 0 }
    }
}

/// The redaction notice is a second content block, never a suffix appended to
/// structured text such as a BATCH_READ_TRUNCATION footer.
fn text_output(output: ToolText) -> ToolOutput {
    let is_error = output.text.starts_with("[ERROR]");
    let mut content = vec![ContentBlock::text(output.text)];
    if output.redacted > 0 {
        content.push(ContentBlock::text(format!(
            "[redacted {} secret(s)]",
            output.redacted
        )));
    }
    ToolOutput { content, is_error }
}

fn acceptance_guard_timeout_ms(acceptance_timeout_sec: u64, cmd_count: usize) -> u64 {
    acceptance_timeout_sec
        .saturating_mul(cmd_count as u64)
        .saturating_add(30)
        .min(3600)
        .saturating_mul(1000)
}

fn extract_optional_string(
    map: &mut JsonObject,
    key: &str,
    remove: bool,
) -> Result<Option<String>, McpError> {
    let value = if remove {
        map.remove(key)
    } else {
        map.get(key).cloned()
    };
    match value {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(McpError::invalid_params(
            format!("{key} must be a string"),
            None,
        )),
    }
}

fn extract_workspace(request: &mut CallToolRequestParams) -> Result<Option<String>, McpError> {
    let Some(map) = request.arguments.as_mut() else {
        return Ok(None);
    };
    extract_optional_string(map, "workspace", true)
}

fn extract_task_binding(request: &mut CallToolRequestParams) -> Result<TaskBinding, McpError> {
    let Some(map) = request.arguments.as_mut() else {
        return Ok(TaskBinding::default());
    };
    let exec_token = extract_optional_string(map, "exec_token", true)?;
    let is_delegate_tool = matches!(
        request.name.as_ref(),
        "get_pending_task" | "report_task_done"
    );
    let task_id = if is_delegate_tool {
        let primary = extract_optional_string(map, "task_id", false)?;
        let fallback = extract_optional_string(map, "_task_id", true)?;
        primary.or(fallback)
    } else {
        let primary = extract_optional_string(map, "task_id", true)?;
        let fallback = extract_optional_string(map, "_task_id", true)?;
        primary.or(fallback)
    };
    Ok(TaskBinding {
        task_id,
        exec_token,
    })
}

fn arguments<A: DeserializeOwned>(arguments: Option<JsonObject>) -> Result<A, McpError> {
    serde_json::from_value(serde_json::Value::Object(arguments.unwrap_or_default()))
        .map_err(|error| McpError::invalid_params(error.to_string(), None))
}

async fn dispatch_tool(
    core: Arc<AgentTools>,
    registry: &WorkspaceRegistry,
    workspace_name: &str,
    workspaces: &[WorkspaceEntry],
    request: CallToolRequestParams,
    binding: TaskBinding,
    cancel: CancellationToken,
) -> Result<ToolOutput, McpError> {
    let args = request.arguments;
    Ok(match request.name.as_ref() {
        "workspace_snapshot" => {
            let mut result = core
                .workspace_snapshot_inner(arguments(args)?, &cancel)
                .await;
            if workspaces.len() > 1
                && let Ok(ref mut out) = result
            {
                let list = workspaces
                    .iter()
                    .map(|ws| {
                        if ws.is_default {
                            format!("{} (default)", ws.name)
                        } else {
                            ws.name.clone()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                out.text = format!(
                    "[WORKSPACES] active={workspace_name}; available: {list}\n{}",
                    out.text
                );
            }
            text_output(core.bounded_text(result))
        }
        "code_outline" => {
            text_output(core.bounded_text(core.code_outline_inner(arguments(args)?, &cancel)))
        }
        "code_search" => {
            text_output(core.bounded_text(core.code_search_inner(arguments(args)?, &cancel)))
        }
        "batch_read" => {
            text_output(core.bounded_text(core.batch_read_inner(arguments(args)?, &cancel)))
        }
        "read_image" => ToolOutput::blocks(core.read_image_inner(arguments(args)?, &cancel)),
        "git_diff" => text_output(core.git_diff_inner(arguments(args)?, cancel).await),
        "shell_exec" => ToolOutput::json(
            core.shell_exec_bound(arguments(args)?, &binding, cancel)
                .await,
        ),
        "safe_patch" => text_output(
            core.bounded_mutation_text(
                core.safe_patch_inner(arguments(args)?, &binding, cancel)
                    .await,
            ),
        ),
        "file_ops" => text_output(
            core.bounded_mutation_text(
                file_ops::execute_file_ops(
                    registry,
                    workspace_name,
                    arguments(args)?,
                    &binding,
                    cancel,
                )
                .await,
            ),
        ),
        "scoped_exec" => text_output(
            core.bounded_mutation_text(
                core.scoped_exec_inner(arguments(args)?, &binding, cancel)
                    .await,
            ),
        ),
        "rollback_last" => {
            ToolOutput::text(core.rollback_last_bound(arguments(args)?, &binding).await)
        }
        "get_pending_task" => ToolOutput::json(core.get_pending_task(arguments(args)?)),
        "report_task_done" => ToolOutput::json(
            core.report_task_done_bound(arguments(args)?, binding.exec_token.as_deref(), cancel)
                .await,
        ),
        _ => {
            return Err(McpError::new(
                ErrorCode::METHOD_NOT_FOUND,
                "unknown tool",
                None,
            ));
        }
    })
}

impl ServerHandler for McpServer {
    fn get_info(&self) -> ServerConfig {
        let mut instructions = if self.allow_shell_exec {
            format!("{SERVER_INSTRUCTIONS} [full mode: shell_exec enabled]")
        } else {
            format!("{SERVER_INSTRUCTIONS} [safe mode: shell_exec disabled]")
        };
        if self.enable_delegate {
            instructions.push_str(DELEGATE_INSTRUCTIONS);
        }
        let core = self.core();
        if let Some(branch) = &core.isolation_branch {
            instructions.push_str(&format!(
                " [isolated workspace: {branch}; workspace paths refer to the temporary checkout]"
            ));
        }
        if core.is_unrestricted() {
            instructions.push_str(
                " [unrestricted_fs enabled: absolute and cross-directory paths are allowed; config.toml and secret.key remain protected]",
            );
        }
        if core.redactor().is_enabled() {
            instructions.push_str(
                " [secret redaction enabled: detected secrets are replaced by [REDACTED...] placeholders in tool output; never write those placeholders back with safe_patch]",
            );
        }
        let workspaces = self.registry.list();
        if workspaces.len() > 1 {
            let list = workspaces
                .iter()
                .map(|ws| {
                    if ws.is_default {
                        format!("{} (default)", ws.name)
                    } else {
                        ws.name.clone()
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            instructions.push_str(&format!(
                " [workspaces (pass optional workspace=\"<name>\" to target any registered workspace): {list}]"
            ));
        }
        let aliases = core.read_root_aliases();
        if !aliases.is_empty() {
            instructions.push_str(&format!(
                " [extra_read_roots (read-only: read_image, batch_read, code_outline, code_search, workspace_snapshot; never writable): {}]",
                aliases.join(", ")
            ));
        }
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_protocol_version(ProtocolVersion::V_2025_11_25)
            .with_server_info(Implementation::new("geminix", env!("CARGO_PKG_VERSION")))
            .with_instructions(instructions)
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
        Ok(ListToolsResult::with_all_items(
            self.tool_options().definitions(),
        ))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.tool_options()
            .definitions()
            .into_iter()
            .find(|tool| tool.name == name)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        self.guarded_call(request, context.ct).await
    }
}

/// Transport-independent B-2 core. B-3 can share one instance for all MCP calls.
/// The mutation lock spans patch -> verify -> ledger and also serializes exec /
/// rollback. Each file is replaced atomically; a failed batch compensates all
/// files it already replaced. Snapshots remain available after a process crash.
pub struct AgentTools {
    sandbox: SandboxPath,
    snapshots: SnapshotManager,
    executor: AllowlistExecutor,
    limits: LimitsConfig,
    file_ops: FileOpsConfig,
    response_bytes: usize,
    ledger: Mutex<WorkspaceLedger>,
    mutation: tokio::sync::Mutex<()>,
    allow_shell_exec: bool,
    enable_delegate: bool,
    allow_read_image: bool,
    task_bus: Option<Arc<TaskBus>>,
    redaction_config: RedactionConfig,
    redactor: Arc<Redactor>,
    fence: WriteFence,
    isolation_branch: Option<String>,
    cargo_target_dir: Option<PathBuf>,
    retired: std::sync::atomic::AtomicBool,
    paths: AppPaths,
}

impl AgentTools {
    pub fn new(root: impl AsRef<Path>, config_path: impl AsRef<Path>) -> ToolResult<Self> {
        Self::new_with_options(root, config_path, false, Vec::new())
    }

    pub fn new_with_options(
        root: impl AsRef<Path>,
        config_path: impl AsRef<Path>,
        cli_unrestricted_fs: bool,
        protected_paths: Vec<PathBuf>,
    ) -> ToolResult<Self> {
        Self::new_with_read_options(
            root,
            config_path,
            cli_unrestricted_fs,
            protected_paths,
            Vec::new(),
            false,
        )
    }

    pub fn new_with_read_options(
        root: impl AsRef<Path>,
        config_path: impl AsRef<Path>,
        cli_unrestricted_fs: bool,
        protected_paths: Vec<PathBuf>,
        cli_read_roots: Vec<ReadRootSpec>,
        allow_broad_read_root: bool,
    ) -> ToolResult<Self> {
        let paths = AppPaths::resolve()?;
        Self::new_with_paths(
            root,
            config_path,
            cli_unrestricted_fs,
            protected_paths,
            cli_read_roots,
            allow_broad_read_root,
            &paths,
        )
    }

    pub fn new_with_paths(
        root: impl AsRef<Path>,
        config_path: impl AsRef<Path>,
        cli_unrestricted_fs: bool,
        protected_paths: Vec<PathBuf>,
        cli_read_roots: Vec<ReadRootSpec>,
        allow_broad_read_root: bool,
        paths: &AppPaths,
    ) -> ToolResult<Self> {
        let root = root.as_ref();
        let config = AppConfig::load(&config_path)?;
        let unrestricted = cli_unrestricted_fs || config.gateway.allow_unrestricted_fs;
        if !unrestricted {
            AppConfig::ensure_outside_root(root, &config_path)?;
        }
        Self::new_with_config(
            root,
            &config,
            cli_unrestricted_fs,
            protected_paths,
            cli_read_roots,
            allow_broad_read_root,
            paths,
        )
    }

    pub fn new_with_config(
        root: impl AsRef<Path>,
        config: &AppConfig,
        cli_unrestricted_fs: bool,
        protected_paths: Vec<PathBuf>,
        cli_read_roots: Vec<ReadRootSpec>,
        allow_broad_read_root: bool,
        paths: &AppPaths,
    ) -> ToolResult<Self> {
        let root = root.as_ref();
        let unrestricted = cli_unrestricted_fs || config.gateway.allow_unrestricted_fs;
        let redactor = Arc::new(Redactor::new(&config.redaction, Some(root))?);
        let fence = WriteFence::new(
            config.gateway.allowed_write_globs.clone(),
            config.gateway.forbidden_paths.clone(),
        )?;
        // Fail closed before the caller can expose any tool endpoint.
        let executor =
            AllowlistExecutor::from_config(root, config, cli_unrestricted_fs, redactor.clone())?;
        let mut combined_read_roots = config.gateway.extra_read_roots.clone();
        combined_read_roots.extend(cli_read_roots);
        let sandbox = SandboxPath::new(root)?
            .with_unrestricted(unrestricted)
            .with_allow_broad_read_root(allow_broad_read_root)
            .with_protected_paths(protected_paths.clone())
            .with_read_roots(combined_read_roots)?;
        let snapshots = SnapshotManager::with_sandbox_at(
            sandbox.clone(),
            paths.workspace_snapshots_dir(sandbox.root()),
        )
        .with_retention(config.limits.snapshot_retention);
        let ledger = WorkspaceLedger::load_at(root, paths.workspace_ledger_path(sandbox.root()))?
            .with_unrestricted(unrestricted)
            .with_protected_paths(protected_paths)
            .with_redactor(redactor.clone());
        let allow_shell_exec = config.gateway.allow_shell_exec;
        let enable_delegate = config.gateway.enable_delegate;
        let allow_read_image = config.gateway.allow_read_image;
        let task_bus = if enable_delegate {
            Some(Arc::new(
                TaskBus::load_at(root, paths.workspace_tasks_path(sandbox.root()))?
                    .with_unrestricted(unrestricted)
                    .with_redactor(redactor.clone()),
            ))
        } else {
            None
        };
        Ok(Self {
            sandbox,
            snapshots,
            executor,
            response_bytes: config.limits.max_response_bytes(),
            limits: config.limits.clone(),
            file_ops: config.file_ops,
            ledger: Mutex::new(ledger),
            mutation: tokio::sync::Mutex::new(()),
            allow_shell_exec,
            enable_delegate,
            allow_read_image,
            task_bus,
            redaction_config: config.redaction.clone(),
            redactor,
            fence,
            isolation_branch: None,
            cargo_target_dir: None,
            retired: std::sync::atomic::AtomicBool::new(false),
            paths: paths.clone(),
        })
    }

    pub fn max_exec_timeout_ms(&self) -> u64 {
        self.executor.max_timeout_ms()
    }

    pub fn limits(&self) -> &LimitsConfig {
        &self.limits
    }

    pub fn file_ops_config(&self) -> FileOpsConfig {
        self.file_ops
    }

    pub fn is_unrestricted(&self) -> bool {
        self.sandbox.is_unrestricted()
    }

    pub fn mutation_lock(&self) -> &tokio::sync::Mutex<()> {
        &self.mutation
    }

    pub fn sandbox(&self) -> &SandboxPath {
        &self.sandbox
    }

    pub fn retire(&self) {
        self.retired
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub(super) fn check_mutation_for_binding(&self, binding: &TaskBinding) -> ToolResult<()> {
        if self.retired.load(std::sync::atomic::Ordering::Acquire) {
            return Err(helpers::problem(
                "workspace changed before the tool started",
            ));
        }
        if let Some(bus) = &self.task_bus {
            bus.check_mutation_for_binding(
                self.isolation_branch.as_deref(),
                binding.task_id.as_deref(),
                binding.exec_token.as_deref(),
            )
            .map_err(helpers::problem)?;
        } else if binding.task_id.is_some() || binding.exec_token.is_some() {
            return Err(helpers::problem(
                "delegate task bus is not enabled for task binding",
            ));
        }
        Ok(())
    }

    pub fn with_task_bus(mut self, bus: Arc<TaskBus>) -> Self {
        bus.set_redactor(self.redactor.clone());
        self.task_bus = Some(bus);
        self.enable_delegate = true;
        self
    }

    pub fn with_global_task_store(mut self, path: PathBuf) -> ToolResult<Self> {
        if let Some(bus) = self.task_bus.take() {
            let bus = Arc::into_inner(bus)
                .ok_or_else(|| std::io::Error::other("task bus already shared during startup"))?;
            self.task_bus = Some(Arc::new(bus.with_global_storage(path)?));
        }
        Ok(self)
    }

    pub fn with_isolation(mut self, branch: String, cargo_target_dir: Option<PathBuf>) -> Self {
        self.isolation_branch = Some(branch);
        self.executor.set_cargo_target_dir(cargo_target_dir.clone());
        self.cargo_target_dir = cargo_target_dir;
        self
    }

    pub fn allow_shell_exec(&self) -> bool {
        self.allow_shell_exec
    }

    pub fn with_shell_exec(mut self, enabled: bool) -> Self {
        self.allow_shell_exec = enabled;
        self
    }

    pub fn enable_delegate(&self) -> bool {
        self.enable_delegate
    }

    pub fn allow_read_image(&self) -> bool {
        self.allow_read_image
    }

    pub fn with_read_image(mut self, enabled: bool) -> Self {
        self.allow_read_image = enabled;
        self
    }

    pub fn read_roots(&self) -> &[ReadRoot] {
        self.sandbox.read_roots()
    }

    pub fn protected_paths(&self) -> &[PathBuf] {
        self.sandbox.protected_paths()
    }

    pub fn read_root_aliases(&self) -> Vec<String> {
        self.sandbox.read_root_aliases()
    }

    /// Applies operator overrides on top of `[redaction]` in config.toml.
    /// `gateway_secret` (the gateway key) is erased verbatim from every
    /// output and local ledger.
    pub fn with_redaction(
        mut self,
        no_redact: bool,
        gateway_secret: Option<&str>,
    ) -> ToolResult<Self> {
        let mut redactor = self.redactor.as_ref().clone();
        if no_redact {
            redactor = redactor.with_enabled(false);
        }
        if let Some(secret) = gateway_secret {
            redactor = redactor.with_exact_secret(secret);
        }
        let redactor = Arc::new(redactor);
        self.ledger
            .lock()
            .map_err(helpers::poisoned)?
            .set_redactor(redactor.clone());
        if let Some(bus) = &self.task_bus {
            bus.set_redactor(redactor.clone());
        }
        self.redactor = redactor;
        self.executor.set_redactor(self.redactor.clone());
        Ok(self)
    }

    pub fn redactor(&self) -> &Redactor {
        &self.redactor
    }

    pub fn redaction_config(&self) -> RedactionConfig {
        let mut config = self.redaction_config.clone();
        config.enabled = self.redactor.is_enabled();
        config
    }

    pub fn write_fence(&self) -> &WriteFence {
        &self.fence
    }

    pub fn with_delegate(mut self, enabled: bool) -> ToolResult<Self> {
        self.enable_delegate = enabled;
        if enabled && self.task_bus.is_none() {
            self.task_bus = Some(Arc::new(
                TaskBus::load_at(
                    self.sandbox.root(),
                    self.paths.workspace_tasks_path(self.sandbox.root()),
                )?
                .with_unrestricted(self.sandbox.is_unrestricted())
                .with_redactor(self.redactor.clone()),
            ));
        } else if !enabled {
            self.task_bus = None;
        }
        Ok(self)
    }

    pub fn task_bus(&self) -> Option<Arc<TaskBus>> {
        self.task_bus.clone()
    }

    pub fn ledger_summary(&self) -> String {
        self.ledger
            .lock()
            .map(|ledger| ledger.render_summary())
            .unwrap_or_else(|_| "[WORKSPACE LEDGER]\n(unavailable)\n".to_owned())
    }

    pub fn root(&self) -> &Path {
        self.sandbox.root()
    }
}
