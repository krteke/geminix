use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, Permissions};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use bytesize::ByteSize;
use tempfile::NamedTempFile;
use tokio_util::sync::CancellationToken;

use super::args::{FileOp, FileOpKind, FileOpsArgs};
use super::helpers::{poisoned, problem, reject_reserved_with_mode};
use super::{AgentTools, MUTATION_RESPONSE_BYTES, TaskBinding, ToolResult, ToolText};
use crate::config::FileOpsConfig;
use crate::guard::truncate_utf8;
use crate::redact::TextKind;
use crate::workspace::WorkspaceRegistry;
use crate::write_fence::WriteFence;

pub const MAX_OPS_PER_CALL: usize = crate::config::DEFAULT_FILE_OPS_MAX_OPS;
pub const MAX_COPY_FILES: usize = crate::config::DEFAULT_FILE_OPS_MAX_COPY_FILES;
pub const MAX_COPY_BYTES: u64 = crate::config::DEFAULT_FILE_OPS_MAX_COPY_BYTES;

#[derive(Clone, Debug, PartialEq, Eq)]
enum VNode {
    Missing,
    File { bytes: u64 },
    Dir,
}

#[derive(Default)]
struct VirtualFs {
    nodes: BTreeMap<PathBuf, VNode>,
    removed_disk_dirs: BTreeSet<PathBuf>,
}

impl VirtualFs {
    fn stat(&self, path: &Path) -> ToolResult<VNode> {
        if let Some(node) = self.nodes.get(path) {
            return Ok(node.clone());
        }
        for ancestor in path.ancestors().skip(1) {
            if let Some(node) = self.nodes.get(ancestor) {
                match node {
                    VNode::Missing | VNode::File { .. } => return Ok(VNode::Missing),
                    VNode::Dir => break,
                }
            }
        }
        match fs::symlink_metadata(path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(problem(format!(
                        "symbolic links are not supported in file_ops: {}",
                        path.display()
                    )));
                }
                if meta.is_file() {
                    Ok(VNode::File { bytes: meta.len() })
                } else if meta.is_dir() {
                    Ok(VNode::Dir)
                } else {
                    Err(problem(format!(
                        "unsupported special file type in file_ops: {}",
                        path.display()
                    )))
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(VNode::Missing),
            Err(error) => Err(error.into()),
        }
    }

    fn set(&mut self, path: PathBuf, node: VNode) {
        self.nodes.insert(path, node);
    }

    fn mark_ancestors_dir(&mut self, root: &Path, path: &Path) {
        let mut cur = path.parent();
        while let Some(dir) = cur {
            if dir == root || !dir.starts_with(root) {
                break;
            }
            self.nodes.insert(dir.to_path_buf(), VNode::Dir);
            cur = dir.parent();
        }
    }

    /// Collect all live descendant entries under directory `dir` (relative to `dir`),
    /// merging real disk contents (minus virtually removed paths) with virtually created paths.
    fn collect_dir_entries(
        &self,
        dir: &Path,
        max_walk_entries: usize,
    ) -> ToolResult<BTreeMap<PathBuf, VNode>> {
        let mut entries = BTreeMap::new();
        let disk_removed_at_or_above = dir.ancestors().any(|ancestor| {
            self.removed_disk_dirs.contains(ancestor)
                || matches!(
                    self.nodes.get(ancestor),
                    Some(VNode::Missing | VNode::File { .. })
                )
        });
        if !disk_removed_at_or_above
            && let Ok(meta) = fs::symlink_metadata(dir)
            && meta.is_dir()
            && !meta.file_type().is_symlink()
        {
            let mut stack = vec![dir.to_path_buf()];
            while let Some(current) = stack.pop() {
                for entry in fs::read_dir(&current)? {
                    let entry = entry?;
                    let file_type = entry.file_type()?;
                    let child = entry.path();
                    if file_type.is_symlink() {
                        return Err(problem(format!(
                            "symbolic links are not supported in file_ops: {}",
                            child.display()
                        )));
                    }
                    let state = self.stat(&child)?;
                    if state == VNode::Missing {
                        continue;
                    }
                    let rel = child
                        .strip_prefix(dir)
                        .map_err(|_| problem("failed to compute relative directory path"))?
                        .to_path_buf();
                    if entries.len() >= max_walk_entries {
                        return Err(problem(format!(
                            "directory exceeds {max_walk_entries}-entry safety limit in file_ops"
                        )));
                    }
                    if state == VNode::Dir {
                        stack.push(child);
                    }
                    entries.insert(rel, state);
                }
            }
        }

        for (path, node) in &self.nodes {
            if let Ok(rel) = path.strip_prefix(dir)
                && !rel.as_os_str().is_empty()
            {
                match node {
                    VNode::Missing => {
                        entries.remove(rel);
                    }
                    other => {
                        if !entries.contains_key(rel) && entries.len() >= max_walk_entries {
                            return Err(problem(format!(
                                "directory exceeds {max_walk_entries}-entry safety limit in file_ops"
                            )));
                        }
                        entries.insert(rel.to_path_buf(), other.clone());
                    }
                }
            }
        }
        Ok(entries)
    }
}

struct WorkspaceHandle {
    name: String,
    tools: Arc<AgentTools>,
    task_fence: Option<WriteFence>,
}

impl WorkspaceHandle {
    fn fences(&self) -> Vec<&WriteFence> {
        let mut fences = vec![&self.tools.fence];
        if let Some(task_fence) = &self.task_fence {
            fences.push(task_fence);
        }
        fences
    }
}

enum PlannedAction {
    Mkdir {
        dst: PathBuf,
    },
    MoveFile {
        src: PathBuf,
        dst: PathBuf,
        overwrite: bool,
    },
    MoveDir {
        src: PathBuf,
        dst: PathBuf,
    },
    CopyFile {
        src: PathBuf,
        dst: PathBuf,
        overwrite: bool,
    },
    CopyDir {
        src: PathBuf,
        dst: PathBuf,
    },
}

struct PlannedOp {
    action: PlannedAction,
    description: String,
    affected_workspaces: Vec<String>,
}

struct CopyBudget {
    files: usize,
    bytes: u64,
    limits: FileOpsConfig,
}

impl CopyBudget {
    fn new(limits: FileOpsConfig) -> Self {
        Self {
            files: 0,
            bytes: 0,
            limits,
        }
    }

    fn record_file(&mut self, bytes: u64) -> ToolResult<()> {
        let max_files = self.limits.max_copy_files;
        let max_bytes = self.limits.max_copy_bytes();
        let next_files = self.files.saturating_add(1);
        if next_files > max_files {
            return Err(problem(format!(
                "copy exceeds safety limit of {max_files} files per file_ops call; no files changed"
            )));
        }
        let next_bytes = self.bytes.saturating_add(bytes);
        if next_bytes > max_bytes {
            return Err(problem(format!(
                "copy exceeds safety limit of {} per file_ops call; no files changed",
                ByteSize::b(max_bytes)
            )));
        }
        self.files = next_files;
        self.bytes = next_bytes;
        Ok(())
    }
}

/// Remove a staging directory on drop unless explicitly disarmed after rename.
struct StagingDir(Option<PathBuf>);

impl StagingDir {
    fn create_in(parent: &Path) -> io::Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix(".geminix-file-ops-")
            .tempdir_in(parent)?;
        let path = dir.keep();
        Ok(Self(Some(path)))
    }

    fn path(&self) -> &Path {
        self.0.as_deref().expect("staging dir still active")
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_dir_all(path);
        }
    }
}

impl AgentTools {
    /// Execute a batch of file operations within this single workspace.
    pub async fn file_ops(&self, args: FileOpsArgs, cancel: CancellationToken) -> String {
        let result = self
            .file_ops_single_inner(args, &TaskBinding::default(), cancel)
            .await;
        self.bounded_mutation_text(result).text
    }

    async fn file_ops_single_inner(
        &self,
        args: FileOpsArgs,
        binding: &TaskBinding,
        cancel: CancellationToken,
    ) -> ToolResult<ToolText> {
        validate_batch_bounds(&args, self.file_ops)?;
        for (index, op) in args.ops.iter().enumerate() {
            if op.from_workspace.is_some() || op.to_workspace.is_some() {
                return Err(problem(format!(
                    "op #{}: cross-workspace fields require a WorkspaceRegistry",
                    index + 1
                )));
            }
        }
        let _lock = self.mutation.lock().await;
        self.check_mutation_for_binding(binding)?;
        if cancel.is_cancelled() {
            return Err(problem("file_ops cancelled; no files changed"));
        }
        let task_fence = self
            .task_bus
            .as_ref()
            .map(|bus| bus.write_fence_for_binding(binding.task_id.as_deref()))
            .transpose()?;
        let mut fences = vec![&self.fence];
        if let Some(fence) = &task_fence {
            fences.push(fence);
        }
        let handle = SingleWorkspaceRef {
            name: "default",
            tools: self,
            fences,
        };
        let (planned, budget) = plan_single_workspace(&handle, &args.ops, &cancel)?;
        finish_file_ops_single(self, planned, budget, args.dry_run, &cancel)
    }
}

struct SingleWorkspaceRef<'a> {
    name: &'a str,
    tools: &'a AgentTools,
    fences: Vec<&'a WriteFence>,
}

/// Execute `file_ops` with multi-workspace resolution and deadlock-free ordered locking.
pub(super) async fn execute_file_ops(
    registry: &WorkspaceRegistry,
    active_workspace: &str,
    args: FileOpsArgs,
    binding: &TaskBinding,
    cancel: CancellationToken,
) -> ToolResult<ToolText> {
    let (_, active_tools) = registry.get(Some(active_workspace)).map_err(problem)?;
    let limits = active_tools.file_ops_config();
    validate_batch_bounds(&args, limits)?;

    // Resolve all referenced workspaces up front and store them in deterministic
    // canonical-name order so concurrent cross-workspace calls never deadlock.
    let mut resolved_workspaces: BTreeMap<String, (String, Arc<AgentTools>)> = BTreeMap::new();
    let mut register = |requested: Option<&str>| -> ToolResult<String> {
        let target = requested.unwrap_or(active_workspace);
        let (canonical, tools) = registry.get(Some(target)).map_err(problem)?;
        let key = canonical.to_ascii_lowercase();
        resolved_workspaces
            .entry(key.clone())
            .or_insert((canonical, tools));
        Ok(key)
    };

    register(Some(active_workspace))?;
    for op in &args.ops {
        if let Some(ws) = op.from_workspace.as_deref() {
            register(Some(ws))?;
        }
        if let Some(ws) = op.to_workspace.as_deref() {
            register(Some(ws))?;
        }
    }

    let mut guards = Vec::with_capacity(resolved_workspaces.len());
    for (_, tools) in resolved_workspaces.values() {
        guards.push(tools.mutation_lock().lock().await);
    }
    if cancel.is_cancelled() {
        return Err(problem("file_ops cancelled; no files changed"));
    }

    let mut handles: BTreeMap<String, WorkspaceHandle> = BTreeMap::new();
    for (key, (name, tools)) in &resolved_workspaces {
        tools.check_mutation_for_binding(binding)?;
        let task_fence = tools
            .task_bus
            .as_ref()
            .map(|bus| bus.write_fence_for_binding(binding.task_id.as_deref()))
            .transpose()?;
        handles.insert(
            key.clone(),
            WorkspaceHandle {
                name: name.clone(),
                tools: Arc::clone(tools),
                task_fence,
            },
        );
    }

    let active_key = active_workspace.to_ascii_lowercase();
    let multi_workspace = handles.len() > 1;
    let (planned, budget) = plan_multi_workspace(
        &handles,
        &active_key,
        multi_workspace,
        limits,
        &args.ops,
        &cancel,
    )?;

    if args.dry_run {
        let text = render_summary(&planned, &budget, true);
        drop(guards);
        return Ok(redact_across_workspaces(&handles, &text));
    }

    // No `.await` inside the execution loop so dropping a cancelled future cannot
    // interrupt an in-flight rename or atomic persist.
    execute_planned(&planned, &cancel)?;

    let mut ledger_errors = Vec::new();
    for (key, handle) in &handles {
        let lines: Vec<&str> = planned
            .iter()
            .filter(|op| op.affected_workspaces.iter().any(|w| w == key))
            .map(|op| op.description.as_str())
            .collect();
        if lines.is_empty() {
            continue;
        }
        let summary = lines.join("; ");
        match handle.tools.ledger.lock() {
            Ok(mut ledger) => {
                if let Err(error) = ledger.record_file_ops(&summary) {
                    ledger_errors.push(format!(
                        "[LEDGER ERROR] {}: changes applied, state not saved: {error}",
                        handle.name
                    ));
                }
            }
            Err(error) => {
                ledger_errors.push(format!(
                    "[LEDGER ERROR] {}: changes applied, ledger poisoned: {error}",
                    handle.name
                ));
            }
        }
    }

    let mut text = render_summary(&planned, &budget, false);
    for err in ledger_errors {
        text.push('\n');
        text.push_str(&err);
    }
    drop(guards);
    Ok(redact_across_workspaces(&handles, &text))
}

fn validate_batch_bounds(args: &FileOpsArgs, limits: FileOpsConfig) -> ToolResult<()> {
    if args.ops.is_empty() {
        return Err(problem("file_ops requires at least one operation"));
    }
    if args.ops.len() > limits.max_ops {
        return Err(problem(format!(
            "file_ops supports at most {} operations per call",
            limits.max_ops
        )));
    }
    Ok(())
}

fn finish_file_ops_single(
    tools: &AgentTools,
    planned: Vec<PlannedOp>,
    budget: CopyBudget,
    dry_run: bool,
    cancel: &CancellationToken,
) -> ToolResult<ToolText> {
    if dry_run {
        let text = render_summary(&planned, &budget, true);
        let (text, redacted) = tools.redactor.redact_counted(TextKind::Output, &text);
        return Ok(ToolText {
            text: truncate_utf8(&text, MUTATION_RESPONSE_BYTES, "\n[output truncated]"),
            redacted,
        });
    }
    execute_planned(&planned, cancel)?;
    let summary = planned
        .iter()
        .map(|op| op.description.as_str())
        .collect::<Vec<_>>()
        .join("; ");
    let mut text = render_summary(&planned, &budget, false);
    if let Err(error) = tools
        .ledger
        .lock()
        .map_err(poisoned)?
        .record_file_ops(&summary)
    {
        text.push_str(&format!(
            "\n[LEDGER ERROR] changes applied, state not saved: {error}"
        ));
    }
    let (text, redacted) = tools.redactor.redact_counted(TextKind::Output, &text);
    Ok(ToolText {
        text: truncate_utf8(&text, MUTATION_RESPONSE_BYTES, "\n[output truncated]"),
        redacted,
    })
}

fn redact_across_workspaces(handles: &BTreeMap<String, WorkspaceHandle>, raw: &str) -> ToolText {
    let mut text = raw.to_owned();
    let mut redacted = 0usize;
    for handle in handles.values() {
        let (next, hits) = handle
            .tools
            .redactor
            .redact_counted(TextKind::Output, &text);
        text = next;
        redacted += hits;
    }
    ToolText {
        text: truncate_utf8(&text, MUTATION_RESPONSE_BYTES, "\n[output truncated]"),
        redacted,
    }
}

fn plan_single_workspace(
    ws: &SingleWorkspaceRef<'_>,
    ops: &[FileOp],
    cancel: &CancellationToken,
) -> ToolResult<(Vec<PlannedOp>, CopyBudget)> {
    let mut vfs = VirtualFs::default();
    let mut budget = CopyBudget::new(ws.tools.file_ops_config());
    let mut planned = Vec::with_capacity(ops.len());
    for (index, op) in ops.iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(problem("file_ops cancelled; no files changed"));
        }
        let item = plan_one(
            index + 1,
            op,
            ws.name,
            ws.tools,
            &ws.fences,
            ws.name,
            ws.tools,
            &ws.fences,
            false,
            &mut vfs,
            &mut budget,
        )?;
        planned.push(item);
    }
    Ok((planned, budget))
}

fn plan_multi_workspace(
    handles: &BTreeMap<String, WorkspaceHandle>,
    active_key: &str,
    multi_workspace: bool,
    limits: FileOpsConfig,
    ops: &[FileOp],
    cancel: &CancellationToken,
) -> ToolResult<(Vec<PlannedOp>, CopyBudget)> {
    let mut vfs = VirtualFs::default();
    let mut budget = CopyBudget::new(limits);
    let mut planned = Vec::with_capacity(ops.len());
    for (index, op) in ops.iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(problem("file_ops cancelled; no files changed"));
        }
        let src_key = op
            .from_workspace
            .as_deref()
            .map(str::to_ascii_lowercase)
            .unwrap_or_else(|| active_key.to_owned());
        let dst_key = op
            .to_workspace
            .as_deref()
            .map(str::to_ascii_lowercase)
            .unwrap_or_else(|| active_key.to_owned());
        let src_ws = &handles[&src_key];
        let dst_ws = &handles[&dst_key];
        let src_fences = src_ws.fences();
        let dst_fences = dst_ws.fences();
        let mut item = plan_one(
            index + 1,
            op,
            &src_ws.name,
            &src_ws.tools,
            &src_fences,
            &dst_ws.name,
            &dst_ws.tools,
            &dst_fences,
            multi_workspace,
            &mut vfs,
            &mut budget,
        )?;
        item.affected_workspaces = match op.op {
            FileOpKind::Mkdir | FileOpKind::Copy => vec![dst_key],
            FileOpKind::Move => {
                if src_key == dst_key {
                    vec![dst_key]
                } else {
                    vec![src_key, dst_key]
                }
            }
        };
        planned.push(item);
    }
    Ok((planned, budget))
}

#[allow(clippy::too_many_arguments)]
fn plan_one(
    step: usize,
    op: &FileOp,
    src_ws_name: &str,
    src_tools: &AgentTools,
    src_fences: &[&WriteFence],
    dst_ws_name: &str,
    dst_tools: &AgentTools,
    dst_fences: &[&WriteFence],
    show_workspace: bool,
    vfs: &mut VirtualFs,
    budget: &mut CopyBudget,
) -> ToolResult<PlannedOp> {
    match op.op {
        FileOpKind::Mkdir => {
            if op.from.is_some() || op.to.is_some() || op.from_workspace.is_some() {
                return Err(problem(format!(
                    "op #{step} (mkdir): only `path` and optional `to_workspace` are allowed"
                )));
            }
            if op.overwrite {
                return Err(problem(format!(
                    "op #{step} (mkdir): `overwrite` is not supported for mkdir"
                )));
            }
            let raw_path = op
                .path
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| problem(format!("op #{step} (mkdir): `path` is required")))?;
            let dst = resolve_op_path(dst_tools, raw_path)?;
            dst_tools.check_write_fence(&dst, dst_fences)?;
            ensure_ancestors_not_files(vfs, dst_tools.root(), &dst, step)?;

            let already_exists = match vfs.stat(&dst)? {
                VNode::Missing => false,
                VNode::Dir => true,
                VNode::File { .. } => {
                    return Err(problem(format!(
                        "op #{step} (mkdir): target is an existing file: {}",
                        format_label(dst_tools, dst_ws_name, &dst, show_workspace)
                    )));
                }
            };
            vfs.mark_ancestors_dir(dst_tools.root(), &dst);
            vfs.set(dst.clone(), VNode::Dir);
            let label = format_label(dst_tools, dst_ws_name, &dst, show_workspace);
            let status = if already_exists { "exists" } else { "create" };
            Ok(PlannedOp {
                action: PlannedAction::Mkdir { dst },
                description: format!("mkdir {label} ({status})"),
                affected_workspaces: Vec::new(),
            })
        }
        FileOpKind::Move | FileOpKind::Copy => {
            let verb = if op.op == FileOpKind::Move {
                "move"
            } else {
                "copy"
            };
            if op.path.is_some() {
                return Err(problem(format!(
                    "op #{step} ({verb}): use `from` and `to`, not `path`"
                )));
            }
            let raw_from = op
                .from
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| problem(format!("op #{step} ({verb}): `from` is required")))?;
            let raw_to = op
                .to
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| problem(format!("op #{step} ({verb}): `to` is required")))?;

            let src = resolve_op_path(src_tools, raw_from)?;
            let dst = resolve_op_path(dst_tools, raw_to)?;
            let src_label = format_label(src_tools, src_ws_name, &src, show_workspace);
            let dst_label = format_label(dst_tools, dst_ws_name, &dst, show_workspace);

            if src == dst {
                return Err(problem(format!(
                    "op #{step} ({verb}): source and destination are identical ({src_label})"
                )));
            }
            if dst.starts_with(&src) {
                return Err(problem(format!(
                    "op #{step} ({verb}): destination cannot be inside source ({src_label} -> {dst_label})"
                )));
            }
            if src.starts_with(&dst) {
                return Err(problem(format!(
                    "op #{step} ({verb}): source cannot be inside destination ({src_label} -> {dst_label})"
                )));
            }

            let src_node = vfs.stat(&src)?;
            if src_node == VNode::Missing {
                return Err(problem(format!(
                    "op #{step} ({verb}): source does not exist: {src_label}"
                )));
            }
            ensure_ancestors_not_files(vfs, dst_tools.root(), &dst, step)?;
            let dst_node = vfs.stat(&dst)?;

            match src_node {
                VNode::File { bytes } => {
                    check_sensitive_source(src_tools, Path::new(raw_from), &src, verb)?;
                    if op.op == FileOpKind::Move {
                        src_tools.check_write_fence(&src, src_fences)?;
                    }
                    dst_tools.check_write_fence(&dst, dst_fences)?;
                    match dst_node {
                        VNode::Missing => {}
                        VNode::File { .. } if op.overwrite => {}
                        VNode::File { .. } => {
                            return Err(problem(format!(
                                "op #{step} ({verb}): destination already exists: {dst_label} (set overwrite=true to replace an existing file)"
                            )));
                        }
                        VNode::Dir => {
                            return Err(problem(format!(
                                "op #{step} ({verb}): destination is an existing directory: {dst_label} (pass full destination file path)"
                            )));
                        }
                    }

                    if op.op == FileOpKind::Copy {
                        budget.record_file(bytes)?;
                    }
                    vfs.mark_ancestors_dir(dst_tools.root(), &dst);
                    if op.op == FileOpKind::Move {
                        vfs.set(src.clone(), VNode::Missing);
                    }
                    vfs.set(dst.clone(), VNode::File { bytes });

                    let overwrite_note = if op.overwrite && matches!(dst_node, VNode::File { .. }) {
                        " [overwrite]"
                    } else {
                        ""
                    };
                    let action = if op.op == FileOpKind::Move {
                        PlannedAction::MoveFile {
                            src,
                            dst,
                            overwrite: op.overwrite,
                        }
                    } else {
                        PlannedAction::CopyFile {
                            src,
                            dst,
                            overwrite: op.overwrite,
                        }
                    };
                    let detail = if op.op == FileOpKind::Copy {
                        format!(" ({bytes} bytes)")
                    } else {
                        String::new()
                    };
                    Ok(PlannedOp {
                        action,
                        description: format!(
                            "{verb} {src_label} -> {dst_label}{overwrite_note}{detail}"
                        ),
                        affected_workspaces: Vec::new(),
                    })
                }
                VNode::Dir => {
                    if dst_node != VNode::Missing {
                        return Err(problem(format!(
                            "op #{step} ({verb}): destination already exists for directory {verb}: {dst_label} (overwriting existing directories is not allowed)"
                        )));
                    }
                    if op.op == FileOpKind::Move {
                        src_tools.check_write_fence(&src, src_fences)?;
                    }
                    dst_tools.check_write_fence(&dst, dst_fences)?;

                    let entries =
                        vfs.collect_dir_entries(&src, budget.limits.max_walk_entries())?;
                    let src_unrestricted = src_tools.sandbox.is_unrestricted();
                    let dst_unrestricted = dst_tools.sandbox.is_unrestricted();
                    let mut dir_files = 0usize;
                    let mut dir_bytes = 0u64;

                    for (rel, node) in &entries {
                        reject_reserved_with_mode(rel, src_unrestricted)?;
                        reject_reserved_with_mode(rel, dst_unrestricted)?;
                        let src_child = src.join(rel);
                        let dst_child = dst.join(rel);
                        if matches!(node, VNode::File { .. }) {
                            check_sensitive_source(src_tools, &src_child, &src_child, verb)?;
                        }
                        if op.op == FileOpKind::Move {
                            src_tools.check_write_fence(&src_child, src_fences)?;
                        }
                        dst_tools.check_write_fence(&dst_child, dst_fences)?;
                        if let VNode::File { bytes } = node {
                            dir_files += 1;
                            dir_bytes = dir_bytes.saturating_add(*bytes);
                            if op.op == FileOpKind::Copy {
                                budget.record_file(*bytes)?;
                            }
                        }
                    }

                    vfs.mark_ancestors_dir(dst_tools.root(), &dst);
                    if op.op == FileOpKind::Move {
                        vfs.removed_disk_dirs.insert(src.clone());
                        for rel in entries.keys() {
                            vfs.set(src.join(rel), VNode::Missing);
                        }
                        vfs.set(src.clone(), VNode::Missing);
                    }
                    vfs.set(dst.clone(), VNode::Dir);
                    for (rel, node) in entries {
                        vfs.set(dst.join(rel), node);
                    }

                    let action = if op.op == FileOpKind::Move {
                        PlannedAction::MoveDir { src, dst }
                    } else {
                        PlannedAction::CopyDir { src, dst }
                    };
                    let detail = if op.op == FileOpKind::Copy {
                        format!(" (dir, {dir_files} file(s), {dir_bytes} bytes)")
                    } else {
                        format!(" (dir, {dir_files} file(s))")
                    };
                    Ok(PlannedOp {
                        action,
                        description: format!("{verb} {src_label} -> {dst_label}{detail}"),
                        affected_workspaces: Vec::new(),
                    })
                }
                VNode::Missing => unreachable!("checked missing above"),
            }
        }
    }
}

fn resolve_op_path(tools: &AgentTools, raw: &str) -> ToolResult<PathBuf> {
    let raw_path = Path::new(raw);
    let unrestricted = tools.sandbox.is_unrestricted();
    if !raw_path.is_absolute() {
        reject_reserved_with_mode(raw_path, unrestricted)?;
    }
    // Check lexical components for symlinks before SandboxPath::resolve_for_write
    // canonicalizes existing symlink targets (prevents `ln -s .env alias.txt` bypass).
    reject_symlink_on_candidate(tools, raw_path)?;

    let resolved = tools.sandbox.resolve_for_write(raw_path)?;
    if resolved == tools.sandbox.root() {
        return Err(problem("cannot target the workspace root directory itself"));
    }
    if let Ok(rel) = resolved.strip_prefix(tools.sandbox.root()) {
        reject_reserved_with_mode(rel, unrestricted)?;
    } else if !unrestricted {
        return Err(problem(format!(
            "path escapes workspace root: {}",
            raw_path.display()
        )));
    }
    Ok(resolved)
}

fn reject_symlink_on_candidate(tools: &AgentTools, raw: &Path) -> ToolResult<()> {
    if raw
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(problem(format!(
            "path must not contain parent traversal segments: {}",
            raw.display()
        )));
    }
    if raw.is_absolute() {
        if !tools.sandbox.is_unrestricted() {
            return Err(problem(format!(
                "absolute paths are not allowed in sandbox mode: {}",
                raw.display()
            )));
        }
        // In unrestricted mode, reject a symlink at the target itself.
        if let Ok(meta) = fs::symlink_metadata(raw)
            && meta.file_type().is_symlink()
        {
            return Err(problem(format!(
                "symbolic links are not supported in file_ops: {}",
                raw.display()
            )));
        }
        return Ok(());
    }

    let mut current = tools.sandbox.root().to_path_buf();
    for component in raw.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => {
                current.push(part);
                match fs::symlink_metadata(&current) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        return Err(problem(format!(
                            "symbolic links are not supported in file_ops: {}",
                            raw.display()
                        )));
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                    Err(error) => return Err(error.into()),
                }
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(problem(format!("invalid path: {}", raw.display())));
            }
        }
    }
    Ok(())
}

fn ensure_ancestors_not_files(
    vfs: &VirtualFs,
    root: &Path,
    dst: &Path,
    step: usize,
) -> ToolResult<()> {
    for ancestor in dst.ancestors().skip(1) {
        if ancestor == root || !ancestor.starts_with(root) {
            break;
        }
        if matches!(vfs.stat(ancestor)?, VNode::File { .. }) {
            return Err(problem(format!(
                "op #{step}: parent path is an existing file: {}",
                ancestor.display()
            )));
        }
    }
    Ok(())
}

fn check_sensitive_source(
    tools: &AgentTools,
    requested: &Path,
    resolved: &Path,
    verb: &str,
) -> ToolResult<()> {
    let rel = resolved.strip_prefix(tools.root()).unwrap_or(requested);
    if tools.redactor.is_sensitive_read(requested, resolved)
        || tools.redactor.is_sensitive_read(rel, resolved)
    {
        return Err(problem(format!(
            "refusing to {verb} sensitive file: {}",
            tools.relative(resolved)
        )));
    }
    Ok(())
}

fn format_label(tools: &AgentTools, ws_name: &str, path: &Path, show_workspace: bool) -> String {
    let rel = tools.relative(path);
    if show_workspace {
        format!("{ws_name}:{rel}")
    } else {
        rel
    }
}

fn execute_planned(planned: &[PlannedOp], cancel: &CancellationToken) -> ToolResult<()> {
    for (index, item) in planned.iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(problem(format!(
                "file_ops cancelled after {index} of {} operation(s)",
                planned.len()
            )));
        }
        match &item.action {
            PlannedAction::Mkdir { dst } => {
                fs::create_dir_all(dst)?;
            }
            PlannedAction::CopyFile {
                src,
                dst,
                overwrite,
            } => {
                ensure_not_symlink(src)?;
                copy_file_atomic(src, dst, *overwrite)?;
            }
            PlannedAction::CopyDir { src, dst } => {
                ensure_not_symlink(src)?;
                ensure_absent(dst)?;
                copy_dir_tree(src, dst)?;
            }
            PlannedAction::MoveFile {
                src,
                dst,
                overwrite,
            } => {
                ensure_not_symlink(src)?;
                move_file(src, dst, *overwrite)?;
            }
            PlannedAction::MoveDir { src, dst } => {
                ensure_not_symlink(src)?;
                ensure_absent(dst)?;
                move_dir(src, dst)?;
            }
        }
    }
    Ok(())
}

fn ensure_not_symlink(path: &Path) -> ToolResult<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(problem(format!(
            "refusing to operate on symbolic link: {}",
            path.display()
        )));
    }
    Ok(())
}

fn ensure_absent(path: &Path) -> ToolResult<()> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Ok(_) => Err(problem(format!(
            "destination appeared concurrently before execution: {}",
            path.display()
        ))),
        Err(error) => Err(error.into()),
    }
}

fn ensure_parent_dir(dst: &Path) -> ToolResult<&Path> {
    let parent = dst.parent().ok_or_else(|| {
        problem(format!(
            "destination has no parent directory: {}",
            dst.display()
        ))
    })?;
    fs::create_dir_all(parent)?;
    Ok(parent)
}

fn copy_file_atomic(src: &Path, dst: &Path, overwrite: bool) -> ToolResult<()> {
    let src_meta = fs::symlink_metadata(src)?;
    if src_meta.file_type().is_symlink() || !src_meta.is_file() {
        return Err(problem(format!(
            "source is not a regular file: {}",
            src.display()
        )));
    }
    match fs::symlink_metadata(dst) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Ok(meta) if overwrite && !meta.file_type().is_symlink() && meta.is_file() => {}
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(problem(format!(
                "refusing to overwrite symbolic link: {}",
                dst.display()
            )));
        }
        Ok(_) => {
            return Err(problem(format!(
                "destination cannot be overwritten: {}",
                dst.display()
            )));
        }
        Err(error) => return Err(error.into()),
    }

    let parent = ensure_parent_dir(dst)?;
    let permissions: Permissions = src_meta.permissions();
    let mut reader = fs::File::open(src)?;
    let mut temp = NamedTempFile::new_in(parent)?;
    io::copy(&mut reader, temp.as_file_mut())?;
    temp.as_file().set_permissions(permissions)?;
    temp.as_file().sync_all()?;
    if overwrite {
        temp.persist(dst).map_err(|error| error.error)?;
    } else {
        temp.persist_noclobber(dst).map_err(|error| error.error)?;
    }
    Ok(())
}

fn copy_dir_tree(src: &Path, dst: &Path) -> ToolResult<()> {
    let parent = ensure_parent_dir(dst)?;
    let mut staging = StagingDir::create_in(parent)?;
    copy_dir_contents(src, staging.path())?;
    fs::rename(staging.path(), dst)?;
    staging.disarm();
    Ok(())
}

fn copy_dir_contents(src: &Path, dst: &Path) -> ToolResult<()> {
    let src_meta = fs::symlink_metadata(src)?;
    if src_meta.file_type().is_symlink() || !src_meta.is_dir() {
        return Err(problem(format!(
            "source is not a directory: {}",
            src.display()
        )));
    }
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let child_src = entry.path();
        if file_type.is_symlink() {
            return Err(problem(format!(
                "refusing to copy symbolic link: {}",
                child_src.display()
            )));
        }
        let child_dst = dst.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_contents(&child_src, &child_dst)?;
        } else if file_type.is_file() {
            copy_file_atomic(&child_src, &child_dst, false)?;
        } else {
            return Err(problem(format!(
                "unsupported special file: {}",
                child_src.display()
            )));
        }
    }
    Ok(())
}

fn move_file(src: &Path, dst: &Path, overwrite: bool) -> ToolResult<()> {
    let src_meta = fs::symlink_metadata(src)?;
    if src_meta.file_type().is_symlink() || !src_meta.is_file() {
        return Err(problem(format!(
            "source is not a regular file: {}",
            src.display()
        )));
    }
    match fs::symlink_metadata(dst) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Ok(meta) if overwrite && !meta.file_type().is_symlink() && meta.is_file() => {}
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(problem(format!(
                "refusing to overwrite symbolic link: {}",
                dst.display()
            )));
        }
        Ok(_) => {
            return Err(problem(format!(
                "destination already exists: {}",
                dst.display()
            )));
        }
        Err(error) => return Err(error.into()),
    }

    ensure_parent_dir(dst)?;
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(error) if is_cross_device(&error) => {
            copy_file_atomic(src, dst, overwrite)?;
            fs::remove_file(src)?;
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

fn move_dir(src: &Path, dst: &Path) -> ToolResult<()> {
    ensure_parent_dir(dst)?;
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(error) if is_cross_device(&error) => {
            copy_dir_tree(src, dst)?;
            fs::remove_dir_all(src)?;
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

fn is_cross_device(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::CrossesDevices || error.raw_os_error() == Some(18)
}

fn render_summary(planned: &[PlannedOp], budget: &CopyBudget, dry_run: bool) -> String {
    let mut out = if dry_run {
        format!(
            "[DRY RUN] {} operation(s) validated (copy budget: {} file(s), {} bytes):",
            planned.len(),
            budget.files,
            budget.bytes
        )
    } else {
        format!(
            "[FILE OPS] {} operation(s) applied (copied: {} file(s), {} bytes):",
            planned.len(),
            budget.files,
            budget.bytes
        )
    };
    for (index, op) in planned.iter().enumerate() {
        out.push_str(&format!("\n{}. {}", index + 1, op.description));
    }
    out
}
