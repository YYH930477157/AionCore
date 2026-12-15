use std::sync::Arc;

use aionui_api_types::{TeamMailboxChange, TeamStructuredHandoff, TeamTaskChange};
use aionui_common::{generate_id, now_ms};
use aionui_db::ITeamRepository;
use aionui_db::models::{MailboxMessageRow, TeamTaskRow};
use aionui_db::{HandoffDependents, TaskHandoffParams, UpdateTaskParams};
use tracing::debug;

use crate::activity_mapping::{mailbox_row_to_response, task_to_response};
use crate::error::TeamError;
use crate::events::TeamEventEmitter;
use crate::governance::TeamGovernanceRegistry;
use crate::orchestration::{TeamTaskOrchestrationMeta, completion_releases_dependents, stamp_metadata};
use crate::types::{TaskStatus, TeamTask};

pub struct TaskBoard {
    repo: Arc<dyn ITeamRepository>,
    /// Optional real-time emitter. When present, task create/update broadcast
    /// `team.taskChanged`. Absent in unit tests that use [`TaskBoard::new`]
    /// directly.
    events: Option<Arc<TeamEventEmitter>>,
    /// Optional governance registry told about every created or changed task, so the write
    /// guard knows which members have open tasks and which of those are evaluations.
    governance: Option<Arc<TeamGovernanceRegistry>>,
    user_id: String,
}

/// Optional fields for task update.
#[derive(Debug, Clone, Default)]
pub struct TaskUpdate {
    pub status: Option<TaskStatus>,
    pub description: Option<String>,
    pub owner: Option<String>,
    pub blocked_by: Option<Vec<String>>,
    pub metadata: Option<serde_json::Value>,
}

/// What a structured handoff changed: the task, the downstream tasks it let start, and the
/// downstream tasks that wait on it again because an earlier pass no longer stands.
#[derive(Debug, Clone)]
pub struct HandoffOutcome {
    pub task: TeamTask,
    pub unblocked: Vec<TeamTask>,
    pub reblocked: Vec<TeamTask>,
}

impl TaskBoard {
    pub fn new(repo: Arc<dyn ITeamRepository>) -> Self {
        Self::new_for_user(repo, "system_default_user")
    }

    pub fn new_for_user(repo: Arc<dyn ITeamRepository>, user_id: impl Into<String>) -> Self {
        Self {
            repo,
            events: None,
            governance: None,
            user_id: user_id.into(),
        }
    }

    /// Attaches a real-time event emitter for `team.taskChanged` broadcasts.
    pub fn with_events(mut self, events: Arc<TeamEventEmitter>) -> Self {
        self.events = Some(events);
        self
    }

    /// Attaches the governance registry that tracks open tasks for the write guard.
    pub fn with_governance(mut self, governance: Arc<TeamGovernanceRegistry>) -> Self {
        self.governance = Some(governance);
        self
    }

    /// Loads the team's tasks into the governance registry (on session start).
    pub async fn seed_governance(&self, team_id: &str) -> Result<(), TeamError> {
        if let Some(governance) = &self.governance {
            let tasks = self.list_tasks(team_id).await?;
            governance.seed_tasks(team_id, &tasks);
        }
        Ok(())
    }

    fn note_task(&self, task: &TeamTask) {
        if let Some(governance) = &self.governance {
            governance.note_task(&task.team_id, task);
        }
    }

    pub async fn create_task(
        &self,
        team_id: &str,
        subject: &str,
        description: Option<&str>,
        owner: Option<&str>,
        blocked_by: &[String],
    ) -> Result<TeamTask, TeamError> {
        self.create_task_with_metadata(team_id, subject, description, owner, blocked_by, None)
            .await
    }

    pub async fn create_task_with_metadata(
        &self,
        team_id: &str,
        subject: &str,
        description: Option<&str>,
        owner: Option<&str>,
        blocked_by: &[String],
        metadata: Option<serde_json::Value>,
    ) -> Result<TeamTask, TeamError> {
        for dep_id in blocked_by {
            let dep = self.repo.find_task_by_id(&self.user_id, team_id, dep_id).await?;
            if dep.is_none() {
                return Err(TeamError::BlockedTaskNotFound(dep_id.clone()));
            }
        }

        let task_id = generate_id();
        let now = now_ms();
        let blocked_by_json = serde_json::to_string(blocked_by)?;
        let metadata_json = metadata.as_ref().map(serde_json::to_string).transpose()?;

        let row = TeamTaskRow {
            id: task_id.clone(),
            team_id: team_id.to_owned(),
            subject: subject.to_owned(),
            description: description.map(str::to_owned),
            status: TaskStatus::Pending.to_string(),
            owner: owner.map(str::to_owned),
            blocked_by: blocked_by_json,
            blocks: "[]".to_owned(),
            metadata: metadata_json,
            created_at: now,
            updated_at: now,
        };

        self.repo.create_task(&self.user_id, &row).await?;

        for dep_id in blocked_by {
            self.repo
                .append_to_blocks(&self.user_id, team_id, dep_id, &task_id)
                .await?;
        }

        debug!(team_id, task_id = %task_id, subject, "task created");

        let task = TeamTask::from_row(&row).map_err(TeamError::Json)?;
        self.note_task(&task);
        if let Some(events) = &self.events {
            events.broadcast_task_changed(task_to_response(&task), TeamTaskChange::Created);
        }
        Ok(task)
    }

    /// Atomically commits a structured handoff, transitions the task status, applies
    /// `dependents` to the downstream tasks, and writes the optional handoff mailbox message in
    /// a single DB transaction.
    pub async fn submit_handoff(
        &self,
        team_id: &str,
        task_id: &str,
        next_status: TaskStatus,
        handoff: TeamStructuredHandoff,
        dependents: HandoffDependents,
        handoff_message: Option<&MailboxMessageRow>,
    ) -> Result<HandoffOutcome, TeamError> {
        let existing_row = self
            .repo
            .find_task_by_id(&self.user_id, team_id, task_id)
            .await?
            .ok_or_else(|| TeamError::TaskNotFound(task_id.to_owned()))?;
        let existing_meta_value: Option<serde_json::Value> =
            existing_row.metadata.as_deref().map(serde_json::from_str).transpose()?;
        let mut meta = TeamTaskOrchestrationMeta::from_metadata(existing_meta_value.as_ref());
        meta.handoff = Some(handoff);
        let now = now_ms();
        if next_status == TaskStatus::Completed && existing_row.status != TaskStatus::Completed.to_string() {
            meta.completed_at = Some(now);
        }
        let merged = meta.merge_into(existing_meta_value.as_ref());
        let merged_json = serde_json::to_string(&merged)?;

        let changed_ids = self
            .repo
            .submit_task_handoff(
                &self.user_id,
                team_id,
                TaskHandoffParams {
                    task_id,
                    status: &next_status.to_string(),
                    metadata_json: &merged_json,
                    dependents,
                    handoff_message,
                },
            )
            .await?;

        let updated_row = self
            .repo
            .find_task_by_id(&self.user_id, team_id, task_id)
            .await?
            .ok_or_else(|| TeamError::TaskNotFound(task_id.to_owned()))?;
        let updated_task = TeamTask::from_row(&updated_row).map_err(TeamError::Json)?;
        self.note_task(&updated_task);

        if let Some(events) = &self.events {
            events.broadcast_task_changed(task_to_response(&updated_task), TeamTaskChange::Updated);
            if let Some(msg) = handoff_message {
                events.broadcast_mailbox_changed(mailbox_row_to_response(msg), TeamMailboxChange::Created);
            }
        }

        let mut changed_tasks = Vec::with_capacity(changed_ids.len());
        for downstream_id in changed_ids {
            let downstream = if dependents == HandoffDependents::Release {
                self.mark_ready_if_unblocked(team_id, &downstream_id, now).await
            } else {
                self.find_task(team_id, &downstream_id).await
            };
            if let Some(downstream_task) = downstream {
                if let Some(events) = &self.events {
                    events.broadcast_task_changed(task_to_response(&downstream_task), TeamTaskChange::Updated);
                }
                changed_tasks.push(downstream_task);
            }
        }

        debug!(
            team_id,
            task_id,
            status = %next_status,
            ?dependents,
            changed_count = changed_tasks.len(),
            "atomic task handoff committed"
        );
        let (unblocked, reblocked) = match dependents {
            HandoffDependents::Reblock => (Vec::new(), changed_tasks),
            _ => (changed_tasks, Vec::new()),
        };
        Ok(HandoffOutcome {
            task: updated_task,
            unblocked,
            reblocked,
        })
    }

    async fn find_task(&self, team_id: &str, task_id: &str) -> Option<TeamTask> {
        let row = self
            .repo
            .find_task_by_id(&self.user_id, team_id, task_id)
            .await
            .ok()??;
        TeamTask::from_row(&row).ok()
    }

    /// Re-reads a downstream task after one of its blockers cleared and, when none is left,
    /// records when it became ready: a verification only covers work completed before that.
    /// Best effort: a missing stamp makes the verification count from its creation instead.
    async fn mark_ready_if_unblocked(&self, team_id: &str, task_id: &str, now: i64) -> Option<TeamTask> {
        let task = self.find_task(team_id, task_id).await?;
        if !task.blocked_by.is_empty() || matches!(task.status, TaskStatus::Completed | TaskStatus::Deleted) {
            return Some(task);
        }
        let params = UpdateTaskParams {
            metadata: serde_json::to_string(&stamp_metadata(task.metadata.as_ref(), "ready_at", now)).ok(),
            ..Default::default()
        };
        if let Err(error) = self.repo.update_task(&self.user_id, team_id, task_id, &params).await {
            tracing::warn!(team_id, task_id, error = %error, "failed to record when the task became ready");
            return Some(task);
        }
        let task = self.find_task(team_id, task_id).await.unwrap_or(task);
        self.note_task(&task);
        Some(task)
    }

    pub async fn update_task(&self, team_id: &str, task_id: &str, update: &TaskUpdate) -> Result<TeamTask, TeamError> {
        let existing = self
            .repo
            .find_task_by_id(&self.user_id, team_id, task_id)
            .await?
            .ok_or_else(|| TeamError::TaskNotFound(task_id.to_owned()))?;

        let existing_metadata: Option<serde_json::Value> =
            existing.metadata.as_deref().map(serde_json::from_str).transpose()?;
        let now = now_ms();
        let was_completed = existing.status == TaskStatus::Completed.to_string();
        let releases =
            completion_releases_dependents(update.metadata.as_ref().or(existing_metadata.as_ref()), was_completed);
        let mut metadata = update.metadata.clone();
        if update.status == Some(TaskStatus::Completed) && !was_completed {
            let base = metadata.as_ref().or(existing_metadata.as_ref());
            metadata = Some(stamp_metadata(base, "completed_at", now));
        }
        let had_blockers = serde_json::from_str::<Vec<String>>(&existing.blocked_by).is_ok_and(|deps| !deps.is_empty());
        if had_blockers && update.blocked_by.as_ref().is_some_and(Vec::is_empty) {
            let base = metadata.as_ref().or(existing_metadata.as_ref());
            metadata = Some(stamp_metadata(base, "ready_at", now));
        }

        let params = UpdateTaskParams {
            status: update.status.map(|s| s.to_string()),
            description: update.description.clone(),
            owner: update.owner.clone(),
            blocked_by: update.blocked_by.as_ref().map(serde_json::to_string).transpose()?,
            metadata: metadata.as_ref().map(serde_json::to_string).transpose()?,
        };

        self.repo.update_task(&self.user_id, team_id, task_id, &params).await?;

        // A check that asked for changes ends without letting its downstream tasks start, also
        // when it is marked completed again; a change sent back and then completed lets them.
        if update.status == Some(TaskStatus::Completed) && releases {
            self.check_unblocks(team_id, task_id, &existing, now).await?;
        }

        let updated = self
            .repo
            .find_task_by_id(&self.user_id, team_id, task_id)
            .await?
            .ok_or_else(|| TeamError::TaskNotFound(task_id.to_owned()))?;

        debug!(team_id, task_id, "task updated");

        let task = TeamTask::from_row(&updated).map_err(TeamError::Json)?;
        self.note_task(&task);
        // Deletion is modeled as an update to `status=deleted`, not a separate
        // removed event; the frontend filters/removes by status.
        if let Some(events) = &self.events {
            events.broadcast_task_changed(task_to_response(&task), TeamTaskChange::Updated);
        }
        Ok(task)
    }

    pub async fn list_tasks(&self, team_id: &str) -> Result<Vec<TeamTask>, TeamError> {
        let rows = self.repo.list_tasks(&self.user_id, team_id).await?;
        let tasks = rows.iter().filter_map(|r| TeamTask::from_row(r).ok()).collect();
        Ok(tasks)
    }

    async fn check_unblocks(
        &self,
        team_id: &str,
        completed_task_id: &str,
        completed_row: &TeamTaskRow,
        now: i64,
    ) -> Result<(), TeamError> {
        let blocks: Vec<String> = serde_json::from_str(&completed_row.blocks)?;
        for downstream_id in &blocks {
            let waits = self
                .find_task(team_id, downstream_id)
                .await
                .is_some_and(|task| task.blocked_by.iter().any(|dep| dep == completed_task_id));
            if !waits {
                continue;
            }
            self.repo
                .remove_from_blocked_by(&self.user_id, team_id, downstream_id, completed_task_id)
                .await?;
            debug!(
                completed = completed_task_id,
                unblocked = %downstream_id,
                "dependency unblocked"
            );
            // Broadcast the downstream task's changed dependency set so the
            // activity board and the downstream-owner wake path both observe it
            // is now (potentially) actionable. Non-fatal: a missing row or parse
            // failure must not abort the completing task's own update.
            if let Some(task) = self.mark_ready_if_unblocked(team_id, downstream_id, now).await
                && let Some(events) = &self.events
            {
                events.broadcast_task_changed(task_to_response(&task), TeamTaskChange::Updated);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::MockTeamRepo;
    use aionui_api_types::{TeamTaskChangedPayload, WebSocketMessage};
    use aionui_realtime::EventBroadcaster;

    struct RecordingBroadcaster {
        events: std::sync::Mutex<Vec<WebSocketMessage<serde_json::Value>>>,
    }

    impl RecordingBroadcaster {
        fn new() -> Self {
            Self {
                events: std::sync::Mutex::new(vec![]),
            }
        }

        fn events(&self) -> Vec<WebSocketMessage<serde_json::Value>> {
            self.events.lock().unwrap().clone()
        }
    }

    impl EventBroadcaster for RecordingBroadcaster {
        fn broadcast(&self, event: WebSocketMessage<serde_json::Value>) {
            self.events.lock().unwrap().push(event);
        }
    }

    fn board_with_events(repo: Arc<MockTeamRepo>) -> (TaskBoard, Arc<RecordingBroadcaster>) {
        let bc = Arc::new(RecordingBroadcaster::new());
        let emitter = Arc::new(TeamEventEmitter::new(
            "t1".into(),
            "system_default_user".into(),
            bc.clone(),
        ));
        (TaskBoard::new(repo).with_events(emitter), bc)
    }

    fn task_changes(bc: &RecordingBroadcaster) -> Vec<TeamTaskChangedPayload> {
        bc.events()
            .into_iter()
            .filter(|e| e.name == "team.taskChanged")
            .map(|e| serde_json::from_value(e.data).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn create_task_broadcasts_created() {
        let repo = Arc::new(MockTeamRepo::new());
        let (board, bc) = board_with_events(repo);

        let task = board.create_task("t1", "Build", None, None, &[]).await.unwrap();

        let changes = task_changes(&bc);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].change, TeamTaskChange::Created);
        assert_eq!(changes[0].task.id, task.id);
        assert_eq!(changes[0].task.status, "pending");
    }

    #[tokio::test]
    async fn update_task_broadcasts_updated_including_deleted() {
        let repo = Arc::new(MockTeamRepo::new());
        let (board, bc) = board_with_events(repo);

        let task = board.create_task("t1", "Build", None, None, &[]).await.unwrap();
        board
            .update_task(
                "t1",
                &task.id,
                &TaskUpdate {
                    status: Some(TaskStatus::Deleted),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let updated: Vec<_> = task_changes(&bc)
            .into_iter()
            .filter(|c| c.change == TeamTaskChange::Updated)
            .collect();
        assert_eq!(updated.len(), 1);
        assert_eq!(updated[0].task.id, task.id);
        assert_eq!(updated[0].task.status, "deleted");
    }

    #[tokio::test]
    async fn complete_task_broadcasts_downstream_unblock() {
        let repo = Arc::new(MockTeamRepo::new());
        let (board, bc) = board_with_events(repo);

        let a = board.create_task("t1", "A", None, None, &[]).await.unwrap();
        let b = board
            .create_task("t1", "B", None, None, std::slice::from_ref(&a.id))
            .await
            .unwrap();

        board
            .update_task(
                "t1",
                &a.id,
                &TaskUpdate {
                    status: Some(TaskStatus::Completed),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        // Completing A must broadcast B's unblock so the board/feed and the
        // downstream-owner wake path both observe B is now actionable.
        let b_updates: Vec<_> = task_changes(&bc)
            .into_iter()
            .filter(|c| c.task.id == b.id && c.change == TeamTaskChange::Updated)
            .collect();
        assert_eq!(b_updates.len(), 1, "completing A must broadcast B's unblock");
        assert!(
            b_updates[0].task.blocked_by.is_empty(),
            "B.blocked_by should be empty after A completes"
        );
    }

    #[tokio::test]
    async fn no_emitter_does_not_panic_and_emits_nothing() {
        let repo = Arc::new(MockTeamRepo::new());
        let board = TaskBoard::new(repo);
        let task = board.create_task("t1", "Build", None, None, &[]).await.unwrap();
        board
            .update_task(
                "t1",
                &task.id,
                &TaskUpdate {
                    status: Some(TaskStatus::Completed),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        // No broadcaster attached: nothing to assert beyond not panicking.
    }

    // -- Helper ---------------------------------------------------------------

    async fn create_simple_task(board: &TaskBoard, team_id: &str, subject: &str) -> TeamTask {
        board.create_task(team_id, subject, None, None, &[]).await.unwrap()
    }

    // -- Tests ----------------------------------------------------------------

    #[tokio::test]
    async fn create_task_no_dependencies() {
        let repo = Arc::new(MockTeamRepo::new());
        let board = TaskBoard::new(repo);

        let task = create_simple_task(&board, "t1", "Implement feature").await;
        assert_eq!(task.subject, "Implement feature");
        assert_eq!(task.status, TaskStatus::Pending);
        assert!(task.blocked_by.is_empty());
        assert!(task.blocks.is_empty());
    }

    #[tokio::test]
    async fn create_task_with_owner_and_description() {
        let repo = Arc::new(MockTeamRepo::new());
        let board = TaskBoard::new(repo);

        let task = board
            .create_task("t1", "Design API", Some("REST endpoints"), Some("a1"), &[])
            .await
            .unwrap();
        assert_eq!(task.description.as_deref(), Some("REST endpoints"));
        assert_eq!(task.owner.as_deref(), Some("a1"));
    }

    #[tokio::test]
    async fn create_task_with_dependencies() {
        let repo = Arc::new(MockTeamRepo::new());
        let board = TaskBoard::new(repo.clone());

        let task_a = create_simple_task(&board, "t1", "Task A").await;
        let task_b = board
            .create_task("t1", "Task B", None, None, std::slice::from_ref(&task_a.id))
            .await
            .unwrap();

        assert_eq!(task_b.blocked_by, vec![task_a.id.clone()]);

        let updated_a = repo
            .find_task_by_id("system_default_user", "t1", &task_a.id)
            .await
            .unwrap()
            .unwrap();
        let blocks_a: Vec<String> = serde_json::from_str(&updated_a.blocks).unwrap();
        assert_eq!(blocks_a, vec![task_b.id]);
    }

    #[tokio::test]
    async fn create_task_nonexistent_dependency_fails() {
        let repo = Arc::new(MockTeamRepo::new());
        let board = TaskBoard::new(repo);

        let result = board.create_task("t1", "X", None, None, &["nonexistent".into()]).await;
        assert!(matches!(result, Err(TeamError::BlockedTaskNotFound(_))));
    }

    #[tokio::test]
    async fn the_board_keeps_the_write_guard_told_of_open_tasks() {
        use aionui_ai_agent::{ConversationToolGuard, ToolGuardDecision};
        use aionui_api_types::TeamGuardrails;

        let repo = Arc::new(MockTeamRepo::new());
        let governance = Arc::new(TeamGovernanceRegistry::new());
        let expert = crate::types::TeamAgent {
            slot_id: "slot-alarm".into(),
            name: "Alarm Expert".into(),
            role: crate::types::TeammateRole::Teammate,
            conversation_id: "conv-alarm".into(),
            backend: "aionrs".into(),
            model: "default".into(),
            assistant_id: None,
            status: None,
            conversation_type: None,
            cli_path: None,
            write_policy: None,
        };
        governance.sync_team(
            "t1",
            "system_default_user",
            "/ws",
            Some(TeamGuardrails {
                require_requirement_confirmation: Some(true),
                ..Default::default()
            }),
            &[expert],
            None,
        );
        let board = TaskBoard::new(repo).with_governance(governance.clone());
        board.seed_governance("t1").await.unwrap();
        let edit = || {
            governance.check_tool_call(
                "conv-alarm",
                "/ws",
                "Write",
                &serde_json::json!({ "file_path": "alarm/alarm.c", "content": "x" }),
            )
        };
        assert!(matches!(edit(), ToolGuardDecision::Deny(msg) if msg.contains("TEAM_WRITE_TASK_REQUIRED")));

        let evaluation = board
            .create_task_with_metadata(
                "t1",
                "[R1] Evaluate the alarm change",
                None,
                Some("slot-alarm"),
                &[],
                Some(serde_json::json!({ "kind": "evaluate" })),
            )
            .await
            .unwrap();
        assert!(matches!(edit(), ToolGuardDecision::Deny(msg) if msg.contains("TEAM_WRITE_EVALUATION_ONLY")));

        let change = board
            .create_task("t1", "[R1] Change the alarm", None, Some("slot-alarm"), &[])
            .await
            .unwrap();
        assert_eq!(edit(), ToolGuardDecision::Allow);

        for task in [&evaluation, &change] {
            board
                .update_task(
                    "t1",
                    &task.id,
                    &TaskUpdate {
                        status: Some(TaskStatus::Completed),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }
        assert!(matches!(edit(), ToolGuardDecision::Deny(msg) if msg.contains("TEAM_WRITE_TASK_REQUIRED")));
    }

    #[tokio::test]
    async fn update_task_status() {
        let repo = Arc::new(MockTeamRepo::new());
        let board = TaskBoard::new(repo);

        let task = create_simple_task(&board, "t1", "Work").await;
        let updated = board
            .update_task(
                "t1",
                &task.id,
                &TaskUpdate {
                    status: Some(TaskStatus::InProgress),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(updated.status, TaskStatus::InProgress);
    }

    #[tokio::test]
    async fn update_task_description_and_owner() {
        let repo = Arc::new(MockTeamRepo::new());
        let board = TaskBoard::new(repo);

        let task = create_simple_task(&board, "t1", "Work").await;
        let updated = board
            .update_task(
                "t1",
                &task.id,
                &TaskUpdate {
                    description: Some("New desc".into()),
                    owner: Some("a2".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(updated.description.as_deref(), Some("New desc"));
        assert_eq!(updated.owner.as_deref(), Some("a2"));
    }

    #[tokio::test]
    async fn update_nonexistent_task_fails() {
        let repo = Arc::new(MockTeamRepo::new());
        let board = TaskBoard::new(repo);

        let result = board.update_task("t1", "nonexistent", &TaskUpdate::default()).await;
        assert!(matches!(result, Err(TeamError::TaskNotFound(_))));
    }

    #[tokio::test]
    async fn complete_task_unblocks_downstream() {
        let repo = Arc::new(MockTeamRepo::new());
        let board = TaskBoard::new(repo);

        let task_a = create_simple_task(&board, "t1", "A").await;
        let task_b = board
            .create_task("t1", "B", None, None, std::slice::from_ref(&task_a.id))
            .await
            .unwrap();

        assert_eq!(task_b.blocked_by, vec![task_a.id.clone()]);

        board
            .update_task(
                "t1",
                &task_a.id,
                &TaskUpdate {
                    status: Some(TaskStatus::Completed),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let tasks = board.list_tasks("t1").await.unwrap();
        let b = tasks.iter().find(|t| t.id == task_b.id).unwrap();
        assert!(b.blocked_by.is_empty());
    }

    #[tokio::test]
    async fn complete_task_unblocks_multiple_downstream() {
        let repo = Arc::new(MockTeamRepo::new());
        let board = TaskBoard::new(repo);

        let task_a = create_simple_task(&board, "t1", "A").await;
        let task_b = board
            .create_task("t1", "B", None, None, std::slice::from_ref(&task_a.id))
            .await
            .unwrap();
        let task_c = board
            .create_task("t1", "C", None, None, std::slice::from_ref(&task_a.id))
            .await
            .unwrap();

        board
            .update_task(
                "t1",
                &task_a.id,
                &TaskUpdate {
                    status: Some(TaskStatus::Completed),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let tasks = board.list_tasks("t1").await.unwrap();
        let b = tasks.iter().find(|t| t.id == task_b.id).unwrap();
        let c = tasks.iter().find(|t| t.id == task_c.id).unwrap();
        assert!(b.blocked_by.is_empty());
        assert!(c.blocked_by.is_empty());
    }

    #[tokio::test]
    async fn partial_unblock_preserves_other_dependencies() {
        let repo = Arc::new(MockTeamRepo::new());
        let board = TaskBoard::new(repo);

        let task_a = create_simple_task(&board, "t1", "A").await;
        let task_x = create_simple_task(&board, "t1", "X").await;
        let task_b = board
            .create_task("t1", "B", None, None, &[task_a.id.clone(), task_x.id.clone()])
            .await
            .unwrap();

        assert_eq!(task_b.blocked_by.len(), 2);

        board
            .update_task(
                "t1",
                &task_a.id,
                &TaskUpdate {
                    status: Some(TaskStatus::Completed),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let tasks = board.list_tasks("t1").await.unwrap();
        let b = tasks.iter().find(|t| t.id == task_b.id).unwrap();
        assert_eq!(b.blocked_by, vec![task_x.id]);
    }

    #[tokio::test]
    async fn complete_task_no_downstream_is_noop() {
        let repo = Arc::new(MockTeamRepo::new());
        let board = TaskBoard::new(repo);

        let task = create_simple_task(&board, "t1", "Standalone").await;
        let updated = board
            .update_task(
                "t1",
                &task.id,
                &TaskUpdate {
                    status: Some(TaskStatus::Completed),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(updated.status, TaskStatus::Completed);
    }

    #[tokio::test]
    async fn list_tasks_empty() {
        let repo = Arc::new(MockTeamRepo::new());
        let board = TaskBoard::new(repo);

        let tasks = board.list_tasks("t1").await.unwrap();
        assert!(tasks.is_empty());
    }

    #[tokio::test]
    async fn list_tasks_returns_all() {
        let repo = Arc::new(MockTeamRepo::new());
        let board = TaskBoard::new(repo);

        create_simple_task(&board, "t1", "A").await;
        create_simple_task(&board, "t1", "B").await;
        create_simple_task(&board, "t2", "C").await;

        let tasks = board.list_tasks("t1").await.unwrap();
        assert_eq!(tasks.len(), 2);
    }

    fn meta_i64(task: &TeamTask, key: &str) -> Option<i64> {
        task.metadata
            .as_ref()
            .and_then(|meta| meta.get(key))
            .and_then(serde_json::Value::as_i64)
    }

    fn changes_requested(task_id: &str) -> TeamStructuredHandoff {
        TeamStructuredHandoff {
            task_id: task_id.to_owned(),
            status: aionui_api_types::TeamHandoffStatus::ChangesRequested,
            summary: "guard missing".into(),
            files_changed: vec![],
            interfaces: vec![],
            evidence: vec![],
            card_updated: None,
            open_questions: vec![],
            concerns: vec![],
            submitted_at: Some(now_ms()),
        }
    }

    fn completed() -> TaskUpdate {
        TaskUpdate {
            status: Some(TaskStatus::Completed),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn completing_a_task_records_when_and_readies_the_task_waiting_on_it() {
        let repo = Arc::new(MockTeamRepo::new());
        let board = TaskBoard::new(repo);
        let change = create_simple_task(&board, "t1", "[R1] Change").await;
        let other = create_simple_task(&board, "t1", "[R1] Other change").await;
        let check = board
            .create_task("t1", "[R1] Check", None, None, &[change.id.clone(), other.id.clone()])
            .await
            .unwrap();

        let done = board.update_task("t1", &change.id, &completed()).await.unwrap();
        let first_completion = meta_i64(&done, "completed_at").expect("completion time");
        let check_now = board.find_task("t1", &check.id).await.unwrap();
        assert_eq!(check_now.blocked_by, vec![other.id.clone()]);
        assert_eq!(
            meta_i64(&check_now, "ready_at"),
            None,
            "still waits on the other change"
        );

        board.update_task("t1", &other.id, &completed()).await.unwrap();
        let check_now = board.find_task("t1", &check.id).await.unwrap();
        assert!(check_now.blocked_by.is_empty());
        let ready = meta_i64(&check_now, "ready_at").expect("ready time");
        assert!(ready >= first_completion);

        // Completing it again keeps the first completion time and does not move the check.
        let again = board.update_task("t1", &change.id, &completed()).await.unwrap();
        assert_eq!(meta_i64(&again, "completed_at"), Some(first_completion));
        let check_now = board.find_task("t1", &check.id).await.unwrap();
        assert_eq!(meta_i64(&check_now, "ready_at"), Some(ready));
    }

    #[tokio::test]
    async fn a_check_that_asked_for_changes_does_not_release_the_task_waiting_on_it() {
        let repo = Arc::new(MockTeamRepo::new());
        let board = TaskBoard::new(repo);
        let check = create_simple_task(&board, "t1", "[R1] Check").await;
        let release = board
            .create_task("t1", "[R1] Release", None, None, std::slice::from_ref(&check.id))
            .await
            .unwrap();
        let outcome = board
            .submit_handoff(
                "t1",
                &check.id,
                TaskStatus::Completed,
                changes_requested(&check.id),
                HandoffDependents::Hold,
                None,
            )
            .await
            .unwrap();
        assert_eq!(outcome.task.status, TaskStatus::Completed);
        assert!(outcome.unblocked.is_empty());
        assert!(meta_i64(&outcome.task, "completed_at").is_some());

        // Marking it completed again by hand does not release it either.
        board.update_task("t1", &check.id, &completed()).await.unwrap();
        let release_now = board.find_task("t1", &release.id).await.unwrap();
        assert_eq!(release_now.blocked_by, vec![check.id.clone()]);
    }

    #[tokio::test]
    async fn a_change_sent_back_and_then_completed_releases_the_task_waiting_on_it() {
        let repo = Arc::new(MockTeamRepo::new());
        let board = TaskBoard::new(repo);
        let change = create_simple_task(&board, "t1", "[R1] Change").await;
        let next = board
            .create_task("t1", "[R1] Next", None, None, std::slice::from_ref(&change.id))
            .await
            .unwrap();
        board.update_task("t1", &change.id, &completed()).await.unwrap();
        assert!(board.find_task("t1", &next.id).await.unwrap().blocked_by.is_empty());

        // The lead reviews the change and sends it back: it reopens and the next task waits again.
        let sent_back = board
            .submit_handoff(
                "t1",
                &change.id,
                TaskStatus::InProgress,
                changes_requested(&change.id),
                HandoffDependents::Reblock,
                None,
            )
            .await
            .unwrap();
        assert_eq!(sent_back.task.status, TaskStatus::InProgress);
        assert_eq!(
            board.find_task("t1", &next.id).await.unwrap().blocked_by,
            vec![change.id.clone()]
        );

        // The member corrects it and marks it completed without a new handoff.
        board.update_task("t1", &change.id, &completed()).await.unwrap();
        assert!(board.find_task("t1", &next.id).await.unwrap().blocked_by.is_empty());
    }
}
