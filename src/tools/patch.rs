use std::collections::BTreeMap;
use std::fs::{self, Permissions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use bytesize::ByteSize;
use similar::TextDiff;
use tempfile::NamedTempFile;
use tokio_util::sync::CancellationToken;

use super::args::{PatchEdit, RollbackLastArgs, SafePatchArgs};
use super::helpers::{bounded, poisoned, problem, read_text, reject_reserved_with_mode};
use super::{AgentTools, MUTATION_RESPONSE_BYTES, TaskBinding, ToolError, ToolResult, ToolText};
use crate::guard::truncate_utf8;
use crate::read_output::sha256_hex;
use crate::redact::{TextKind, introduces_placeholder};
use crate::sandbox::SandboxPath;
use crate::write_fence::{WriteFence, normalize_relative};

impl AgentTools {
    pub async fn safe_patch(&self, args: SafePatchArgs, cancel: CancellationToken) -> String {
        self.bounded_mutation_text(
            self.safe_patch_inner(args, &TaskBinding::default(), cancel)
                .await,
        )
        .text
    }

    pub(super) async fn safe_patch_inner(
        &self,
        args: SafePatchArgs,
        binding: &TaskBinding,
        cancel: CancellationToken,
    ) -> ToolResult<ToolText> {
        let _operation = self.mutation.lock().await;
        self.check_mutation_for_binding(binding)?;
        if cancel.is_cancelled() {
            return Err(problem("patch cancelled; no files changed"));
        }
        if let Some(preset) = &args.verify {
            self.executor.validate_verify(preset)?;
        }
        // No await inside preflight/commit: dropping a cancelled MCP future
        // cannot strand a partially applied batch between rename operations.
        let task_fence = self
            .task_bus
            .as_ref()
            .map(|bus| bus.write_fence_for_binding(binding.task_id.as_deref()))
            .transpose()?;
        let mut fences = vec![&self.fence];
        if let Some(fence) = &task_fence {
            fences.push(fence);
        }
        let (snapshot_id, diff) = self.commit_patch(args.edits, &fences, &cancel)?;
        let (diff, mut redacted) = self.redactor.redact_diff(&diff);
        let mut suffix = String::new();
        if let Some(preset) = &args.verify {
            let result = self.executor.execute(preset, &[], None, cancel).await;
            suffix.push_str(&format!("\n[VERIFY RESULT] {preset}\n"));
            match result {
                Ok(result) => {
                    redacted += result.redacted;
                    let rendered = result.render();
                    if let Err(error) = self.ledger.lock().map_err(poisoned)?.record_verification(
                        preset,
                        result.passed(),
                        &rendered,
                    ) {
                        suffix.push_str(&format!(
                            "[LEDGER ERROR] verification ran but state was not saved: {error}\n"
                        ));
                    }
                    suffix.push_str(&rendered);
                    if !result.passed() {
                        suffix.push_str(
                            "\n[files kept; use rollback_last to restore the snapshot]\n",
                        );
                    }
                }
                Err(error) => {
                    let message = format!("[execution error] {error}");
                    if let Err(error) = self
                        .ledger
                        .lock()
                        .map_err(poisoned)?
                        .record_verification(preset, false, &message)
                    {
                        suffix.push_str(&format!("[LEDGER ERROR] {error}\n"));
                    }
                    suffix.push_str(&message);
                    suffix.push_str("\n[files kept; use rollback_last to restore the snapshot]\n");
                }
            }
        }
        let header = snapshot_id.map_or_else(
            || "[NO CHANGES]\n".to_owned(),
            |id| format!("[SNAPSHOT] {id}\n"),
        );
        // Verification must remain visible even if a unified diff exceeds 32KiB.
        let (suffix, hits) = self.redactor.redact_counted(TextKind::Output, &suffix);
        redacted += hits;
        let suffix = truncate_utf8(&suffix, 20 * 1024, "\n[verification output truncated]");
        let budget = MUTATION_RESPONSE_BYTES.saturating_sub(header.len() + suffix.len());
        Ok(ToolText {
            text: format!(
                "{header}{}{suffix}",
                truncate_utf8(&diff, budget, "\n[diff truncated; narrow edits]")
            ),
            redacted,
        })
    }

    fn commit_patch(
        &self,
        edits: Vec<PatchEdit>,
        fences: &[&WriteFence],
        cancel: &CancellationToken,
    ) -> ToolResult<(Option<String>, String)> {
        if edits.is_empty() {
            return Err(problem("safe_patch requires at least one edit"));
        }
        let mut files: Vec<PreparedFile> = Vec::new();
        let mut indices = BTreeMap::new();
        // Phase 1: all counts and paths are checked in memory, sequentially for
        // edits to the same file. No snapshots/temp files/ledger writes here.
        for edit in edits {
            if cancel.is_cancelled() {
                return Err(problem("patch cancelled; no files changed"));
            }
            if introduces_placeholder(&edit.old_str, &edit.new_str) {
                return Err(problem(
                    "safe_patch cannot write back redaction placeholders; no files changed",
                ));
            }
            if let Some(expected) = &edit.expected_sha256 {
                if edit.create {
                    return Err(problem(
                        "expected_sha256 cannot be combined with create=true",
                    ));
                }
                if !(8..=64).contains(&expected.len())
                    || !expected.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    return Err(problem(
                        "expected_sha256 must be an 8–64 digit hexadecimal prefix",
                    ));
                }
            }
            if edit.create {
                if !edit.old_str.is_empty() {
                    return Err(problem("create=true requires empty old_str"));
                }
                if edit.expect.is_some() {
                    return Err(problem("expect cannot be combined with create=true"));
                }
                let max_file_bytes = self.limits.max_file_bytes();
                if edit.new_str.len() as u64 > max_file_bytes {
                    return Err(problem(format!(
                        "patched file exceeds {} safety limit; no files changed",
                        ByteSize::b(max_file_bytes)
                    )));
                }
                let path = self.resolve_path_for_create(&edit.path)?;
                self.check_write_fence(&path, fences)?;
                let relative = self.relative(&path);
                if indices.contains_key(&path) {
                    return Err(problem(format!(
                        "{relative}: file already staged for creation"
                    )));
                }
                let index = files.len();
                files.push(PreparedFile {
                    path: path.clone(),
                    relative,
                    original: String::new(),
                    updated: edit.new_str,
                    permissions: None,
                    existed: false,
                });
                indices.insert(path, index);
                continue;
            }
            if edit.old_str.is_empty() {
                return Err(problem("old_str must not be empty"));
            }
            let path = {
                let unrestricted = self.sandbox.is_unrestricted();
                reject_reserved_with_mode(Path::new(&edit.path), unrestricted)?;
                let candidate = self.sandbox.resolve_for_write(&edit.path)?;
                if indices.contains_key(&candidate) {
                    candidate
                } else {
                    self.resolve_path(&edit.path)?
                }
            };
            self.check_write_fence(&path, fences)?;
            let index = match indices.get(&path).copied() {
                Some(index) => index,
                None => {
                    let original = read_text(&path, self.limits.max_file_bytes())?;
                    let permissions = fs::metadata(&path)?.permissions();
                    let index = files.len();
                    files.push(PreparedFile {
                        path: path.clone(),
                        relative: self.relative(&path),
                        updated: original.clone(),
                        original,
                        permissions: Some(permissions),
                        existed: true,
                    });
                    indices.insert(path, index);
                    index
                }
            };
            let file = &mut files[index];
            if let Some(expected) = &edit.expected_sha256 {
                let actual = sha256_hex(file.original.as_bytes());
                if !actual.starts_with(&expected.to_ascii_lowercase()) {
                    return Err(problem(format!(
                        "[CONFLICT] {}: file changed since read (expected {expected}, actual {actual}); re-read before patching",
                        file.relative
                    )));
                }
            }
            let matches = file
                .updated
                .match_indices(&edit.old_str)
                .map(|(offset, _)| offset)
                .collect::<Vec<_>>();
            let expected = edit.expect.unwrap_or(1);
            if matches.len() != expected {
                let lines = matches
                    .iter()
                    .take(20)
                    .map(|&offset| {
                        (file.updated[..offset]
                            .bytes()
                            .filter(|byte| *byte == b'\n')
                            .count()
                            + 1)
                        .to_string()
                    })
                    .collect::<Vec<_>>();
                return Err(problem(format!(
                    "{}: expected {expected} matches, actual {}; lines: [{}]{}; no files changed",
                    file.relative,
                    matches.len(),
                    lines.join(", "),
                    if matches.len() > 20 {
                        " (first 20)"
                    } else {
                        ""
                    }
                )));
            }
            file.updated = file.updated.replace(&edit.old_str, &edit.new_str);
            let max_file_bytes = self.limits.max_file_bytes();
            if file.updated.len() as u64 > max_file_bytes {
                return Err(problem(format!(
                    "patched file exceeds {} safety limit; no files changed",
                    ByteSize::b(max_file_bytes)
                )));
            }
        }
        files.retain(|file| !file.existed || file.original != file.updated);
        if files.is_empty() {
            return Ok((None, String::new()));
        }
        ensure_unchanged(&self.sandbox, &files)?;
        if cancel.is_cancelled() {
            return Err(problem("patch cancelled; no files changed"));
        }
        // Acquire the ledger before changing files: a poisoned lock must not
        // become an uncompensated error after the last rename.
        let mut ledger = self.ledger.lock().map_err(poisoned)?;
        let paths = files
            .iter()
            .map(|file| file.path.clone())
            .collect::<Vec<_>>();
        // Phase 2: snapshot first, stage every replacement, then rename.
        let snapshot_id = self.snapshots.create_snapshot(&paths)?;
        let mut staged = Vec::with_capacity(files.len());
        for file in &files {
            if !file.existed {
                let parent = file.path.parent().ok_or_else(|| {
                    problem(format!("missing parent directory for {}", file.relative))
                })?;
                fs::create_dir_all(parent)?;
                if self.sandbox.resolve_for_write(&file.path)? != file.path {
                    return Err(problem(format!(
                        "{} parent changed to unsafe path during staging",
                        file.relative
                    )));
                }
            }
            staged.push(stage_text(
                &file.path,
                &file.updated,
                file.permissions.as_ref(),
            )?);
        }
        ensure_unchanged(&self.sandbox, &files)?;
        if cancel.is_cancelled() {
            return Err(problem(format!(
                "patch cancelled; no files changed; snapshot: {snapshot_id}"
            )));
        }
        let records = files
            .iter()
            .map(|file| {
                let (old_text, old_header) = if file.existed {
                    (file.original.as_str(), format!("a/{}", file.relative))
                } else {
                    ("", "/dev/null".to_owned())
                };
                let diff = TextDiff::from_lines(old_text, &file.updated)
                    .unified_diff()
                    .context_radius(3)
                    .header(&old_header, &format!("b/{}", file.relative))
                    .to_string();
                (file.relative.clone(), diff)
            })
            .collect::<Vec<_>>();
        for (index, (file, temporary)) in files.iter().zip(staged).enumerate() {
            let write_result = (|| -> ToolResult<()> {
                if file.existed {
                    if self.sandbox.resolve_existing_in_root(&file.path)? != file.path
                        || fs::read(&file.path)? != file.original.as_bytes()
                    {
                        return Err(problem(format!(
                            "{} changed externally during commit",
                            file.relative
                        )));
                    }
                    temporary.persist(&file.path).map_err(|error| error.error)?;
                } else {
                    if self.sandbox.resolve_for_write(&file.path)? != file.path {
                        return Err(problem(format!(
                            "{} changed externally during commit",
                            file.relative
                        )));
                    }
                    match fs::symlink_metadata(&file.path) {
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Ok(_) => {
                            return Err(problem(format!(
                                "{} created externally during commit",
                                file.relative
                            )));
                        }
                        Err(error) => return Err(error.into()),
                    }
                    temporary
                        .persist_noclobber(&file.path)
                        .map_err(|error| error.error)?;
                }
                Ok(())
            })();
            if let Err(error) = write_result {
                return Err(compensate(&files[..index], &snapshot_id, error));
            }
        }
        let ledger_result = ledger.record_edits(&records, &snapshot_id);
        if let Err(error) = ledger_result {
            return Err(compensate(&files, &snapshot_id, Box::new(error)));
        }
        Ok((
            Some(snapshot_id),
            records
                .into_iter()
                .map(|(_, diff)| diff)
                .collect::<Vec<_>>()
                .join("\n"),
        ))
    }

    pub(super) fn check_write_fence(&self, path: &Path, fences: &[&WriteFence]) -> ToolResult<()> {
        if fences.iter().all(|fence| fence.is_empty()) {
            return Ok(());
        }
        let relative = path
            .strip_prefix(self.sandbox.root())
            .map_err(|_| problem("write fence requires a workspace-relative target"))?;
        WriteFence::check_layers(&normalize_relative(relative), fences).map_err(|error| {
            problem(format!(
                "{}: {error}; no files changed",
                self.relative(path)
            ))
        })
    }

    pub async fn rollback_last(&self, args: RollbackLastArgs) -> String {
        self.rollback_last_bound(args, &TaskBinding::default())
            .await
    }

    pub(super) async fn rollback_last_bound(
        &self,
        args: RollbackLastArgs,
        binding: &TaskBinding,
    ) -> String {
        bounded(self.rollback_last_inner(args, binding).await)
    }

    pub(super) async fn rollback_last_inner(
        &self,
        args: RollbackLastArgs,
        binding: &TaskBinding,
    ) -> ToolResult<String> {
        let _operation = self.mutation.lock().await;
        self.check_mutation_for_binding(binding)?;
        let id = match args.snapshot_id {
            Some(id) => id,
            None => self.snapshots.most_recent_id()?,
        };
        self.snapshots.restore_snapshot(Some(&id))?;
        if let Err(error) = self.ledger.lock().map_err(poisoned)?.record_rollback(&id) {
            return Ok(format!(
                "[RESTORED] {id}\n[LEDGER ERROR] files restored, state not saved: {error}"
            ));
        }
        Ok(format!(
            "[RESTORED] {id}\nprevious verification check is stale; re-run a verification preset to revalidate"
        ))
    }
}

struct PreparedFile {
    path: PathBuf,
    relative: String,
    original: String,
    updated: String,
    permissions: Option<Permissions>,
    existed: bool,
}

fn ensure_unchanged(sandbox: &SandboxPath, files: &[PreparedFile]) -> ToolResult<()> {
    for file in files {
        if file.existed {
            if sandbox.resolve_existing_in_root(&file.path)? != file.path
                || fs::read(&file.path)? != file.original.as_bytes()
            {
                return Err(problem(format!(
                    "{} changed externally; no files changed",
                    file.relative
                )));
            }
        } else {
            if sandbox.resolve_for_write(&file.path)? != file.path {
                return Err(problem(format!(
                    "{} changed externally; no files changed",
                    file.relative
                )));
            }
            match fs::symlink_metadata(&file.path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Ok(_) => {
                    return Err(problem(format!(
                        "{} created externally; no files changed",
                        file.relative
                    )));
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(())
}

fn stage_text(
    path: &Path,
    text: &str,
    permissions: Option<&Permissions>,
) -> io::Result<NamedTempFile> {
    let mut temporary = NamedTempFile::new_in(
        path.parent()
            .ok_or_else(|| io::Error::other("missing file parent"))?,
    )?;
    temporary.write_all(text.as_bytes())?;
    if let Some(permissions) = permissions {
        temporary.as_file().set_permissions(permissions.clone())?;
    }
    temporary.as_file().sync_all()?;
    Ok(temporary)
}

fn compensate(files: &[PreparedFile], snapshot_id: &str, cause: ToolError) -> ToolError {
    let mut failures = Vec::new();
    for file in files.iter().rev() {
        let result = if file.existed {
            stage_text(&file.path, &file.original, file.permissions.as_ref()).and_then(|temp| {
                temp.persist(&file.path)
                    .map(|_| ())
                    .map_err(|error| error.error)
            })
        } else {
            match fs::remove_file(&file.path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error),
            }
        };
        if let Err(error) = result {
            failures.push(format!("{}: {error}", file.relative));
        }
    }
    if failures.is_empty() {
        problem(format!(
            "commit failed: {cause}; all applied writes restored; snapshot: {snapshot_id}"
        ))
    } else {
        problem(format!(
            "commit failed: {cause}; RECOVERY REQUIRED: {}; snapshot: {snapshot_id}",
            failures.join("; ")
        ))
    }
}
