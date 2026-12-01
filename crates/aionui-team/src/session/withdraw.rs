//! User withdrawal of unread mailbox messages.
//!
//! A teammate's report can be stale by the time its recipient gets to it. The
//! user may withdraw any unread agent or system message: a queued one is simply
//! dropped; one the recipient's running turn carries (or has read) stops that
//! turn, and the turn's other messages go back to the queue. Because the
//! stopped turn's prompt may already sit in the agent's history, the next wake
//! tells the agent to ignore the withdrawn message.

use aionui_api_types::{TeamChildTurnPayload, TeamRunStatus, TeamWithdrawMessageResponse, TeamWithdrawOutcome};
use aionui_db::models::MailboxMessageRow;
use tracing::{info, warn};

use super::TeamSession;
use crate::error::TeamError;
use crate::events::TEAM_CHILD_TURN_CANCELLED_EVENT;
use crate::message_projection::{TeamMessageProjection, TeamProjectionRequest};
use crate::team_run::target_role_for;
use crate::types::{MailboxMessageType, TeamAgent};
use crate::work_coordinator::{CommitResult, WithdrawPlan, WorkBatch};

/// Characters of the withdrawn message quoted back to the agent.
const NOTE_PREVIEW_CHARS: usize = 200;
/// Characters of the withdrawn message shown in the conversation notice.
const NOTICE_PREVIEW_CHARS: usize = 80;
/// Child-turn cancel reason the renderer can recognize.
const WITHDRAW_CANCEL_REASON: &str = "message_withdrawn";

fn preview(content: &str, max_chars: usize) -> String {
    let flat = content.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max_chars {
        return flat;
    }
    let mut cut = flat.chars().take(max_chars).collect::<String>();
    cut.push('…');
    cut
}

impl TeamSession {
    /// Withdraw an unread message before its recipient acts on it.
    ///
    /// Messages the user sent are not withdrawable here (the send box keeps its
    /// own queue), and neither are shutdown requests, whose handshake would be
    /// stranded. A message that is already read reports `AlreadyHandled` and
    /// stays as it is.
    pub async fn withdraw_message(&self, message_id: &str) -> Result<TeamWithdrawMessageResponse, TeamError> {
        let row = self
            .mailbox
            .find(&self.team.id, message_id)
            .await?
            .ok_or_else(|| TeamError::InvalidRequest(format!("mailbox message not found: {message_id}")))?;
        if row.from_agent_id == "user" {
            return Err(TeamError::InvalidRequest(
                "messages sent by the user cannot be withdrawn from the mailbox".into(),
            ));
        }
        if MailboxMessageType::parse(&row.msg_type) == Some(MailboxMessageType::ShutdownRequest) {
            return Err(TeamError::InvalidRequest(
                "shutdown requests cannot be withdrawn".into(),
            ));
        }
        let response = |outcome| TeamWithdrawMessageResponse {
            message_id: message_id.to_owned(),
            outcome,
        };
        // Deleting the row first is the guard: from here on no reconcile pass
        // can queue it again, and a turn that just finished cannot race us into
        // deleting a message it already consumed.
        if row.read || !self.mailbox.withdraw_unread(&row).await? {
            return Ok(response(TeamWithdrawOutcome::AlreadyHandled));
        }
        let slot_id = row.to_agent_id.clone();
        let outcome = match self.work_coordinator.withdraw_message(&slot_id, message_id) {
            WithdrawPlan::Queued | WithdrawPlan::Unowned => TeamWithdrawOutcome::Withdrawn,
            WithdrawPlan::Active { batch, turn_id } => self.stop_withdrawn_turn(&row, &batch, turn_id).await?,
        };
        // Let the slot pick up whatever is still queued (including the rest of
        // a stopped batch).
        self.event_loops.notify(&slot_id);
        info!(
            team_id = %self.team.id,
            slot_id,
            message_id,
            ?outcome,
            "team mailbox message withdrawn"
        );
        Ok(response(outcome))
    }

    async fn stop_withdrawn_turn(
        &self,
        row: &MailboxMessageRow,
        batch: &WorkBatch,
        turn_id: Option<String>,
    ) -> Result<TeamWithdrawOutcome, TeamError> {
        // Cancel the batch before the turn: when the cancelled turn returns, the
        // event loop must already see a cancelled batch, or it would count the
        // stop as a failed delivery.
        if self.work_coordinator.cancel_batch(batch, "user_withdrew") != CommitResult::Committed {
            return Ok(TeamWithdrawOutcome::AlreadyHandled);
        }
        self.push_withdrawn_note(&batch.slot_id, row);
        let agent = self.scheduler.get_agent(&batch.slot_id).await?;
        // Without a turn id the turn has not started yet; the late-start
        // callback sees the cancelled batch and stops it as soon as it does.
        if let Some(turn_id) = turn_id {
            if let Err(error) = self
                .cancellation_port
                .cancel_agent_turn(&self.user_id, &agent.conversation_id, &turn_id)
                .await
            {
                warn!(
                    team_id = %self.team.id,
                    slot_id = %batch.slot_id,
                    turn_id,
                    error = %error,
                    "withdrawn message turn cancellation failed"
                );
            }
            let emitter = self.team_event_emitter();
            for team_run_id in &batch.team_run_ids {
                emitter.broadcast_child_turn(
                    TEAM_CHILD_TURN_CANCELLED_EVENT,
                    TeamChildTurnPayload {
                        team_id: self.team.id.clone(),
                        team_run_id: team_run_id.clone(),
                        slot_id: batch.slot_id.clone(),
                        role: target_role_for(agent.role),
                        conversation_id: agent.conversation_id.clone(),
                        turn_id: turn_id.clone(),
                        status: TeamRunStatus::Cancelled,
                        reason: Some(WITHDRAW_CANCEL_REASON.to_owned()),
                        replacement_message_id: None,
                    },
                );
            }
        }
        self.project_withdrawn_notice(&agent, row).await;
        Ok(TeamWithdrawOutcome::Stopped)
    }

    fn push_withdrawn_note(&self, slot_id: &str, row: &MailboxMessageRow) {
        let note = format!(
            "- From `{}`: {}",
            row.from_agent_id,
            preview(&row.content, NOTE_PREVIEW_CHARS)
        );
        self.withdrawn_notes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(slot_id.to_owned())
            .or_default()
            .push(note);
    }

    /// The wake section telling an agent to ignore messages withdrawn after
    /// they reached it, consumed by the next wake. `None` when there are none.
    pub(super) fn take_withdrawn_notes(&self, slot_id: &str) -> Option<String> {
        let notes = self
            .withdrawn_notes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(slot_id)?;
        Some(format!(
            "## Withdrawn Messages\n\nThe user withdrew these messages after they reached you. \
             Ignore them: do not answer them, act on them or mention them.\n{}\n\n",
            notes.join("\n")
        ))
    }

    /// Leave a notice under the already mirrored bubble so the conversation
    /// shows why the turn stopped. Failures are logged only.
    async fn project_withdrawn_notice(&self, agent: &TeamAgent, row: &MailboxMessageRow) {
        let from_name = self
            .scheduler
            .list_agents()
            .await
            .into_iter()
            .find(|member| member.slot_id == row.from_agent_id)
            .map(|member| member.name)
            .unwrap_or_else(|| row.from_agent_id.clone());
        let content = serde_json::json!({
            "kind": "message_withdrawn",
            "from_name": from_name,
            "preview": preview(&row.content, NOTICE_PREVIEW_CHARS),
        })
        .to_string();
        let projection = TeamMessageProjection::new(self.projection_store.clone(), self.broadcaster.clone());
        if let Err(error) = projection
            .project(TeamProjectionRequest::team_system_visible(
                &self.user_id,
                &self.team.id,
                &agent.slot_id,
                &agent.conversation_id,
                content,
                format!("withdrawn:{}", row.id),
            ))
            .await
        {
            warn!(
                team_id = %self.team.id,
                slot_id = %agent.slot_id,
                error = %error,
                "withdrawn message notice projection failed (non-fatal)"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::preview;

    #[test]
    fn preview_flattens_whitespace_and_cuts_by_characters() {
        assert_eq!(preview("a\n\n b  c", 10), "a b c");
        assert_eq!(preview("告警模块已完成检查", 4), "告警模块…");
    }
}
