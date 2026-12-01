//! Idle notifications for teammates whose message to the lead is still queued.
//!
//! When the lead is busy for a long turn (writing a project overview, say),
//! teammate reports pile up in its queue. A teammate that then ends its turn
//! would add an idle row, and idle rows sit in a lower lane than messages, so
//! after the lead answers the reports one more lead turn starts for the idle
//! rows alone. The waiting message wakes the lead anyway, so no idle row is
//! written; the lead still learns the teammate finished, because its next wake
//! lists the teammate under "Finished Teammates".

use std::collections::HashSet;

use tracing::{debug, warn};

use super::TeamSession;
use crate::types::{MailboxMessageType, TeamAgent, TeammateRole};

impl TeamSession {
    /// Called when a teammate's turn ends, before the scheduler marks it idle.
    ///
    /// When the teammate has a message to the lead that the lead has not
    /// started on (unread and not part of the lead's running turn), the idle
    /// notification and the all-settled wake are skipped for this turn end,
    /// and the lead's next wake names the teammate as finished. A message the
    /// lead's running turn already carries does not count: that turn may be
    /// the lead's last, so the idle row still has to follow.
    pub(crate) async fn fold_idle_into_waiting_mail(&self, slot_id: &str) {
        let Ok(agent) = self.scheduler.get_agent(slot_id).await else {
            return;
        };
        if agent.role == TeammateRole::Lead {
            return;
        }
        let Some(lead_slot_id) = self.scheduler.find_lead_slot_id().await else {
            return;
        };
        if lead_slot_id == slot_id {
            return;
        }
        let unread = match self.mailbox.peek_unread(&self.team.id, &lead_slot_id).await {
            Ok(rows) => rows,
            Err(error) => {
                warn!(
                    team_id = %self.team.id,
                    slot_id,
                    error = %error,
                    "lead mailbox read failed; the idle notification is sent as usual"
                );
                return;
            }
        };
        let in_lead_turn = self
            .work_coordinator
            .slot_snapshot(&lead_slot_id)
            .and_then(|slot| slot.active_batch)
            .map(|batch| {
                batch
                    .mailbox_message_ids
                    .into_iter()
                    .chain(batch.observed_message_ids)
                    .collect::<HashSet<_>>()
            })
            .unwrap_or_default();
        let waiting = unread.iter().any(|message| {
            message.from_agent_id == slot_id
                && message.msg_type == MailboxMessageType::Message
                && !in_lead_turn.contains(&message.id)
        });
        if !waiting {
            return;
        }
        self.scheduler.note_lead_report(slot_id);
        self.push_finished_note(&lead_slot_id, &agent);
        debug!(
            team_id = %self.team.id,
            slot_id,
            lead_slot_id = %lead_slot_id,
            "teammate message still queued for the lead; idle notification folded into the next lead wake"
        );
    }

    fn push_finished_note(&self, lead_slot_id: &str, agent: &TeamAgent) {
        let note = format!("- `{}` ({})", agent.slot_id, agent.name);
        let mut notes = self
            .finished_notes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = notes.entry(lead_slot_id.to_owned()).or_default();
        if !entry.contains(&note) {
            entry.push(note);
        }
    }

    /// The wake section naming teammates that finished while their messages
    /// waited for this lead, consumed by the next wake. `None` when there are
    /// none.
    pub(super) fn take_finished_notes(&self, slot_id: &str) -> Option<String> {
        let notes = self
            .finished_notes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(slot_id)?;
        Some(format!(
            "## Finished Teammates\n\nThese teammates ended their turns and are idle now. Their messages to you \
             are under New Messages, in this wake or a later one; no separate idle notification follows.\n{}\n\n",
            notes.join("\n")
        ))
    }
}
