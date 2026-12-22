//! Multi-workspace registration, alias validation, and thread-safe lookup.
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};

use crate::sandbox::strip_verbatim_prefix;
use crate::tools::AgentTools;

const MAX_ALIAS_LEN: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceSpec {
    pub alias: Option<String>,
    pub path: PathBuf,
}

impl WorkspaceSpec {
    /// Parse either `DIR` or `alias=DIR` (when `=` precedes any `/`).
    pub fn parse(raw: &str) -> Result<Self, String> {
        if raw.is_empty() {
            return Err("--root must be a non-empty existing directory".into());
        }
        let eq_pos = raw.find('=');
        let sep_pos = raw.find('/');
        if let Some(eq) = eq_pos
            && sep_pos.is_none_or(|sep| eq < sep)
        {
            let alias = &raw[..eq];
            let dir = &raw[eq + 1..];
            if alias.is_empty() || dir.is_empty() {
                return Err(format!("invalid --root '{raw}': expected [alias=]DIR"));
            }
            validate_workspace_alias(alias)?;
            return Ok(Self {
                alias: Some(alias.to_owned()),
                path: PathBuf::from(dir),
            });
        }
        Ok(Self {
            alias: None,
            path: PathBuf::from(raw),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceEntry {
    pub name: String,
    pub root: String,
    pub is_default: bool,
}

pub fn validate_workspace_alias(alias: &str) -> Result<(), String> {
    if alias.is_empty() || alias.len() > MAX_ALIAS_LEN {
        return Err(format!(
            "workspace alias '{alias}' must be 1..={MAX_ALIAS_LEN} characters"
        ));
    }
    if !alias
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(format!(
            "workspace alias '{alias}' must match [A-Za-z0-9_-]+"
        ));
    }
    Ok(())
}

pub fn derive_workspace_alias(root: &Path, used_lower: &HashSet<String>) -> String {
    let raw_base = root
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("default");
    let sanitized: String = raw_base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = sanitized.trim_matches('-');
    let base = if trimmed.is_empty() {
        "workspace"
    } else {
        let max = MAX_ALIAS_LEN.saturating_sub(16);
        &trimmed[..trimmed.len().min(max)]
    };
    if !used_lower.contains(&base.to_ascii_lowercase()) {
        return base.to_owned();
    }
    let mut index = 2usize;
    loop {
        let candidate = format!("{base}-{index}");
        if !used_lower.contains(&candidate.to_ascii_lowercase()) {
            return candidate;
        }
        index += 1;
    }
}

struct RegistryState {
    default_name: String,
    workspaces: Vec<(String, Arc<AgentTools>)>,
}

impl RegistryState {
    fn used_aliases_lower(&self) -> HashSet<String> {
        self.workspaces
            .iter()
            .map(|(name, _)| name.to_ascii_lowercase())
            .collect()
    }

    fn find_index(&self, name: &str) -> Option<usize> {
        self.workspaces
            .iter()
            .position(|(existing, _)| existing.eq_ignore_ascii_case(name))
    }

    fn available_summary(&self) -> String {
        self.workspaces
            .iter()
            .map(|(name, _)| {
                if name.eq_ignore_ascii_case(&self.default_name) {
                    format!("{name} (default)")
                } else {
                    name.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn entry_for(&self, name: &str, tools: &AgentTools) -> WorkspaceEntry {
        WorkspaceEntry {
            name: name.to_owned(),
            root: strip_verbatim_prefix(tools.root()).display().to_string(),
            is_default: name.eq_ignore_ascii_case(&self.default_name),
        }
    }
}

/// Thread-safe registry of named workspaces served by one GemiNix gateway.
#[derive(Clone)]
pub struct WorkspaceRegistry {
    inner: Arc<RwLock<RegistryState>>,
}

impl WorkspaceRegistry {
    pub fn new(default_alias: Option<&str>, tools: AgentTools) -> Result<Self, String> {
        let empty = HashSet::new();
        let name = match default_alias {
            Some(alias) => {
                validate_workspace_alias(alias)?;
                alias.to_owned()
            }
            None => derive_workspace_alias(tools.root(), &empty),
        };
        Ok(Self {
            inner: Arc::new(RwLock::new(RegistryState {
                default_name: name.clone(),
                workspaces: vec![(name, Arc::new(tools))],
            })),
        })
    }

    pub fn from_single(tools: AgentTools) -> Self {
        let empty = HashSet::new();
        let name = derive_workspace_alias(tools.root(), &empty);
        Self {
            inner: Arc::new(RwLock::new(RegistryState {
                default_name: name.clone(),
                workspaces: vec![(name, Arc::new(tools))],
            })),
        }
    }

    pub fn len(&self) -> usize {
        self.inner
            .read()
            .expect("workspace registry poisoned")
            .workspaces
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn default_name(&self) -> String {
        self.inner
            .read()
            .expect("workspace registry poisoned")
            .default_name
            .clone()
    }

    pub fn default_tools(&self) -> Arc<AgentTools> {
        let guard = self.inner.read().expect("workspace registry poisoned");
        guard
            .find_index(&guard.default_name)
            .map(|idx| Arc::clone(&guard.workspaces[idx].1))
            .unwrap_or_else(|| Arc::clone(&guard.workspaces[0].1))
    }

    pub fn list(&self) -> Vec<WorkspaceEntry> {
        let guard = self.inner.read().expect("workspace registry poisoned");
        guard
            .workspaces
            .iter()
            .map(|(name, tools)| guard.entry_for(name, tools))
            .collect()
    }

    pub fn get(&self, name: Option<&str>) -> Result<(String, Arc<AgentTools>), String> {
        let guard = self.inner.read().expect("workspace registry poisoned");
        let target = match name {
            None => guard.default_name.as_str(),
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err("workspace name cannot be empty".into());
                }
                trimmed
            }
        };
        if let Some(idx) = guard.find_index(target) {
            let (resolved, tools) = &guard.workspaces[idx];
            return Ok((resolved.clone(), Arc::clone(tools)));
        }
        Err(format!(
            "unknown workspace '{target}'; available workspaces: {}",
            guard.available_summary()
        ))
    }

    pub fn find_by_root(&self, canonical_root: &Path) -> Option<(String, Arc<AgentTools>)> {
        let guard = self.inner.read().expect("workspace registry poisoned");
        guard
            .workspaces
            .iter()
            .find(|(_, tools)| tools.root() == canonical_root)
            .map(|(name, tools)| (name.clone(), Arc::clone(tools)))
    }

    pub fn add(&self, alias: Option<&str>, tools: AgentTools) -> Result<WorkspaceEntry, String> {
        let mut guard = self.inner.write().expect("workspace registry poisoned");
        if let Some((existing, _)) = guard
            .workspaces
            .iter()
            .find(|(_, existing_tools)| existing_tools.root() == tools.root())
        {
            return Err(format!(
                "workspace root '{}' is already registered as '{existing}'",
                strip_verbatim_prefix(tools.root()).display()
            ));
        }
        let used = guard.used_aliases_lower();
        let name = match alias {
            Some(explicit) => {
                validate_workspace_alias(explicit)?;
                if used.contains(&explicit.to_ascii_lowercase()) {
                    return Err(format!(
                        "workspace alias '{explicit}' is already registered"
                    ));
                }
                explicit.to_owned()
            }
            None => derive_workspace_alias(tools.root(), &used),
        };
        let entry = guard.entry_for(&name, &tools);
        guard.workspaces.push((name, Arc::new(tools)));
        Ok(entry)
    }

    pub fn set_default(&self, name: &str) -> Result<(String, WorkspaceEntry), String> {
        let mut guard = self.inner.write().expect("workspace registry poisoned");
        let trimmed = name.trim();
        let Some(idx) = guard.find_index(trimmed) else {
            return Err(format!(
                "unknown workspace '{trimmed}'; available workspaces: {}",
                guard.available_summary()
            ));
        };
        let previous = guard.default_name.clone();
        let canonical_name = guard.workspaces[idx].0.clone();
        guard.default_name = canonical_name.clone();
        let entry = guard.entry_for(&canonical_name, &guard.workspaces[idx].1);
        Ok((previous, entry))
    }

    /// Replace the active default workspace slot in-place, retiring its previous `AgentTools`.
    pub fn replace_default(&self, tools: AgentTools) -> (String, Arc<AgentTools>) {
        let mut guard = self.inner.write().expect("workspace registry poisoned");
        let idx = guard.find_index(&guard.default_name).unwrap_or(0);
        let name = guard.workspaces[idx].0.clone();
        let next = Arc::new(tools);
        let prev = std::mem::replace(&mut guard.workspaces[idx].1, Arc::clone(&next));
        prev.retire();
        (name, next)
    }

    /// Remove a registered workspace by alias, retiring its `AgentTools`.
    /// Promotes the first remaining workspace if the default was removed.
    pub fn remove(&self, name: &str) -> Result<(WorkspaceEntry, Arc<AgentTools>, String), String> {
        let mut guard = self.inner.write().expect("workspace registry poisoned");
        if guard.workspaces.len() <= 1 {
            return Err("cannot remove the last remaining workspace".into());
        }
        let trimmed = name.trim();
        let Some(idx) = guard.find_index(trimmed) else {
            return Err(format!(
                "unknown workspace '{trimmed}'; available workspaces: {}",
                guard.available_summary()
            ));
        };
        let (removed_name, removed_tools) = guard.workspaces.remove(idx);
        let was_default = removed_name.eq_ignore_ascii_case(&guard.default_name);
        if was_default {
            guard.default_name = guard.workspaces[0].0.clone();
        }
        removed_tools.retire();
        let entry = WorkspaceEntry {
            name: removed_name,
            root: strip_verbatim_prefix(removed_tools.root())
                .display()
                .to_string(),
            is_default: was_default,
        };
        Ok((entry, removed_tools, guard.default_name.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn make_tools(root: &Path, allowlist: &Path) -> AgentTools {
        AgentTools::new(root, allowlist).unwrap()
    }

    #[test]
    fn parses_workspace_specs_and_validates_aliases() {
        assert_eq!(
            WorkspaceSpec::parse("/tmp/repo").unwrap(),
            WorkspaceSpec {
                alias: None,
                path: PathBuf::from("/tmp/repo"),
            }
        );
        assert_eq!(
            WorkspaceSpec::parse("backend=/tmp/repo").unwrap(),
            WorkspaceSpec {
                alias: Some("backend".into()),
                path: PathBuf::from("/tmp/repo"),
            }
        );
        assert_eq!(
            WorkspaceSpec::parse("/tmp/dir=with=equals").unwrap(),
            WorkspaceSpec {
                alias: None,
                path: PathBuf::from("/tmp/dir=with=equals"),
            }
        );
        assert!(WorkspaceSpec::parse("").is_err());
        assert!(WorkspaceSpec::parse("=/tmp/repo").is_err());
        assert!(WorkspaceSpec::parse("bad alias=/tmp/repo").is_err());
        assert!(WorkspaceSpec::parse("only_alias=").is_err());
    }

    #[test]
    fn registry_adds_switches_dedupes_and_removes_workspaces() {
        let temp = tempdir().unwrap();
        let allowlist = temp.path().join("allowlist.toml");
        fs::write(&allowlist, include_str!("../allowlist.toml")).unwrap();
        let ws_a = temp.path().join("app");
        let ws_b = temp.path().join("nested").join("app");
        let ws_c = temp.path().join("lib");
        fs::create_dir_all(&ws_a).unwrap();
        fs::create_dir_all(&ws_b).unwrap();
        fs::create_dir_all(&ws_c).unwrap();

        let reg = WorkspaceRegistry::new(None, make_tools(&ws_a, &allowlist)).unwrap();
        assert_eq!(reg.default_name(), "app");
        assert_eq!(reg.len(), 1);

        // Duplicate root rejected
        assert!(reg.add(Some("dup"), make_tools(&ws_a, &allowlist)).is_err());
        // Duplicate alias (case-insensitive) rejected
        assert!(reg.add(Some("APP"), make_tools(&ws_b, &allowlist)).is_err());

        // Auto-derived alias deduplicates basename collisions (`app-2`)
        let entry_b = reg.add(None, make_tools(&ws_b, &allowlist)).unwrap();
        assert_eq!(entry_b.name, "app-2");
        assert!(!entry_b.is_default);

        // Explicit alias
        let entry_c = reg
            .add(Some("shared"), make_tools(&ws_c, &allowlist))
            .unwrap();
        assert_eq!(entry_c.name, "shared");
        assert_eq!(reg.len(), 3);

        // Case-insensitive lookup and unknown error with available list
        let (resolved, tools) = reg.get(Some("SHARED")).unwrap();
        assert_eq!(resolved, "shared");
        assert_eq!(tools.root(), fs::canonicalize(&ws_c).unwrap());
        let missing = reg.get(Some("nope")).err().unwrap();
        assert!(missing.contains("app (default)") && missing.contains("shared"));

        // Switch default
        let (prev, next) = reg.set_default("shared").unwrap();
        assert_eq!(prev, "app");
        assert!(next.is_default);
        assert_eq!(reg.default_name(), "shared");

        // Remove current default promotes first remaining
        let (removed, _, new_default) = reg.remove("shared").unwrap();
        assert_eq!(removed.name, "shared");
        assert_eq!(new_default, "app");
        assert_eq!(reg.len(), 2);

        // Cannot remove last remaining
        reg.remove("app-2").unwrap();
        assert!(reg.remove("app").is_err());
    }
}
