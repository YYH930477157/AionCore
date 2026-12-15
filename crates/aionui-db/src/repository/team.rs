use crate::error::DbError;
use crate::models::{
    MailboxMessageRow, TeamBatchRow, TeamRequirementConfirmationRow, TeamRequirementRow, TeamRow, TeamTaskRow,
};

/// Sort/paging direction for the activity feed cursor queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageDirection {
    /// Newest first; `load more` walks toward older rows.
    Desc,
    /// Oldest first; `load more` walks toward newer rows.
    Asc,
}

/// Keyset-pagination cursor. Rows strictly beyond `(created_at, id)` in the
/// requested direction are returned. `id` is compared lexicographically to
/// match the `ORDER BY ... id` tiebreak.
#[derive(Debug, Clone)]
pub struct ActivityCursor {
    pub created_at: i64,
    pub id: String,
}

/// Parameters for updating a team record.
#[derive(Debug, Clone, Default)]
pub struct UpdateTeamParams {
    pub name: Option<String>,
    pub workspace: Option<String>,
    /// `shared` or `isolated`.
    pub workspace_mode: Option<String>,
    pub agents: Option<String>,
    pub lead_agent_id: Option<String>,
    pub session_mode: Option<String>,
    /// Project binding (project-bind side branch); `Some` sets the column.
    pub project_id: Option<String>,
    pub folder_id: Option<String>,
    /// JSON-serialized `TeamGuardrails`; `Some` overwrites `guardrails_json`.
    pub guardrails_json: Option<String>,
}

/// Parameters for updating a task record.
#[derive(Debug, Clone, Default)]
pub struct UpdateTaskParams {
    pub status: Option<String>,
    pub description: Option<String>,
    pub owner: Option<String>,
    pub blocked_by: Option<String>,
    pub metadata: Option<String>,
}

/// What a structured handoff does to the tasks that wait on the task it reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoffDependents {
    /// The task passed: it no longer blocks its downstream tasks.
    Release,
    /// The task ended without passing: its downstream tasks keep waiting on it.
    Hold,
    /// An earlier pass no longer stands: downstream tasks not yet started wait on it again.
    Reblock,
}

/// A structured handoff to commit in one transaction: the task's new status and metadata, what
/// happens to its downstream tasks, and the report to the recipient.
#[derive(Debug, Clone, Copy)]
pub struct TaskHandoffParams<'a> {
    pub task_id: &'a str,
    pub status: &'a str,
    pub metadata_json: &'a str,
    pub dependents: HandoffDependents,
    pub handoff_message: Option<&'a MailboxMessageRow>,
}

/// Data access abstraction for team collaboration tables.
///
/// Covers three tables: `teams`, `mailbox`, and `team_tasks`.
///
/// Object-safe via `async_trait` to support `Arc<dyn ITeamRepository>`.
#[async_trait::async_trait]
pub trait ITeamRepository: Send + Sync {
    // ── Team CRUD ────────────────────────────────────────────────────

    /// Inserts a new team record.
    async fn create_team(&self, row: &TeamRow) -> Result<(), DbError>;

    /// Returns all teams for startup/session restore.
    async fn list_teams_for_restore(&self) -> Result<Vec<TeamRow>, DbError>;

    /// Returns teams owned by `user_id`, ordered by creation time ascending.
    async fn list_teams_by_user(&self, user_id: &str) -> Result<Vec<TeamRow>, DbError>;

    /// Returns a single team owned by `user_id`, or `None` if not found.
    async fn get_team(&self, user_id: &str, team_id: &str) -> Result<Option<TeamRow>, DbError>;

    /// Returns a single team for startup/session restore.
    async fn get_team_for_restore(&self, team_id: &str) -> Result<Option<TeamRow>, DbError>;

    /// Updates a team by id with the provided fields.
    /// Returns `DbError::NotFound` if absent.
    async fn update_team(&self, user_id: &str, team_id: &str, params: &UpdateTeamParams) -> Result<(), DbError>;

    /// Deletes a team by id. Returns `DbError::NotFound` if absent.
    async fn delete_team(&self, user_id: &str, team_id: &str) -> Result<(), DbError>;

    // ── Mailbox ──────────────────────────────────────────────────────

    /// Writes a message to the mailbox.
    async fn write_message(&self, user_id: &str, row: &MailboxMessageRow) -> Result<(), DbError>;

    /// Atomically reads all unread messages for `to_agent_id` in a team
    /// and marks them as read. Uses `BEGIN IMMEDIATE` for atomicity.
    async fn read_unread_and_mark(
        &self,
        user_id: &str,
        team_id: &str,
        to_agent_id: &str,
    ) -> Result<Vec<MailboxMessageRow>, DbError>;

    /// Reads all unread messages for `to_agent_id` without marking them as read.
    async fn peek_unread(
        &self,
        user_id: &str,
        team_id: &str,
        to_agent_id: &str,
    ) -> Result<Vec<MailboxMessageRow>, DbError>;

    /// Reads the requested unread messages for `to_agent_id` without marking
    /// them as read. Missing or already-read IDs are omitted. Rows are ordered
    /// like `peek_unread` (`created_at ASC, id ASC`) so callers may rely on FIFO
    /// order regardless of the order of `ids`.
    async fn peek_unread_by_ids(
        &self,
        user_id: &str,
        team_id: &str,
        to_agent_id: &str,
        ids: &[String],
    ) -> Result<Vec<MailboxMessageRow>, DbError>;

    /// Marks the given message IDs as read. IDs that don't exist are silently ignored.
    async fn mark_read_batch(&self, user_id: &str, team_id: &str, ids: &[String]) -> Result<(), DbError>;

    /// Apply the persistent mail half of a lead handoff in ONE transaction:
    /// move `reroute_ids` to `to_agent_id`, insert `inserts`, and mark
    /// `settle_ids` read.
    ///
    /// Narrow on purpose: either the whole handoff's mail change lands or none
    /// of it does, so a retry can never leave a report settled without its
    /// forwarded notice.
    async fn apply_lead_handoff_mail(
        &self,
        user_id: &str,
        team_id: &str,
        reroute_ids: &[String],
        to_agent_id: &str,
        inserts: &[MailboxMessageRow],
        settle_ids: &[String],
    ) -> Result<(), DbError>;

    /// Returns message history for an agent, optionally limited.
    /// Messages are ordered by `created_at` ascending.
    async fn get_history(
        &self,
        user_id: &str,
        team_id: &str,
        to_agent_id: &str,
        limit: Option<i64>,
    ) -> Result<Vec<MailboxMessageRow>, DbError>;

    /// Returns the most recent messages for the whole team, ordered by
    /// `created_at` descending and capped at `limit`. Backs the read-only
    /// team activity view (all recipients, not a single mailbox).
    async fn list_messages_by_team(&self, team_id: &str, limit: i64) -> Result<Vec<MailboxMessageRow>, DbError>;

    /// Keyset-paginated team-wide messages for the activity feed. Returns up to
    /// `limit` rows strictly beyond `cursor` in `direction` order (no cursor =
    /// first page). Ordered `(created_at, id)` per direction.
    async fn list_messages_by_team_paged(
        &self,
        team_id: &str,
        cursor: Option<ActivityCursor>,
        direction: PageDirection,
        limit: i64,
    ) -> Result<Vec<MailboxMessageRow>, DbError>;

    /// Returns the message rows with the given ids, ordered by `created_at`
    /// descending. Used to build full payloads after a batch read-mark.
    /// An empty `ids` slice yields an empty result without querying.
    async fn list_messages_by_ids(&self, ids: &[String]) -> Result<Vec<MailboxMessageRow>, DbError>;

    /// Deletes all mailbox messages belonging to a team.
    async fn delete_mailbox_by_team(&self, user_id: &str, team_id: &str) -> Result<(), DbError>;

    /// Deletes one message only while it is still unread. Returns whether a row
    /// was deleted, so a message the recipient already consumed is left alone.
    async fn delete_unread_message(&self, user_id: &str, team_id: &str, id: &str) -> Result<bool, DbError>;

    // ── Tasks ────────────────────────────────────────────────────────

    /// Creates a new task.
    async fn create_task(&self, user_id: &str, row: &TeamTaskRow) -> Result<(), DbError>;

    /// Finds a task by exact id within a team.
    async fn find_task_by_id(
        &self,
        user_id: &str,
        team_id: &str,
        task_id: &str,
    ) -> Result<Option<TeamTaskRow>, DbError>;

    /// Updates a task by id with the provided fields.
    /// Returns `DbError::NotFound` if absent.
    async fn update_task(
        &self,
        user_id: &str,
        team_id: &str,
        task_id: &str,
        params: &UpdateTaskParams,
    ) -> Result<(), DbError>;

    /// Returns all tasks for a team, ordered by `created_at` ascending.
    async fn list_tasks(&self, user_id: &str, team_id: &str) -> Result<Vec<TeamTaskRow>, DbError>;

    /// Keyset-paginated team tasks for the activity feed (user-scoped). Up to
    /// `limit` rows strictly beyond `cursor` in `direction` order.
    async fn list_tasks_paged(
        &self,
        user_id: &str,
        team_id: &str,
        cursor: Option<ActivityCursor>,
        direction: PageDirection,
        limit: i64,
    ) -> Result<Vec<TeamTaskRow>, DbError>;

    /// Returns the task rows with the given ids within a team (user-scoped),
    /// ordered by `created_at` descending. Used to resolve dependency
    /// (`blocked_by`) subjects for tasks that may lie outside the loaded
    /// activity page. An empty `ids` slice yields an empty result without
    /// querying. Unknown ids are silently ignored.
    async fn list_tasks_by_ids(
        &self,
        user_id: &str,
        team_id: &str,
        ids: &[String],
    ) -> Result<Vec<TeamTaskRow>, DbError>;

    /// Appends `blocked_task_id` to the `blocks` JSON array of `task_id`.
    /// This is a transactional JSON array append operation.
    async fn append_to_blocks(
        &self,
        user_id: &str,
        team_id: &str,
        task_id: &str,
        blocked_task_id: &str,
    ) -> Result<(), DbError>;

    /// Removes `unblocked_task_id` from the `blocked_by` JSON array of `task_id`.
    /// This is a transactional JSON array removal operation.
    async fn remove_from_blocked_by(
        &self,
        user_id: &str,
        team_id: &str,
        task_id: &str,
        unblocked_task_id: &str,
    ) -> Result<(), DbError>;

    /// Deletes all tasks belonging to a team.
    async fn delete_tasks_by_team(&self, user_id: &str, team_id: &str) -> Result<(), DbError>;

    // ── Atomic Handoff & Convoy Batches (Phase 3) ────────────────────

    /// Atomically updates a task's status & metadata (including structured handoff), applies
    /// `dependents` to the downstream tasks in `blocks`, and optionally inserts the handoff
    /// mailbox message inside a single transaction.
    ///
    /// Returns the IDs of downstream tasks whose `blocked_by` list changed.
    async fn submit_task_handoff(
        &self,
        user_id: &str,
        team_id: &str,
        params: TaskHandoffParams<'_>,
    ) -> Result<Vec<String>, DbError> {
        let TaskHandoffParams {
            task_id,
            status,
            metadata_json,
            dependents,
            handoff_message,
        } = params;
        let existing = self
            .find_task_by_id(user_id, team_id, task_id)
            .await?
            .ok_or_else(|| DbError::NotFound(format!("task {task_id}")))?;
        self.update_task(
            user_id,
            team_id,
            task_id,
            &UpdateTaskParams {
                status: Some(status.to_owned()),
                metadata: Some(metadata_json.to_owned()),
                ..Default::default()
            },
        )
        .await?;
        let mut changed = Vec::new();
        let blocks: Vec<String> = serde_json::from_str(&existing.blocks).unwrap_or_default();
        match dependents {
            HandoffDependents::Release => {
                for downstream_id in blocks {
                    self.remove_from_blocked_by(user_id, team_id, &downstream_id, task_id)
                        .await?;
                    changed.push(downstream_id);
                }
            }
            HandoffDependents::Hold => {}
            HandoffDependents::Reblock => {
                for downstream_id in blocks {
                    let Some(downstream) = self.find_task_by_id(user_id, team_id, &downstream_id).await? else {
                        continue;
                    };
                    let mut blocked_by: Vec<String> = serde_json::from_str(&downstream.blocked_by).unwrap_or_default();
                    if downstream.status != "pending" || blocked_by.iter().any(|dep| dep == task_id) {
                        continue;
                    }
                    blocked_by.push(task_id.to_owned());
                    self.update_task(
                        user_id,
                        team_id,
                        &downstream_id,
                        &UpdateTaskParams {
                            blocked_by: Some(serde_json::to_string(&blocked_by).unwrap_or_else(|_| "[]".to_owned())),
                            ..Default::default()
                        },
                    )
                    .await?;
                    changed.push(downstream_id);
                }
            }
        }
        if let Some(msg) = handoff_message {
            self.write_message(user_id, msg).await?;
        }
        Ok(changed)
    }

    /// Inserts or updates a Convoy batch row for a team.
    async fn upsert_batch(&self, _user_id: &str, _row: &TeamBatchRow) -> Result<(), DbError> {
        Ok(())
    }

    /// Lists Convoy batches owned by `user_id` for `team_id`, ordered by creation time ascending.
    async fn list_batches_by_team(&self, _user_id: &str, _team_id: &str) -> Result<Vec<TeamBatchRow>, DbError> {
        Ok(Vec::new())
    }

    /// Inserts or updates a Convoy requirement row.
    async fn upsert_requirement(&self, _user_id: &str, _row: &TeamRequirementRow) -> Result<(), DbError> {
        Ok(())
    }

    /// Lists requirements belonging to `batch_id` (user-scoped), ordered by creation time ascending.
    async fn list_requirements_by_batch(
        &self,
        _user_id: &str,
        _team_id: &str,
        _batch_id: &str,
    ) -> Result<Vec<TeamRequirementRow>, DbError> {
        Ok(Vec::new())
    }

    /// Deletes all Convoy batches (and cascading requirements) for a team.
    async fn delete_batches_by_team(&self, _user_id: &str, _team_id: &str) -> Result<(), DbError> {
        Ok(())
    }

    /// Inserts or replaces the user's confirmation state of one requirement key.
    async fn upsert_requirement_confirmation(
        &self,
        _user_id: &str,
        _row: &TeamRequirementConfirmationRow,
    ) -> Result<(), DbError> {
        Ok(())
    }

    /// Lists the confirmation state of every requirement key of `team_id` (user-scoped).
    async fn list_requirement_confirmations(
        &self,
        _user_id: &str,
        _team_id: &str,
    ) -> Result<Vec<TeamRequirementConfirmationRow>, DbError> {
        Ok(Vec::new())
    }

    /// Deletes every requirement confirmation of a team.
    async fn delete_requirement_confirmations_by_team(&self, _user_id: &str, _team_id: &str) -> Result<(), DbError> {
        Ok(())
    }
}
