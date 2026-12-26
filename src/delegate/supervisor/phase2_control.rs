use std::sync::Arc;
use std::time::Instant;

use serde_json::json;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::gemini_dom::{ApprovalCardInfo, ApprovalDecision};
use crate::task_bus::TaskStatus;

use super::super::DelegateError;
use super::super::notify::spawn_interactive_approval_notification;
use super::super::session::classify_dom_error;
use super::super::watchdog::{HumanBlock, ReplyBaseline, build_nudge_message};
use super::SupervisorCommand;
use super::phase2::{InnerOutcome, Phase2Runner};

impl Phase2Runner {
    pub(super) async fn handle_command(
        &mut self,
        cmd: Option<SupervisorCommand>,
    ) -> Option<InnerOutcome> {
        match cmd {
            None => Some(self.handle_cancel(true, None).await),
            Some(SupervisorCommand::Cancel {
                abort_inflight,
                reply,
            }) => Some(self.handle_cancel(abort_inflight, Some(reply)).await),
            Some(SupervisorCommand::Approve {
                decision,
                expected_fingerprint,
                reply,
            }) => {
                self.handle_approve(decision, expected_fingerprint, reply)
                    .await;
                None
            }
            Some(SupervisorCommand::Nudge { message, reply }) => {
                self.handle_nudge(message, reply).await;
                None
            }
        }
    }

    pub(super) async fn handle_cancel(
        &mut self,
        abort_inflight: bool,
        pending_cancel_reply: Option<oneshot::Sender<Result<serde_json::Value, DelegateError>>>,
    ) -> InnerOutcome {
        self.dismiss_approval_notification();
        if let Ok(rec) = self.bus.cancel_task(&self.ctx.task_id)
            && rec.status == TaskStatus::Cancelled
        {
            self.bus
                .arm_revocation_barrier(&self.ctx.task_id, TaskStatus::Cancelled);
        }
        if abort_inflight {
            self.sup.host.execution_guard().cancel_all();
        }
        let stop_clean = self.stop_best_effort().await;
        tracing::info!(
            task_id = %self.ctx.task_id,
            abort_inflight,
            stop_clean,
            "supervisor cancelled delegated task"
        );
        self.refresh_chat_url().await;
        let rep = self
            .report_context(self.last_envelope.as_ref())
            .build_final_report(TaskStatus::Cancelled, None, Some("Cancelled".into()));
        InnerOutcome {
            report: rep,
            dirty_tab: !stop_clean,
            pending_cancel_reply,
        }
    }

    async fn handle_approve(
        &mut self,
        decision: ApprovalDecision,
        expected_fingerprint: Option<u32>,
        reply: oneshot::Sender<Result<ApprovalCardInfo, DelegateError>>,
    ) {
        match Box::pin(self.ctx.selectors.click_approval_decision(
            &self.ctx.cdp,
            decision,
            expected_fingerprint,
        ))
        .await
        {
            Ok(card) => {
                tracing::info!(
                    task_id = %self.ctx.task_id,
                    decision = ?decision,
                    fingerprint = card.fingerprint,
                    "applied approval decision on Gemini Web card"
                );
                self.resume_from_approval();
                let _ = reply.send(Ok(card));
            }
            Err(err) => {
                tracing::warn!(
                    task_id = %self.ctx.task_id,
                    decision = ?decision,
                    error = %err,
                    "failed to apply approval decision"
                );
                let _ = reply.send(Err(classify_dom_error(err)));
            }
        }
    }

    async fn handle_nudge(
        &mut self,
        message: Option<String>,
        reply: oneshot::Sender<Result<serde_json::Value, DelegateError>>,
    ) {
        let probe = match Box::pin(self.ctx.selectors.probe_unblocked_page(&self.ctx.cdp)).await {
            Ok(p) => p,
            Err(err) => {
                let _ = reply.send(Err(classify_dom_error(err)));
                return;
            }
        };
        let nudge_msg = match message.filter(|m| !m.trim().is_empty()) {
            Some(custom) => custom,
            None => {
                let rep_text = self
                    .capture_reply(self.stability.last_preview().to_owned())
                    .await;
                build_nudge_message(&self.ctx.task_id, &rep_text)
            }
        };
        match Box::pin(self.ctx.selectors.send_follow_up(&self.ctx.cdp, &nudge_msg)).await {
            Ok(()) => {
                self.ctx.baseline = ReplyBaseline::from_probe(&probe);
                self.stability.reset_idle();
                let total_calls = self
                    .last_envelope
                    .as_ref()
                    .map_or(0, |e| e.mcp_heartbeat.total_calls_for_task);
                let acc_attempts = self
                    .last_envelope
                    .as_ref()
                    .map_or(0, |e| e.task.acceptance_attempts);
                self.nudge_tracker
                    .record_sent(Instant::now(), total_calls, acc_attempts);
                let _ = reply.send(Ok(json!({
                    "nudged": true,
                    "task_id": self.ctx.task_id,
                    "message": nudge_msg,
                })));
            }
            Err(err) => {
                let _ = reply.send(Err(classify_dom_error(err)));
            }
        }
    }

    pub(super) fn suspend_for_approval(&mut self, card: Option<ApprovalCardInfo>) {
        if self.approval_suspended_since.is_none() {
            tracing::info!(
                task_id = %self.ctx.task_id,
                target_id = %self.ctx.target.id,
                "suspending delegated task in awaiting_human for approval card"
            );
            self.approval_suspended_since = Some(Instant::now());
            let _ = self.bus.transition_task(
                &self.ctx.task_id,
                TaskStatus::AwaitingHuman,
                Some(HumanBlock::ApprovalCard.reason().to_owned()),
            );
            self.sup
                .tab_leases
                .mark_suspended(&self.ctx.target.id, &self.ctx.task_id);
        }
        if card.is_some() {
            self.sup.set_approval_card(&self.ctx.task_id, card.clone());
        }
        self.maybe_notify_approval(card);
        self.stability.reset_idle();
    }

    pub(super) fn maybe_notify_approval(&mut self, card: Option<ApprovalCardInfo>) {
        let Some(card) = card else {
            return;
        };
        if card.fingerprint != 0 && self.notified_approval_fingerprint == Some(card.fingerprint) {
            return;
        }
        self.dismiss_approval_notification();
        let dismiss = CancellationToken::new();
        self.notified_approval_fingerprint = (card.fingerprint != 0).then_some(card.fingerprint);
        self.notification_dismiss = Some(dismiss.clone());
        spawn_interactive_approval_notification(
            Arc::clone(&self.sup),
            self.ctx.task_id.clone(),
            Some(card),
            self.ctx.redactor.clone(),
            self.ctx.no_notify,
            dismiss,
        );
    }

    pub(super) fn dismiss_approval_notification(&mut self) {
        if let Some(tok) = self.notification_dismiss.take() {
            tok.cancel();
        }
        self.notified_approval_fingerprint = None;
    }

    pub(super) fn resume_from_approval(&mut self) {
        tracing::info!(
            task_id = %self.ctx.task_id,
            target_id = %self.ctx.target.id,
            "resuming delegated task from approval suspension"
        );
        self.dismiss_approval_notification();
        self.approval_suspended_since = None;
        self.sup.set_approval_card(&self.ctx.task_id, None);
        let _ = self.bus.resume_task(&self.ctx.task_id);
        self.sup
            .tab_leases
            .mark_resumed(&self.ctx.target.id, &self.ctx.task_id);
        self.stability.reset_idle();
        self.nudge_tracker.clear_wait();
    }
}
