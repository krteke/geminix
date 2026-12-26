use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use bytesize::ByteSize;
use ignore::WalkBuilder;

use super::{
    AgentTools, EXCLUDED, MUTATION_RESPONSE_BYTES, TRUNCATED, ToolError, ToolResult, ToolText,
};
use crate::guard::truncate_utf8;
use crate::redact::TextKind;
use crate::sandbox::{ReadablePath, SandboxPath};

impl AgentTools {
    /// Read-only output: redaction already happened inside the tool, before
    /// this byte budget and before any line slicing.
    pub(super) fn bounded_text(&self, result: ToolResult<ToolText>) -> ToolText {
        match result {
            Ok(output) => ToolText {
                text: truncate_utf8(&output.text, self.response_bytes, TRUNCATED),
                redacted: output.redacted,
            },
            Err(error) => {
                let text = format!("[ERROR] {error}");
                ToolText {
                    text: truncate_utf8(
                        &self.redactor.redact(TextKind::Source, &text),
                        self.response_bytes,
                        TRUNCATED,
                    ),
                    redacted: 0,
                }
            }
        }
    }

    /// Mutation output (`safe_patch`, `scoped_exec`) keeps its own redaction count.
    pub(super) fn bounded_mutation_text(&self, result: ToolResult<ToolText>) -> ToolText {
        match result {
            Ok(output) => ToolText {
                text: truncate_utf8(&output.text, MUTATION_RESPONSE_BYTES, TRUNCATED),
                redacted: output.redacted,
            },
            Err(error) => {
                let text = format!("[ERROR] {error}");
                ToolText {
                    text: truncate_utf8(
                        &self.redactor.redact(TextKind::Source, &text),
                        MUTATION_RESPONSE_BYTES,
                        TRUNCATED,
                    ),
                    redacted: 0,
                }
            }
        }
    }

    pub(super) fn relative(&self, path: &Path) -> String {
        self.sandbox.display_path(path)
    }

    /// Resolves a path for the read-only tools: the workspace root plus any
    /// configured `extra_read_roots` (`@alias/rel/path` or absolute). Sensitive
    /// filenames are refused unless `[redaction].allow_paths` exempts them.
    pub(super) fn resolve_read_path(&self, input: &str) -> ToolResult<ReadablePath> {
        let unrestricted = self.sandbox.is_unrestricted();
        let raw = Path::new(input);
        // An absolute path may legitimately have an ancestor named `target` or
        // `dist`; reserved names are checked relative to the owning root below.
        if !raw.is_absolute() {
            reject_reserved_with_mode(raw, unrestricted)?;
        }
        let resolved = self.sandbox.resolve_existing_readable(input)?;
        if resolved.in_extra_read_root {
            if let Some((_, rel)) = resolved.display_path.split_once('/') {
                reject_reserved_with_mode(Path::new(rel), unrestricted)?;
            }
        } else if let Ok(rel) = resolved.path.strip_prefix(self.sandbox.root()) {
            reject_reserved_with_mode(rel, unrestricted)?;
        } else {
            reject_external_reserved(&resolved.path)?;
        }
        if self.redactor.is_sensitive_read(raw, &resolved.path) {
            return Err(problem(format!(
                "refusing to read sensitive file: {}",
                resolved.display_path
            )));
        }
        Ok(resolved)
    }

    /// The root a read-only subpath belongs to: its extra read root, or the
    /// workspace root (the walk start for paths outside both in unrestricted mode).
    pub(super) fn owning_root<'a>(
        &'a self,
        resolved: &ReadablePath,
        fallback: &'a Path,
    ) -> &'a Path {
        self.sandbox
            .read_root_for(&resolved.path)
            .map_or(fallback, |read_root| read_root.root.as_path())
    }

    pub(super) fn resolve_path(&self, input: &str) -> ToolResult<PathBuf> {
        let unrestricted = self.sandbox.is_unrestricted();
        reject_reserved_with_mode(Path::new(input), unrestricted)?;
        let resolved = self.sandbox.resolve_existing(input)?;
        if let Ok(rel) = resolved.strip_prefix(self.sandbox.root()) {
            reject_reserved_with_mode(rel, unrestricted)?;
        } else {
            reject_external_reserved(&resolved)?;
        }
        Ok(resolved)
    }

    pub(super) fn resolve_path_for_create(&self, input: &str) -> ToolResult<PathBuf> {
        let unrestricted = self.sandbox.is_unrestricted();
        reject_reserved_with_mode(Path::new(input), unrestricted)?;
        let resolved = self.sandbox.resolve_for_write(input)?;
        if let Ok(rel) = resolved.strip_prefix(self.sandbox.root()) {
            reject_reserved_with_mode(rel, unrestricted)?;
        } else {
            reject_external_reserved(&resolved)?;
        }
        match fs::symlink_metadata(&resolved) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(resolved),
            Ok(_) => Err(problem(format!(
                "cannot create {}: path already exists",
                self.relative(&resolved)
            ))),
            Err(error) => Err(error.into()),
        }
    }
}

pub(super) fn bounded(result: ToolResult<String>) -> String {
    let text = match result {
        Ok(text) => text,
        Err(error) => format!("[ERROR] {error}"),
    };
    truncate_utf8(&text, MUTATION_RESPONSE_BYTES, TRUNCATED)
}

/// Text read for line search: invalid UTF-8 is replaced lossily (line
/// numbers are unaffected); binary files are reported like `read_text` does.
pub(super) fn read_lossy(path: &Path, max_file_bytes: u64) -> ToolResult<Option<String>> {
    if !path.is_file() {
        return Err(problem(format!("not a regular file: {}", path.display())));
    }
    let mut bytes = Vec::new();
    File::open(path)?
        .take(max_file_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_file_bytes {
        return Err(problem(format!(
            "file exceeds {} safety limit; narrow the input",
            ByteSize::b(max_file_bytes)
        )));
    }
    if bytes.contains(&0) {
        return Ok(None);
    }
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

pub(super) fn problem(message: impl Into<String>) -> ToolError {
    io::Error::other(message.into()).into()
}

pub(super) fn tail_utf8(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_owned();
    }
    let prefix = "...[tail]\n";
    if max_bytes <= prefix.len() {
        return truncate_utf8(input, max_bytes, "");
    }
    let budget = max_bytes - prefix.len();
    let mut start = input.len() - budget;
    while start < input.len() && !input.is_char_boundary(start) {
        start += 1;
    }
    format!("{prefix}{}", &input[start..])
}

pub(super) fn poisoned<T>(_: std::sync::PoisonError<T>) -> io::Error {
    io::Error::other("workspace ledger lock poisoned")
}

pub(crate) fn reject_reserved(path: &Path) -> ToolResult<()> {
    reject_reserved_with_mode(path, false)
}

pub(crate) fn reject_reserved_with_mode(path: &Path, unrestricted: bool) -> ToolResult<()> {
    let _ = unrestricted;
    for component in path.components() {
        if let Component::Normal(part) = component {
            let name = part.to_string_lossy();
            if EXCLUDED
                .iter()
                .any(|reserved| name.eq_ignore_ascii_case(reserved))
            {
                return Err(problem(format!(
                    "reserved/generated workspace path: {}",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

pub(super) fn reject_external_reserved(path: &Path) -> ToolResult<()> {
    for component in path.components() {
        if let Component::Normal(part) = component {
            let name = part.to_string_lossy();
            if name.eq_ignore_ascii_case(".git") {
                return Err(problem(format!(
                    "reserved/generated workspace path: {}",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

pub(super) fn walk(path: &Path, sandbox: &SandboxPath) -> WalkBuilder {
    let allowed_root = if sandbox.is_unrestricted() {
        None
    } else if let Some(read_root) = sandbox.read_root_for(path) {
        Some(read_root.root.clone())
    } else {
        Some(sandbox.root().to_path_buf())
    };
    let sandbox = sandbox.clone();
    let mut builder = WalkBuilder::new(path);
    builder
        .git_ignore(true)
        .git_exclude(true)
        .git_global(true)
        .hidden(false)
        .require_git(false)
        .follow_links(true)
        .sort_by_file_name(|a, b| a.cmp(b))
        .filter_entry(move |entry| {
            if sandbox.is_protected(entry.path()) {
                return false;
            }
            if entry.depth() > 0
                && EXCLUDED.iter().any(|name| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .eq_ignore_ascii_case(name)
                })
            {
                return false;
            }
            if entry.path_is_symlink() {
                let Ok(target) = fs::canonicalize(entry.path()) else {
                    return false;
                };
                if sandbox.is_protected(&target) {
                    return false;
                }
                if let Some(root) = &allowed_root {
                    let Ok(rel) = target.strip_prefix(root) else {
                        return false;
                    };
                    if rel.components().any(|component| {
                        matches!(component, Component::Normal(part) if EXCLUDED
                            .iter()
                            .any(|name| part.to_string_lossy().eq_ignore_ascii_case(name)))
                    }) {
                        return false;
                    }
                }
                if target.is_dir()
                    && entry
                        .path()
                        .parent()
                        .and_then(|parent| fs::canonicalize(parent).ok())
                        .is_some_and(|parent| parent.starts_with(&target))
                {
                    return false;
                }
            }
            true
        });
    builder
}

pub(super) fn read_text(path: &Path, max_file_bytes: u64) -> ToolResult<String> {
    if !path.is_file() {
        return Err(problem(format!("not a regular file: {}", path.display())));
    }
    let mut bytes = Vec::new();
    File::open(path)?
        .take(max_file_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_file_bytes {
        return Err(problem(format!(
            "file exceeds {} safety limit; narrow the input",
            ByteSize::b(max_file_bytes)
        )));
    }
    if bytes.contains(&0) {
        return Err(problem(
            "binary file is not supported by this text tool (use read_image for supported PNG/JPEG/WebP/GIF images if enabled)",
        ));
    }
    Ok(String::from_utf8(bytes)?)
}

pub(super) fn clip_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        text.chars()
            .take(max.saturating_sub(1))
            .chain(std::iter::once('…'))
            .collect()
    }
}
