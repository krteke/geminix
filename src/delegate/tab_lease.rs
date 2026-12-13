use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

use crate::cdp::{CdpClient, CdpTarget, open_tab};
use crate::gemini_dom::{DomSelectors, probe_page};
use crate::paths::AppPaths;
use crate::runtime_state::RuntimeState;
use crate::sandbox::strip_verbatim_prefix;

use super::session::{
    DelegateSession, is_fresh_gemini_app_url, is_specific_gemini_chat_url, load_session_with,
    save_session_with,
};
use super::{DelegateError, DelegateErrorKind, GEMINI_APP_URL};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TabLeaseState {
    Idle,
    Busy,
    Suspended,
    Dirty,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TabLease {
    pub target_id: String,
    pub cdp_port: u16,
    pub chat_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    pub workspace_root: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mentioned_app: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_model: Option<String>,
    pub state: TabLeaseState,
    pub leased_at: String,
    pub updated_at: String,
}

pub(super) struct TabAcquireParams {
    pub(super) cdp_port: u16,
    pub(super) targets: Vec<CdpTarget>,
    pub(super) selectors: DomSelectors,
    pub(super) task_id: String,
    pub(super) workspace_root: PathBuf,
    pub(super) continue_chat: bool,
    pub(super) isolation_branch: Option<String>,
    pub(super) mention: Option<String>,
    pub(super) persist_legacy_session: bool,
    pub(super) paths: Option<AppPaths>,
}

pub(super) struct AcquiredTab {
    pub(super) target: CdpTarget,
    pub(super) skip_mention: bool,
    pub(super) opened_new_tab: bool,
    pub(super) session_hint: Option<DelegateSession>,
}

pub struct TabLeaseStore {
    leases: Mutex<HashMap<String, TabLease>>,
    select_lock: tokio::sync::Mutex<()>,
    runtime: Option<Arc<RuntimeState>>,
}

impl TabLeaseStore {
    pub fn new(runtime: Option<Arc<RuntimeState>>) -> Self {
        Self {
            leases: Mutex::new(HashMap::new()),
            select_lock: tokio::sync::Mutex::new(()),
            runtime,
        }
    }

    pub fn reconcile_startup(&self) -> Vec<String> {
        let mut crashed_tasks = Vec::new();
        let disk_leases = self
            .runtime
            .as_ref()
            .and_then(|rt| rt.tab_leases().ok())
            .unwrap_or_default();
        let now = now_rfc3339();
        let mut guard = self.leases.lock().expect("tab_leases mutex poisoned");
        guard.clear();
        for mut lease in disk_leases {
            if matches!(lease.state, TabLeaseState::Busy | TabLeaseState::Suspended) {
                if let Some(id) = lease.task_id.take() {
                    crashed_tasks.push(id);
                }
                lease.state = TabLeaseState::Dirty;
                lease.isolation_branch = None;
                lease.updated_at = now.clone();
            }
            guard.insert(lease.target_id.clone(), lease);
        }
        self.persist_locked(&guard);
        crashed_tasks
    }

    pub fn snapshot(&self) -> Vec<TabLease> {
        let guard = self.leases.lock().expect("tab_leases mutex poisoned");
        let mut list: Vec<TabLease> = guard.values().cloned().collect();
        list.sort_by(|a, b| a.target_id.cmp(&b.target_id));
        list
    }

    pub fn tab_state_for_task(&self, task_id: &str) -> Option<TabLeaseState> {
        let guard = self.leases.lock().expect("tab_leases mutex poisoned");
        guard
            .values()
            .find(|lease| lease.task_id.as_deref() == Some(task_id))
            .map(|lease| lease.state)
    }

    pub(super) async fn acquire_for_task(
        self: std::sync::Arc<Self>,
        params: TabAcquireParams,
    ) -> Result<AcquiredTab, DelegateError> {
        let _select_guard = self.select_lock.lock().await;
        let canonical_ws = canonicalize_root(&params.workspace_root);
        let legacy_session = if params.continue_chat {
            load_session_with(params.paths.as_ref(), &canonical_ws)
        } else {
            None
        };

        let pages: Vec<CdpTarget> = params
            .targets
            .into_iter()
            .filter(|t| t.target_type == "page" && t.web_socket_debugger_url.is_some())
            .collect();
        let live_ids: HashSet<String> = pages.iter().map(|t| t.id.clone()).collect();

        let (continue_choice, fresh_candidates) = {
            let mut guard = self.leases.lock().expect("tab_leases mutex poisoned");
            guard.retain(|id, lease| lease.cdp_port != params.cdp_port || live_ids.contains(id));
            self.persist_locked(&guard);

            if params.continue_chat {
                let choice =
                    pick_continue_tab(&guard, &pages, &canonical_ws, legacy_session.as_ref())?;
                (Some(choice), Vec::new())
            } else {
                let blocked_ids: HashSet<String> = guard
                    .values()
                    .filter(|lease| lease.state != TabLeaseState::Idle)
                    .map(|lease| lease.target_id.clone())
                    .collect();
                let candidates: Vec<CdpTarget> = pages
                    .iter()
                    .filter(|t| {
                        is_fresh_gemini_app_url(&t.url) && !blocked_ids.contains(t.id.as_str())
                    })
                    .cloned()
                    .collect();
                (None, candidates)
            }
        };

        let (target, skip_mention, opened_new_tab, session_hint) =
            if let Some((target, hint)) = continue_choice {
                (target, true, false, hint)
            } else {
                let mut picked = None;
                for candidate in fresh_candidates {
                    let Some(ws_url) = candidate.web_socket_debugger_url.as_deref() else {
                        continue;
                    };
                    let Ok(cdp) = CdpClient::connect(ws_url, Duration::from_secs(2)).await else {
                        continue;
                    };
                    let Ok(Ok(probe)) = tokio::time::timeout(
                        Duration::from_secs(2),
                        probe_page(&cdp, &params.selectors),
                    )
                    .await
                    else {
                        continue;
                    };
                    let url_ok = probe.url.is_empty() || is_fresh_gemini_app_url(&probe.url);
                    if url_ok
                        && probe.input_ready
                        && probe.reply_count == 0
                        && !probe.generating
                        && !probe.approval_card_visible
                        && !probe.login_redirect
                        && !probe.captcha_required
                        && !probe.rate_limited
                    {
                        picked = Some(candidate);
                        break;
                    }
                }
                if let Some(tab) = picked {
                    (tab, false, false, None)
                } else {
                    let tab = open_tab(params.cdp_port, GEMINI_APP_URL, Duration::from_secs(5))
                        .await
                        .map_err(|e| {
                            DelegateError::new(
                                DelegateErrorKind::CdpUnavailable,
                                format!("failed to open Gemini tab via CDP: {e}"),
                            )
                        })?;
                    (tab, false, true, None)
                }
            };

        let now = now_rfc3339();
        let mut guard = self.leases.lock().expect("tab_leases mutex poisoned");
        let existing_leased_at = guard
            .get(&target.id)
            .map(|l| l.leased_at.clone())
            .unwrap_or_else(|| now.clone());
        let lease = TabLease {
            target_id: target.id.clone(),
            cdp_port: params.cdp_port,
            chat_url: if !target.url.is_empty() {
                target.url.clone()
            } else {
                session_hint
                    .as_ref()
                    .map(|s| s.chat_url.clone())
                    .unwrap_or_default()
            },
            task_id: Some(params.task_id),
            workspace_root: canonical_ws.clone(),
            isolation_branch: params.isolation_branch,
            mentioned_app: if skip_mention {
                session_hint.as_ref().and_then(|s| s.mentioned_app.clone())
            } else {
                params.mention
            },
            ui_mode: session_hint.as_ref().and_then(|s| s.ui_mode.clone()),
            web_model: session_hint.as_ref().and_then(|s| s.web_model.clone()),
            state: TabLeaseState::Busy,
            leased_at: existing_leased_at,
            updated_at: now,
        };
        guard.insert(target.id.clone(), lease.clone());
        self.persist_locked(&guard);
        drop(guard);

        if params.persist_legacy_session && is_specific_gemini_chat_url(&lease.chat_url) {
            let _ = save_session_with(
                params.paths.as_ref(),
                &canonical_ws,
                &session_from_lease(&lease),
            );
        }

        Ok(AcquiredTab {
            target,
            skip_mention,
            opened_new_tab,
            session_hint,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn observe_url(
        &self,
        target_id: &str,
        task_id: &str,
        candidate_url: &str,
        ui_mode: Option<&str>,
        web_model: Option<&str>,
        persist_legacy_session: bool,
        paths: Option<&AppPaths>,
    ) {
        if candidate_url.is_empty() {
            return;
        }
        let mut guard = self.leases.lock().expect("tab_leases mutex poisoned");
        let Some(lease) = guard.get_mut(target_id) else {
            return;
        };
        if lease.task_id.as_deref() != Some(task_id) {
            return;
        }
        let mut changed = false;
        if lease.chat_url != candidate_url
            && (is_specific_gemini_chat_url(candidate_url)
                || !is_specific_gemini_chat_url(&lease.chat_url))
        {
            lease.chat_url = candidate_url.to_owned();
            changed = true;
        }
        if ui_mode.is_some() && lease.ui_mode.as_deref() != ui_mode {
            lease.ui_mode = ui_mode.map(str::to_owned);
            changed = true;
        }
        if web_model.is_some() && lease.web_model.as_deref() != web_model {
            lease.web_model = web_model.map(str::to_owned);
            changed = true;
        }
        if !changed {
            return;
        }
        lease.updated_at = now_rfc3339();
        let snapshot = lease.clone();
        self.persist_locked(&guard);
        drop(guard);

        if persist_legacy_session && is_specific_gemini_chat_url(&snapshot.chat_url) {
            let _ = save_session_with(
                paths,
                &snapshot.workspace_root,
                &session_from_lease(&snapshot),
            );
        }
    }

    pub fn mark_suspended(&self, target_id: &str, task_id: &str) {
        let mut guard = self.leases.lock().expect("tab_leases mutex poisoned");
        if let Some(lease) = guard.get_mut(target_id)
            && lease.task_id.as_deref() == Some(task_id)
        {
            lease.state = TabLeaseState::Suspended;
            lease.updated_at = now_rfc3339();
            self.persist_locked(&guard);
        }
    }

    pub fn mark_resumed(&self, target_id: &str, task_id: &str) {
        let mut guard = self.leases.lock().expect("tab_leases mutex poisoned");
        if let Some(lease) = guard.get_mut(target_id)
            && lease.task_id.as_deref() == Some(task_id)
        {
            lease.state = TabLeaseState::Busy;
            lease.updated_at = now_rfc3339();
            self.persist_locked(&guard);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn finish_task(
        &self,
        target_id: &str,
        task_id: &str,
        final_state: TabLeaseState,
        final_url: Option<&str>,
        ui_mode: Option<&str>,
        web_model: Option<&str>,
        persist_legacy_session: bool,
        paths: Option<&AppPaths>,
    ) {
        let mut guard = self.leases.lock().expect("tab_leases mutex poisoned");
        let Some(lease) = guard.get_mut(target_id) else {
            return;
        };
        if lease.task_id.as_deref() != Some(task_id) {
            return;
        }
        lease.state = final_state;
        lease.task_id = None;
        lease.isolation_branch = None;
        if let Some(url) = final_url.filter(|u| !u.is_empty())
            && (is_specific_gemini_chat_url(url) || !is_specific_gemini_chat_url(&lease.chat_url))
        {
            lease.chat_url = url.to_owned();
        }
        if let Some(mode) = ui_mode {
            lease.ui_mode = Some(mode.to_owned());
        }
        if let Some(model) = web_model {
            lease.web_model = Some(model.to_owned());
        }
        lease.updated_at = now_rfc3339();
        let snapshot = lease.clone();
        self.persist_locked(&guard);
        drop(guard);

        if persist_legacy_session
            && final_state == TabLeaseState::Idle
            && is_specific_gemini_chat_url(&snapshot.chat_url)
        {
            let _ = save_session_with(
                paths,
                &snapshot.workspace_root,
                &session_from_lease(&snapshot),
            );
        }
    }

    pub(super) fn release_failed_launch(
        &self,
        target_id: &str,
        task_id: &str,
        opened_new_tab: bool,
        mark_dirty: bool,
    ) {
        let mut guard = self.leases.lock().expect("tab_leases mutex poisoned");
        let matching = guard
            .get(target_id)
            .is_some_and(|l| l.task_id.as_deref() == Some(task_id));
        if !matching {
            return;
        }
        if opened_new_tab && !mark_dirty {
            guard.remove(target_id);
        } else if let Some(lease) = guard.get_mut(target_id) {
            lease.state = if mark_dirty {
                TabLeaseState::Dirty
            } else {
                TabLeaseState::Idle
            };
            lease.task_id = None;
            lease.isolation_branch = None;
            lease.updated_at = now_rfc3339();
        }
        self.persist_locked(&guard);
    }

    fn persist_locked(&self, guard: &HashMap<String, TabLease>) {
        if let Some(rt) = &self.runtime {
            let mut list: Vec<TabLease> = guard.values().cloned().collect();
            list.sort_by(|a, b| a.target_id.cmp(&b.target_id));
            let _ = rt.set_tab_leases(&list);
        }
    }
}

fn pick_continue_tab(
    leases: &HashMap<String, TabLease>,
    pages: &[CdpTarget],
    canonical_ws: &Path,
    legacy_session: Option<&DelegateSession>,
) -> Result<(CdpTarget, Option<DelegateSession>), DelegateError> {
    let mut matching_leases: Vec<&TabLease> = leases
        .values()
        .filter(|l| l.workspace_root == canonical_ws)
        .collect();
    matching_leases.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));

    for lease in &matching_leases {
        let Some(target) = pages.iter().find(|t| {
            t.id == lease.target_id || (!lease.chat_url.is_empty() && t.url == lease.chat_url)
        }) else {
            continue;
        };
        match lease.state {
            TabLeaseState::Idle => {
                return Ok((target.clone(), Some(session_from_lease(lease))));
            }
            TabLeaseState::Busy | TabLeaseState::Suspended => {
                return Err(DelegateError::new(
                    DelegateErrorKind::WorkspaceConflict,
                    format!(
                        "tab {} for workspace '{}' is currently occupied by task {:?}; wait or start a fresh tab with --new-chat",
                        lease.target_id,
                        canonical_ws.display(),
                        lease.task_id
                    ),
                ));
            }
            TabLeaseState::Dirty => {
                continue;
            }
        }
    }

    if let Some(sess) = legacy_session
        && let Some(found) = pages
            .iter()
            .find(|t| t.id == sess.target_id || t.url == sess.chat_url)
    {
        if let Some(occupied) = leases.get(&found.id)
            && occupied.state != TabLeaseState::Idle
        {
            return Err(DelegateError::new(
                DelegateErrorKind::WorkspaceConflict,
                format!(
                    "tab {} is currently {:?} and cannot be reused for --continue; use --new-chat",
                    found.id, occupied.state
                ),
            ));
        }
        return Ok((found.clone(), Some(sess.clone())));
    }

    if let Some(dirty) = matching_leases
        .iter()
        .find(|l| l.state == TabLeaseState::Dirty && pages.iter().any(|p| p.id == l.target_id))
    {
        return Err(DelegateError::new(
            DelegateErrorKind::WorkspaceConflict,
            format!(
                "tab {} from previous session is marked dirty after interruption; start a fresh chat with --new-chat",
                dirty.target_id
            ),
        ));
    }

    Err(DelegateError::new(
        DelegateErrorKind::CdpUnavailable,
        "no matching previous delegate session tab found for --continue; start a fresh chat with --new-chat",
    ))
}

fn session_from_lease(lease: &TabLease) -> DelegateSession {
    DelegateSession {
        target_id: lease.target_id.clone(),
        chat_url: lease.chat_url.clone(),
        mentioned_app: lease.mentioned_app.clone(),
        ui_mode: lease.ui_mode.clone(),
        web_model: lease.web_model.clone(),
        updated_at: lease.updated_at.clone(),
    }
}

fn canonicalize_root(path: &Path) -> PathBuf {
    strip_verbatim_prefix(
        fs::canonicalize(path)
            .or_else(|_| std::path::absolute(path))
            .unwrap_or_else(|_| path.to_path_buf()),
    )
}

fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}
