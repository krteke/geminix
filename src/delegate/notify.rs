use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use crate::gemini_dom::{ApprovalCardInfo, ApprovalDecision};
use crate::guard::truncate_utf8;
use crate::redact::{Redactor, TextKind};

use super::supervisor::DelegateSupervisor;

const MAX_TITLE_BYTES: usize = 96;
const MAX_BODY_BYTES: usize = 320;
const NOTIFY_TIMEOUT_MS: u32 = 60_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ApprovalNotificationPlan {
    /// Concrete redacted operation details + unique clickable `allow_once` button + fingerprint.
    InteractiveAllow {
        summary: String,
        body: String,
        fingerprint: u32,
        allow_label: String,
        deny_label: Option<String>,
    },
    /// Concrete redacted details, but no blind-click action button (missing/ambiguous button or fail-fast).
    InfoOnly { summary: String, body: String },
    /// No concrete operation details parsed; suppress generic popup to avoid duplicating Chromium's notification.
    SuppressDuplicate,
}

pub(super) fn desktop_notify_disabled(value: Option<&str>) -> bool {
    value.is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
}

fn notifications_muted(no_notify: bool) -> bool {
    no_notify
        || cfg!(test)
        || desktop_notify_disabled(std::env::var("GEMINIX_NO_NOTIFY").ok().as_deref())
}

pub(super) fn plan_approval_notification(
    card: Option<&ApprovalCardInfo>,
    redactor: &Redactor,
    allow_actions: bool,
) -> ApprovalNotificationPlan {
    let Some(card) = card else {
        return ApprovalNotificationPlan::SuppressDuplicate;
    };

    let details = redactor.redact(TextKind::Source, card.details.trim());
    let details = details.trim();
    if details.is_empty() {
        return ApprovalNotificationPlan::SuppressDuplicate;
    }

    let raw_title = redactor.redact(TextKind::Source, card.title.trim());
    let title = raw_title.trim();
    let summary = if title.is_empty() {
        "GemiNix - Approval Required".to_owned()
    } else {
        format!("GemiNix: {}", truncate_utf8(title, MAX_TITLE_BYTES, "..."))
    };
    let body = truncate_utf8(details, MAX_BODY_BYTES, "...");

    if allow_actions
        && card.fingerprint != 0
        && let Some(allow_btn) = card.allow_once.as_ref()
        && allow_btn.point.is_some()
        && !allow_btn.label.trim().is_empty()
    {
        let deny_label = card
            .deny
            .as_ref()
            .filter(|btn| btn.point.is_some() && !btn.label.trim().is_empty())
            .map(|btn| btn.label.trim().to_owned());
        return ApprovalNotificationPlan::InteractiveAllow {
            summary,
            body,
            fingerprint: card.fingerprint,
            allow_label: allow_btn.label.trim().to_owned(),
            deny_label,
        };
    }

    ApprovalNotificationPlan::InfoOnly { summary, body }
}

pub(super) fn spawn_interactive_approval_notification(
    sup: Arc<DelegateSupervisor>,
    task_id: String,
    card: Option<ApprovalCardInfo>,
    redactor: Redactor,
    no_notify: bool,
    dismiss: CancellationToken,
) {
    if notifications_muted(no_notify) {
        return;
    }
    let plan = plan_approval_notification(card.as_ref(), &redactor, true);
    spawn_notification_plan(Some((sup, task_id)), plan, Some(dismiss));
}

pub(super) fn spawn_info_approval_notification(
    card: Option<ApprovalCardInfo>,
    redactor: Redactor,
    no_notify: bool,
) {
    if notifications_muted(no_notify) {
        return;
    }
    let plan = plan_approval_notification(card.as_ref(), &redactor, false);
    spawn_notification_plan(None, plan, None);
}

#[cfg(target_os = "linux")]
fn spawn_notification_plan(
    target: Option<(Arc<DelegateSupervisor>, String)>,
    plan: ApprovalNotificationPlan,
    dismiss: Option<CancellationToken>,
) {
    if matches!(plan, ApprovalNotificationPlan::SuppressDuplicate) {
        return;
    }
    tokio::spawn(async move {
        use notify_rust::{Notification, Timeout};

        match plan {
            ApprovalNotificationPlan::SuppressDuplicate => {}
            ApprovalNotificationPlan::InfoOnly { summary, body } => {
                let Ok(handle) = Notification::new()
                    .appname("GemiNix")
                    .summary(&summary)
                    .body(&body)
                    .timeout(Timeout::Milliseconds(NOTIFY_TIMEOUT_MS))
                    .show_async()
                    .await
                else {
                    return;
                };
                if let Some(tok) = dismiss {
                    tok.cancelled().await;
                    handle.close_async().await;
                }
            }
            ApprovalNotificationPlan::InteractiveAllow {
                summary,
                body,
                fingerprint,
                allow_label,
                deny_label,
            } => {
                let mut notification = Notification::new();
                notification
                    .appname("GemiNix")
                    .summary(&summary)
                    .body(&body)
                    .timeout(Timeout::Milliseconds(NOTIFY_TIMEOUT_MS))
                    .action("allow", &allow_label);
                if let Some(deny) = &deny_label {
                    notification.action("deny", deny);
                }
                let Ok(handle) = notification.show_async().await else {
                    return;
                };

                let chosen = wait_for_choice(&handle, dismiss).await;
                let Some((sup, task_id)) = target else {
                    return;
                };
                match chosen.as_deref() {
                    Some("allow") => {
                        let _ = sup
                            .approve(&task_id, ApprovalDecision::AllowOnce, Some(fingerprint))
                            .await;
                    }
                    Some("deny") => {
                        let _ = sup
                            .approve(&task_id, ApprovalDecision::Deny, Some(fingerprint))
                            .await;
                    }
                    _ => {}
                }
            }
        }
    });
}

#[cfg(target_os = "linux")]
async fn wait_for_choice(
    handle: &notify_rust::NotificationHandle,
    dismiss: Option<CancellationToken>,
) -> Option<String> {
    use notify_rust::NotificationResponse;

    let mut chosen: Option<String> = None;
    let wait_fut = handle.wait_for_action_async(|resp| {
        if let NotificationResponse::Action(action) = resp {
            chosen = Some(action.clone());
        }
    });

    if let Some(tok) = dismiss {
        tokio::select! {
            _ = tok.cancelled() => {
                handle.close_async().await;
                return None;
            }
            _ = wait_fut => {}
        }
    } else {
        wait_fut.await;
    }
    chosen
}

#[cfg(not(target_os = "linux"))]
fn spawn_notification_plan(
    _target: Option<(Arc<DelegateSupervisor>, String)>,
    _plan: ApprovalNotificationPlan,
    _dismiss: Option<CancellationToken>,
) {
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gemini_dom::{ApprovalButtonInfo, DomPoint};
    use crate::redact::{RedactionConfig, Redactor};

    fn redactor() -> Redactor {
        Redactor::new(&RedactionConfig::default(), None).expect("default redactor")
    }

    fn btn(label: &str, with_point: bool) -> ApprovalButtonInfo {
        ApprovalButtonInfo {
            label: label.to_owned(),
            point: with_point.then_some(DomPoint {
                x: 10.0,
                y: 20.0,
                w: 80.0,
                h: 32.0,
            }),
        }
    }

    #[test]
    fn desktop_notify_disabled_parses_env_values() {
        for value in ["1", "true", "TRUE"] {
            assert!(desktop_notify_disabled(Some(value)), "{value}");
        }
        assert!(!desktop_notify_disabled(Some("0")));
        assert!(!desktop_notify_disabled(None));
    }

    #[test]
    fn suppresses_when_card_missing_or_details_empty() {
        let r = redactor();
        assert_eq!(
            plan_approval_notification(None, &r, true),
            ApprovalNotificationPlan::SuppressDuplicate
        );
        let empty_card = ApprovalCardInfo {
            title: "Allow tool?".into(),
            details: "   ".into(),
            fingerprint: 42,
            scope: "once".into(),
            allow_once: Some(btn("Allow", true)),
            always_allow: None,
            deny: Some(btn("Deny", true)),
        };
        assert_eq!(
            plan_approval_notification(Some(&empty_card), &r, true),
            ApprovalNotificationPlan::SuppressDuplicate
        );
    }

    #[test]
    fn plans_interactive_allow_with_redacted_details_when_button_is_unique() {
        let r = redactor();
        let card = ApprovalCardInfo {
            title: "Allow geminix tool?".into(),
            details: "safe_patch with token ghp_1234567890abcdef1234567890abcdef1234".into(),
            fingerprint: 0xdead_beef,
            scope: "once".into(),
            allow_once: Some(btn("Allow once", true)),
            always_allow: None,
            deny: Some(btn("Deny", true)),
        };
        match plan_approval_notification(Some(&card), &r, true) {
            ApprovalNotificationPlan::InteractiveAllow {
                summary,
                body,
                fingerprint,
                allow_label,
                deny_label,
            } => {
                assert_eq!(summary, "GemiNix: Allow geminix tool?");
                assert!(body.contains("safe_patch"));
                assert!(!body.contains("ghp_1234567890"));
                assert_eq!(fingerprint, 0xdead_beef);
                assert_eq!(allow_label, "Allow once");
                assert_eq!(deny_label.as_deref(), Some("Deny"));
            }
            other => panic!("expected InteractiveAllow, got {other:?}"),
        }
    }

    #[test]
    fn falls_back_to_info_only_when_allow_button_missing_or_pointless_or_fail_fast() {
        let r = redactor();
        let no_point = ApprovalCardInfo {
            title: "Allow tool?".into(),
            details: "read_file Cargo.toml".into(),
            fingerprint: 7,
            scope: "once".into(),
            allow_once: Some(btn("Allow", false)),
            always_allow: None,
            deny: None,
        };
        assert!(matches!(
            plan_approval_notification(Some(&no_point), &r, true),
            ApprovalNotificationPlan::InfoOnly { .. }
        ));

        let valid_btn = ApprovalCardInfo {
            allow_once: Some(btn("Allow", true)),
            ..no_point
        };
        assert!(matches!(
            plan_approval_notification(Some(&valid_btn), &r, false),
            ApprovalNotificationPlan::InfoOnly { .. }
        ));
    }
}
