//! Engine notices to the lead about requirements.
//!
//! When the user sends a finished requirement back for changes, the lead hears it as a team
//! system message. When the lead ends a turn while no teammate works and a confirmed requirement
//! has nothing going on (no open task and no implementation task, or no correction after the
//! user sent it back), the lead is reminded once; it is reminded again only after the
//! requirement's tasks change and it is left without work once more.

use tracing::{debug, warn};

use super::TeamSession;
use crate::error::TeamError;
use crate::requirement_gate::{unplanned_for_team, unplanned_note};
use crate::types::{MailboxMessageType, TeammateRole, TeammateStatus};
use crate::work_source::WorkSource;

impl TeamSession {
    /// Writes `content` to the lead as a team system message and wakes the lead.
    pub(crate) async fn notify_leader_requirement(&self, content: &str) -> Result<(), TeamError> {
        let _routing = self.scheduler.lead_routing_read().await;
        let lead_slot_id = self
            .scheduler
            .find_lead_slot_id()
            .await
            .ok_or_else(|| TeamError::InvalidRequest("team lead not found".into()))?;
        let notice = self
            .mailbox
            .write(
                &self.team.id,
                &lead_slot_id,
                "team_system",
                MailboxMessageType::Message,
                content,
                None,
            )
            .await?;
        let lead_agent = self.scheduler.get_agent(&lead_slot_id).await?;
        self.project_team_system_message(&lead_slot_id, &lead_agent.conversation_id, &notice.id, &notice.content)
            .await;
        self.enqueue_system_work(&lead_slot_id, WorkSource::RequirementNotice, Some(notice.id), None)
            .await?;
        Ok(())
    }

    /// Called after a turn ends. When it was the lead's turn, no teammate is working and the
    /// lead has no unread mail, reminds the lead of confirmed requirements left without work.
    pub(crate) async fn remind_lead_of_unplanned_requirements(&self, slot_id: &str) {
        let agents = self.scheduler.list_agents().await;
        if !agents
            .iter()
            .any(|agent| agent.slot_id == slot_id && agent.role == TeammateRole::Lead)
        {
            return;
        }
        for agent in agents.iter().filter(|agent| agent.role != TeammateRole::Lead) {
            if !matches!(
                self.scheduler.get_status(&agent.slot_id).await,
                Ok(TeammateStatus::Idle | TeammateStatus::Completed | TeammateStatus::Error)
            ) {
                return;
            }
        }
        if self.mailbox.has_unread(&self.team.id, slot_id).await.unwrap_or(true) {
            return;
        }
        let Some(service) = self.service.upgrade() else {
            return;
        };
        let tasks = match self.scheduler.list_tasks().await {
            Ok(tasks) => tasks,
            Err(error) => {
                warn!(team_id = %self.team.id, error = %error, "requirement check skipped: tasks unavailable");
                return;
            }
        };
        let unplanned = match unplanned_for_team(&service, self.user_id(), &self.team.id, &tasks, &agents).await {
            Ok(unplanned) => unplanned,
            Err(error) => {
                warn!(team_id = %self.team.id, error = %error, "requirement check skipped");
                return;
            }
        };
        let fresh = self.take_fresh_reminders(unplanned);
        if fresh.is_empty() {
            return;
        }
        debug!(team_id = %self.team.id, keys = ?fresh, "reminding the lead of requirements left without work");
        if let Err(error) = self.notify_leader_requirement(&unplanned_note(&fresh)).await {
            warn!(team_id = %self.team.id, error = %error, "requirement reminder to the lead failed");
        }
    }

    /// The requirements not yet reminded of in their current state; records them as reminded.
    fn take_fresh_reminders(&self, unplanned: Vec<(String, usize)>) -> Vec<String> {
        let mut reminded = self
            .requirement_reminders
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        unplanned
            .into_iter()
            .filter(|(key, task_count)| reminded.insert(key.clone(), *task_count) != Some(*task_count))
            .map(|(key, _)| key)
            .collect()
    }
}
