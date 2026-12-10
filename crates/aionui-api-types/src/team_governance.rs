use aionui_common::TimestampMs;
use serde::{Deserialize, Serialize};

/// Protected marker range inside a generated markdown artifact (e.g. feature cards).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamProtectedRegion {
    pub path: String,
    pub start: String,
    pub end: String,
}

/// Per-member write scope enforced by `TeamWriteGuard` and surfaced in the
/// governance UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum TeamMemberWritePolicy {
    Unrestricted,
    Scoped {
        writable_paths: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        auxiliary_writable_paths: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        protected_markers: Vec<TeamProtectedRegion>,
    },
    Readonly {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        auxiliary_writable_paths: Vec<String>,
    },
}

/// Team-level FinOps, write-scope, and execution circuit-breaker guardrails.
///
/// There is deliberately no wall-clock limit: members often run on slow local
/// models, so a long turn is normal and must never be cut off for its duration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamGuardrails {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enforce_write_scope: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_steps_per_turn: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_budget: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_rework_cycles: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent_workers: Option<u32>,
    /// Warn (never pause) when two members trade messages rapidly without task
    /// progress. Off unless explicitly `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ping_pong_watchdog: Option<bool>,
    /// Members get no task for a requirement (`R1`, …) until the user confirmed it through
    /// `team_ask_user` with `confirm_requirements`, and past `max_rework_cycles` until the user
    /// confirms again. Off unless explicitly `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require_requirement_confirmation: Option<bool>,
}

/// Request body for `POST /api/teams/:id/agents/:slot_id/write-grants`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantSharedWriteRequest {
    pub paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
}

/// Reason a member's write tool call was rejected by `TeamWriteGuard`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamPolicyViolationReason {
    OutOfScope,
    ReadonlyRole,
    ProtectedRegion,
    SharedLocked,
    /// Every open task the member owns is a read-only evaluation (`kind: "evaluate"`).
    EvaluationOnly,
    /// The requirement gate is on and the member owns no open task.
    TaskRequired,
}

/// Owning expert / slot hint surfaced on a write-policy violation event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamPolicyViolationOwner {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expert_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot_id: Option<String>,
    pub name: String,
}

/// Payload for `team.policyViolation` WebSocket event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamPolicyViolationPayload {
    pub id: String,
    pub team_id: String,
    pub slot_id: String,
    pub path: String,
    pub tool: String,
    pub reason: TeamPolicyViolationReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_owner: Option<TeamPolicyViolationOwner>,
    /// `true` when the write went through and this event only records it: an expert changed a
    /// file another expert owns. `false` when the write was blocked.
    #[serde(default)]
    pub allowed: bool,
    pub created_at: TimestampMs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamGuardrailMetric {
    TurnSteps,
    TokenBudget,
    ReworkCycles,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamGuardrailLevel {
    Warning,
    Tripped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamGuardrailSource {
    Backend,
    Local,
}

/// Payload for `team.guardrailTriggered` WebSocket event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamGuardrailTriggeredPayload {
    pub id: String,
    pub team_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot_id: Option<String>,
    pub metric: TeamGuardrailMetric,
    pub level: TeamGuardrailLevel,
    pub current: u64,
    pub limit: u64,
    pub paused: bool,
    pub source: TeamGuardrailSource,
    pub created_at: TimestampMs,
}

// ---------------------------------------------------------------------------
// Phase 3: Atomic Handoff, Convoy Batches, Watchdog, Onboarding Barrier
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamHandoffStatus {
    Passed,
    Blocked,
    ChangesRequested,
}

/// Atomic structured handoff committed together with task completion via `team_submit_handoff`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamStructuredHandoff {
    pub task_id: String,
    pub status: TeamHandoffStatus,
    pub summary: String,
    #[serde(default)]
    pub files_changed: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub interfaces: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_updated: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_questions: Vec<String>,
    /// With `passed`: what the user should know before accepting (a change without precedent, a
    /// risk); the check still passed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub concerns: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submitted_at: Option<TimestampMs>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamRequirementStage {
    Planning,
    Implementing,
    Verifying,
    Blocked,
    Done,
}

/// One tracked requirement (`R1`, `R2`, ...) inside an engine-managed Convoy batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamRequirementItem {
    pub id: String,
    pub batch_id: String,
    pub key: String,
    pub title: String,
    pub stage: TeamRequirementStage,
    #[serde(default)]
    pub owner_slots: Vec<String>,
    #[serde(default)]
    pub rework_cycles: u32,
    #[serde(default)]
    pub task_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub handoffs: Vec<TeamStructuredHandoff>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resource_locks: Vec<String>,
    /// When the user confirmed the requirement; `None` while it is not confirmed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed_at: Option<TimestampMs>,
    /// The confirmation rounds: what the lead asked and what the user answered.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub confirmation_rounds: Vec<TeamConfirmationRound>,
    /// When the user accepted the finished change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted_at: Option<TimestampMs>,
    /// The user accepted although the check did not pass.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub accepted_waived: bool,
    /// When the user last sent the finished change back for changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reopened_at: Option<TimestampMs>,
    pub created_at: TimestampMs,
    pub updated_at: TimestampMs,
}

/// One question of a confirmation round and the user's answer to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamConfirmationExchange {
    pub question: String,
    /// The chosen option labels and any text the user typed.
    #[serde(default)]
    pub answer: Vec<String>,
}

/// One answered `team_ask_user` call with `confirm_requirements`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamConfirmationRound {
    /// `confirm` for the requirement confirmation, `continue` past the rework limit, `review` for
    /// the note the user wrote when sending a finished change back.
    pub kind: String,
    /// The user picked the confirmation (or continue) option.
    pub picked: bool,
    #[serde(default)]
    pub exchanges: Vec<TeamConfirmationExchange>,
    pub answered_at: TimestampMs,
}

/// The user's decision on a finished requirement: `POST /api/teams/:id/requirements/:key/review`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamRequirementDecision {
    /// Accept the change.
    Accept,
    /// Accept although the check did not pass.
    Waive,
    /// Send it back: the lead gets the note and a new correction round is allowed.
    Changes,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamRequirementReviewRequest {
    pub decision: TeamRequirementDecision,
    /// What should change (with `changes`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamBatchStatus {
    Draft,
    Active,
    Completed,
    Cancelled,
}

/// Engine-managed Convoy batch returned by `GET /api/teams/:id/batches` and `team.batchChanged`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamBatchState {
    pub id: String,
    pub team_id: String,
    pub status: TeamBatchStatus,
    pub max_concurrent_workers: u32,
    #[serde(default)]
    pub requirements: Vec<TeamRequirementItem>,
    pub created_at: TimestampMs,
    pub updated_at: TimestampMs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamWatchdogAlertKind {
    IdlePolling,
    PingPong,
}

/// Payload for `team.watchdogAlert` WebSocket event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamWatchdogAlertPayload {
    pub id: String,
    pub team_id: String,
    pub slot_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_slot_id: Option<String>,
    pub kind: TeamWatchdogAlertKind,
    pub detail: String,
    pub count: u32,
    pub paused: bool,
    pub source: TeamGuardrailSource,
    pub created_at: TimestampMs,
}

/// Body of `PUT /api/teams/:id/night-duty`: the team works unattended until `until`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamNightDutyRequest {
    pub until: TimestampMs,
    /// The end as the user reads it ("07:30"), for the lead's notice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_label: Option<String>,
    /// Absolute folders outside the team's workspace that members may still write to, such as
    /// the knowledge folder of a team working in a separate worktree.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub writable_roots: Vec<String>,
}

/// What stopped a member during night duty.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamNightBlockerKind {
    /// A shell command that night duty refuses.
    Command,
    /// A file write outside the workspace.
    Write,
    /// A question for the user, saved for the morning.
    Question,
}

/// One refused command, refused write or saved question of a night.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamNightBlocker {
    pub id: String,
    pub kind: TeamNightBlockerKind,
    pub slot_id: String,
    /// The command, the path, or the questions as one text.
    pub detail: String,
    /// Why it was refused (empty for a question).
    #[serde(default)]
    pub reason: String,
    /// The questions as asked, for the user to answer in the morning.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub questions: Vec<crate::TeamQuestionPrompt>,
    /// How many times the same thing was refused.
    pub count: u32,
    pub at: TimestampMs,
}

/// A team's night duty: `GET`/`PUT`/`DELETE /api/teams/:id/night-duty`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamNightDuty {
    pub team_id: String,
    pub started_at: TimestampMs,
    pub until: TimestampMs,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<TimestampMs>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub writable_roots: Vec<String>,
    /// Requirements the lead was handed when the duty started.
    #[serde(default)]
    pub requirements: Vec<String>,
    #[serde(default)]
    pub blockers: Vec<TeamNightBlocker>,
}

/// Body of `PATCH /api/teams/:id/workspace`: the team moves to another folder, such as its own
/// worktree. The team's session is stopped first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamWorkspaceChangeRequest {
    pub workspace: String,
    /// `shared` or `isolated`.
    pub workspace_mode: String,
}

/// Optional body for `POST /api/teams/:id/onboarding/release`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseOnboardingBarrierRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamOnboardingBarrierStatus {
    Waiting,
    Ready,
    Released,
}

/// Engine-level onboarding barrier state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamOnboardingBarrierState {
    pub team_id: String,
    pub status: TeamOnboardingBarrierStatus,
    #[serde(default)]
    pub waiting_slots: Vec<String>,
    #[serde(default)]
    pub completed_slots: Vec<String>,
    pub lead_slot_id: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn write_policy_tagged_enum_roundtrips_matching_frontend_wire_shape() {
        let scoped = TeamMemberWritePolicy::Scoped {
            writable_paths: vec!["src/alarm/".into()],
            auxiliary_writable_paths: vec![".woody/features/alarm.md".into()],
            protected_markers: vec![TeamProtectedRegion {
                path: ".woody/features/alarm.md".into(),
                start: "<!-- woody:generated:start -->".into(),
                end: "<!-- woody:generated:end -->".into(),
            }],
        };
        let value = serde_json::to_value(&scoped).expect("serialize policy");
        assert_eq!(value["mode"], "scoped");
        assert_eq!(value["writable_paths"], json!(["src/alarm/"]));
        let restored: TeamMemberWritePolicy = serde_json::from_value(value).expect("deserialize policy");
        assert_eq!(restored, scoped);

        let readonly: TeamMemberWritePolicy =
            serde_json::from_value(json!({ "mode": "readonly", "auxiliary_writable_paths": [".woody/business.md"] }))
                .expect("deserialize readonly");
        assert_eq!(
            readonly,
            TeamMemberWritePolicy::Readonly {
                auxiliary_writable_paths: vec![".woody/business.md".into()],
            }
        );
    }

    #[test]
    fn guardrails_and_batch_wire_shapes_match_frontend_contract() {
        let guardrails: TeamGuardrails = serde_json::from_value(json!({
            "enforce_write_scope": true,
            "max_steps_per_turn": 40,
            "token_budget": null,
            "max_rework_cycles": 2,
            "max_concurrent_workers": 3,
            "ping_pong_watchdog": true
        }))
        .expect("deserialize guardrails");
        assert_eq!(guardrails.enforce_write_scope, Some(true));
        assert_eq!(guardrails.token_budget, None);
        assert_eq!(guardrails.max_concurrent_workers, Some(3));
        assert_eq!(guardrails.ping_pong_watchdog, Some(true));

        // Rows saved before the duration limit was removed still load; the old key is ignored.
        let legacy: TeamGuardrails =
            serde_json::from_value(json!({ "max_turn_duration_ms": 600000 })).expect("deserialize legacy guardrails");
        assert_eq!(legacy, TeamGuardrails::default());

        let handoff: TeamStructuredHandoff = serde_json::from_value(json!({
            "task_id": "tk-1",
            "status": "changes_requested",
            "summary": "Missing guard",
            "files_changed": ["src/a.c"],
            "evidence": ["Checked (src/a.c:12)"]
        }))
        .expect("deserialize handoff");
        assert_eq!(handoff.status, TeamHandoffStatus::ChangesRequested);
    }
}
