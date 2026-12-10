use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, RwLock};

use aionui_ai_agent::{ConversationToolGuard, ToolGuardDecision};
use aionui_api_types::{
    TeamGuardrailLevel, TeamGuardrailMetric, TeamGuardrailSource, TeamGuardrailTriggeredPayload, TeamGuardrails,
    TeamMemberWritePolicy, TeamNightBlocker, TeamNightBlockerKind, TeamNightDuty, TeamOnboardingBarrierState,
    TeamOnboardingBarrierStatus, TeamPolicyViolationOwner, TeamPolicyViolationPayload, TeamPolicyViolationReason,
    TeamProtectedRegion, WebSocketMessage,
};
use aionui_common::{TimestampMs, generate_id, now_ms};
use aionui_realtime::EventBroadcaster;
use dashmap::DashMap;
use serde_json::Value;
use tracing::{info, warn};

use crate::events::TEAM_POLICY_VIOLATION_EVENT;
use crate::night_duty::{self, NightDutyState};
use crate::orchestration::{TeamTaskOrchestrationMeta, extract_task_requirement_keys};
use crate::types::{TaskStatus, TeamAgent, TeamTask, TeammateRole};

const WARNING_RATIO_NUM: u64 = 4;
const WARNING_RATIO_DEN: u64 = 5;

#[derive(Debug, Clone)]
pub struct SharedWriteGrant {
    pub path: String,
    pub slot_id: String,
    pub task_id: Option<String>,
    pub granted_at: TimestampMs,
}

#[derive(Debug, Clone)]
pub struct ResourceLockHold {
    pub lock_name: String,
    pub slot_id: String,
    pub task_id: Option<String>,
    pub acquired_at: TimestampMs,
}

#[derive(Debug, Clone, Default)]
pub struct SlotRuntimeMetrics {
    pub active_turn_id: Option<String>,
    pub turn_step_count: u32,
    pub session_input_tokens: u64,
    pub session_output_tokens: u64,
    pub consecutive_idle_poll_turns: u32,
    pub turn_only_poll_tools: bool,
    pub turn_saw_tool_call: bool,
    pub tripped_pause_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteViolation {
    pub path: String,
    pub reason: TeamPolicyViolationReason,
    pub actual_owner: Option<TeamPolicyViolationOwner>,
}

struct TeamGovernanceEntry {
    user_id: String,
    workspace: String,
    guardrails: TeamGuardrails,
    agents: Vec<TeamAgent>,
    broadcaster: Option<Arc<dyn EventBroadcaster>>,
    /// Normalized path -> active exclusive shared-write grant.
    shared_grants: HashMap<String, SharedWriteGrant>,
    /// Lock name (e.g. `hardware:serial`) -> active exclusive holder.
    resource_locks: HashMap<String, ResourceLockHold>,
    /// Per-slot FinOps and watchdog runtime counters.
    slot_metrics: HashMap<String, SlotRuntimeMetrics>,
    /// Emitted guardrail alert dedup keys (e.g. `steps:<slot>:<turn>:warning`).
    emitted_alerts: HashSet<String>,
    /// Engine-level onboarding barrier state (when active).
    onboarding_barrier: Option<TeamOnboardingBarrierState>,
    /// `(slot_id, path)` of the other experts' files a member changed in its current turn, so
    /// each one is reported once per turn.
    cross_owner_notices: HashSet<(String, String)>,
    /// Open tasks by id, kept in step with the task board. `None` until the session loads them.
    open_tasks: Option<HashMap<String, OpenTask>>,
}

/// A pending or in-progress task with an owner, as the write guard needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct OpenTask {
    owner: String,
    evaluation: bool,
    /// The task carries a requirement number (`[R3]` or `requirement_key`).
    requirement: bool,
}

impl OpenTask {
    fn of(task: &TeamTask) -> Option<Self> {
        if !matches!(task.status, TaskStatus::Pending | TaskStatus::InProgress) {
            return None;
        }
        let owner = task.owner.as_deref().map(str::trim).filter(|owner| !owner.is_empty())?;
        Some(Self {
            owner: owner.to_owned(),
            evaluation: TeamTaskOrchestrationMeta::from_metadata(task.metadata.as_ref()).is_evaluation(),
            requirement: !extract_task_requirement_keys(task).is_empty(),
        })
    }
}

/// The knowledge folder in a shared workspace: cards, the business overview and team folders.
const KNOWLEDGE_DIR: &str = ".woody";

/// Shared runtime registry holding live per-team write policies, FinOps
/// guardrails, exclusive shared write locks, hardware resource locks,
/// FinOps counters, and onboarding barrier state.
#[derive(Default)]
pub struct TeamGovernanceRegistry {
    teams: DashMap<String, Arc<RwLock<TeamGovernanceEntry>>>,
    /// `conversation_id` -> `(team_id, slot_id)`.
    conv_index: DashMap<String, (String, String)>,
    /// Night duty per team: the running one, or the last one until the next starts.
    night: DashMap<String, NightDutyState>,
}

impl TeamGovernanceRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers or refreshes a team's live governance state and conversation index.
    pub fn sync_team(
        &self,
        team_id: &str,
        user_id: &str,
        workspace: &str,
        guardrails: Option<TeamGuardrails>,
        agents: &[TeamAgent],
        broadcaster: Option<Arc<dyn EventBroadcaster>>,
    ) {
        let entry_arc = self
            .teams
            .entry(team_id.to_owned())
            .or_insert_with(|| {
                Arc::new(RwLock::new(TeamGovernanceEntry {
                    user_id: user_id.to_owned(),
                    workspace: workspace.to_owned(),
                    guardrails: guardrails.clone().unwrap_or_default(),
                    agents: agents.to_vec(),
                    broadcaster: broadcaster.clone(),
                    shared_grants: HashMap::new(),
                    resource_locks: HashMap::new(),
                    slot_metrics: HashMap::new(),
                    emitted_alerts: HashSet::new(),
                    onboarding_barrier: None,
                    cross_owner_notices: HashSet::new(),
                    open_tasks: None,
                }))
            })
            .clone();

        if let Ok(mut entry) = entry_arc.write() {
            // Remove stale conversation index pointers for removed agents.
            for old in &entry.agents {
                if !agents.iter().any(|a| a.conversation_id == old.conversation_id) {
                    self.conv_index.remove(&old.conversation_id);
                }
            }
            entry.user_id = user_id.to_owned();
            entry.workspace = workspace.to_owned();
            if let Some(g) = guardrails {
                entry.guardrails = g;
            }
            entry.agents = agents.to_vec();
            if broadcaster.is_some() {
                entry.broadcaster = broadcaster;
            }
        }

        for agent in agents {
            self.conv_index.insert(
                agent.conversation_id.clone(),
                (team_id.to_owned(), agent.slot_id.clone()),
            );
        }
    }

    /// Removes all governance state and conversation mappings for a deleted team.
    pub fn remove_team(&self, team_id: &str) {
        self.night.remove(team_id);
        if let Some((_, entry_arc)) = self.teams.remove(team_id)
            && let Ok(entry) = entry_arc.read()
        {
            for agent in &entry.agents {
                self.conv_index.remove(&agent.conversation_id);
            }
        }
    }

    /// Replaces a team's view of open tasks with the task board's tasks. The session calls this
    /// once on start; until then no member is limited for lacking a task.
    pub fn seed_tasks(&self, team_id: &str, tasks: &[TeamTask]) {
        if let Some(entry_arc) = self.teams.get(team_id)
            && let Ok(mut entry) = entry_arc.write()
        {
            entry.open_tasks = Some(
                tasks
                    .iter()
                    .filter_map(|task| OpenTask::of(task).map(|open| (task.id.clone(), open)))
                    .collect(),
            );
        }
    }

    /// Records a created or changed task in the team's view of open tasks.
    pub fn note_task(&self, team_id: &str, task: &TeamTask) {
        if let Some(entry_arc) = self.teams.get(team_id)
            && let Ok(mut entry) = entry_arc.write()
            && let Some(open_tasks) = entry.open_tasks.as_mut()
        {
            match OpenTask::of(task) {
                Some(open) => {
                    open_tasks.insert(task.id.clone(), open);
                }
                None => {
                    open_tasks.remove(&task.id);
                }
            }
        }
    }

    /// Resolves `(team_id, slot_id)` for a conversation owned by a team member.
    pub fn lookup_conversation(&self, conversation_id: &str) -> Option<(String, String)> {
        self.conv_index.get(conversation_id).map(|r| r.value().clone())
    }

    /// Updates live guardrails for a team (takes effect immediately on running agents).
    pub fn update_guardrails(&self, team_id: &str, guardrails: TeamGuardrails) {
        if let Some(entry_arc) = self.teams.get(team_id)
            && let Ok(mut entry) = entry_arc.write()
        {
            entry.guardrails = guardrails;
            // Clear token/step alert dedup keys so raised budgets re-evaluate cleanly.
            entry.emitted_alerts.clear();
        }
    }

    /// Returns a snapshot of the team's active guardrails.
    pub fn guardrails_for(&self, team_id: &str) -> TeamGuardrails {
        self.teams
            .get(team_id)
            .and_then(|e| e.read().ok().map(|guard| guard.guardrails.clone()))
            .unwrap_or_default()
    }

    /// Starts night duty, or moves the end of a running one and keeps its blockers. Returns the
    /// duty and whether it just started.
    pub fn start_night_duty(
        &self,
        team_id: &str,
        until: TimestampMs,
        until_label: Option<String>,
        writable_roots: Vec<String>,
        requirements: Vec<String>,
    ) -> (TeamNightDuty, bool) {
        if let Some(mut running) = self.night.get_mut(team_id)
            && running.is_active(now_ms())
        {
            running.duty.until = until;
            running.duty.until_label = until_label;
            running.duty.writable_roots = writable_roots;
            return (running.duty.clone(), false);
        }
        let mut state = NightDutyState::new(team_id, until, writable_roots, requirements);
        state.duty.until_label = until_label;
        let duty = state.duty.clone();
        self.night.insert(team_id.to_owned(), state);
        (duty, true)
    }

    /// Ends the team's night duty; it stays readable until the next one starts. A duty past its
    /// end ended at its end.
    pub fn end_night_duty(&self, team_id: &str) -> Option<TeamNightDuty> {
        let mut state = self.night.get_mut(team_id)?;
        if state.duty.ended_at.is_none() {
            state.duty.ended_at = Some(now_ms().min(state.duty.until));
        }
        Some(state.duty.clone())
    }

    /// The team's night duty, running or last ended.
    pub fn night_duty(&self, team_id: &str) -> Option<TeamNightDuty> {
        self.night.get(team_id).map(|state| state.duty.clone())
    }

    /// The team's night duty while it runs.
    pub fn active_night_duty(&self, team_id: &str) -> Option<TeamNightDuty> {
        self.night
            .get(team_id)
            .filter(|state| state.is_active(now_ms()))
            .map(|state| state.duty.clone())
    }

    /// Saves a member's question for the morning while night duty runs; `None` by day.
    pub fn save_night_question(
        &self,
        team_id: &str,
        slot_id: &str,
        questions: Vec<aionui_api_types::TeamQuestionPrompt>,
    ) -> Option<TeamNightBlocker> {
        let mut state = self.night.get_mut(team_id)?;
        if !state.is_active(now_ms()) {
            return None;
        }
        let detail = questions
            .iter()
            .map(|q| q.question.trim())
            .collect::<Vec<_>>()
            .join(" / ");
        Some(state.record_with_questions(TeamNightBlockerKind::Question, slot_id, &detail, "", questions))
    }

    /// Night duty's check of a tool call: `None` lets the usual checks decide.
    fn night_check(
        &self,
        team_id: &str,
        slot_id: &str,
        workspace: &str,
        tool_name: &str,
        input: &Value,
    ) -> Option<ToolGuardDecision> {
        let mut state = self.night.get_mut(team_id)?;
        if !state.is_active(now_ms()) {
            return None;
        }
        let (team_workspace, auxiliary) = self
            .teams
            .get(team_id)
            .and_then(|entry| {
                entry.read().ok().map(|entry| {
                    let auxiliary = entry
                        .agents
                        .iter()
                        .find(|agent| agent.slot_id == slot_id)
                        .map(|agent| absolute_auxiliary_roots(agent.write_policy.as_ref()))
                        .unwrap_or_default();
                    (entry.workspace.clone(), auxiliary)
                })
            })
            .unwrap_or_default();
        let mut extra = state.duty.writable_roots.clone();
        extra.extend(auxiliary);
        let roots = night_duty::writable_roots(workspace, &team_workspace, &extra);
        if let Some((command, workdir)) = night_duty::shell_command(tool_name, input) {
            let cwd = match workdir {
                Some(dir) if is_absolute_path(&dir) => dir,
                Some(dir) => Path::new(workspace).join(dir).to_string_lossy().into_owned(),
                None => workspace.to_owned(),
            };
            let reason = night_duty::refuse_command(&command, &cwd, &roots)?;
            state.record(TeamNightBlockerKind::Command, slot_id, &command, &reason);
            info!(team_id, slot_id, "night duty refused a command");
            return Some(ToolGuardDecision::Deny(night_duty::refusal_text(&reason)));
        }
        let target = extract_write_target_path(tool_name, input)?;
        if night_duty::inside_roots(&target, workspace, &roots) {
            return None;
        }
        let reason = "writing outside the workspace waits for the user";
        state.record(TeamNightBlockerKind::Write, slot_id, &target, reason);
        info!(team_id, slot_id, "night duty refused a write outside the workspace");
        Some(ToolGuardDecision::Deny(night_duty::refusal_text(reason)))
    }

    /// Grants exclusive write permission for normalized workspace paths to `slot_id`.
    /// Fails if another slot already holds an active exclusive lock on any requested path.
    pub fn grant_shared_write(
        &self,
        team_id: &str,
        slot_id: &str,
        paths: &[String],
        task_id: Option<String>,
    ) -> Result<Vec<String>, String> {
        let entry_arc = self
            .teams
            .get(team_id)
            .ok_or_else(|| format!("Team {team_id} not registered in governance"))?
            .clone();
        let mut entry = entry_arc
            .write()
            .map_err(|_| "Governance registry lock poisoned".to_owned())?;

        let mut normalized_paths = Vec::with_capacity(paths.len());
        for raw in paths {
            let Some(norm) = normalize_workspace_rel_path(&entry.workspace, raw) else {
                return Err(format!("Path escapes team workspace: {raw}"));
            };
            if let Some(existing) = entry.shared_grants.get(&norm)
                && existing.slot_id != slot_id
            {
                return Err(format!(
                    "Path '{norm}' is currently write-locked by slot '{}'",
                    existing.slot_id
                ));
            }
            normalized_paths.push(norm);
        }

        let ts = now_ms();
        for norm in &normalized_paths {
            entry.shared_grants.insert(
                norm.clone(),
                SharedWriteGrant {
                    path: norm.clone(),
                    slot_id: slot_id.to_owned(),
                    task_id: task_id.clone(),
                    granted_at: ts,
                },
            );
        }
        info!(
            team_id,
            slot_id,
            grant_count = normalized_paths.len(),
            task_id = task_id.as_deref().unwrap_or(""),
            "Granted temporary shared write scope"
        );
        Ok(normalized_paths)
    }

    /// Releases all task-scoped temporary write grants when a task completes or hands off.
    pub fn release_grants_for_task(&self, team_id: &str, task_id: &str) {
        if let Some(entry_arc) = self.teams.get(team_id)
            && let Ok(mut entry) = entry_arc.write()
        {
            entry
                .shared_grants
                .retain(|_, grant| grant.task_id.as_deref() != Some(task_id));
        }
    }

    /// Ends what lasts one turn of `slot_id`: the grants given without a task (the user's
    /// "grant once" carries none, so without this it would never be taken back) and the record
    /// of which other experts' files the member already changed in that turn.
    pub fn finish_slot_turn(&self, team_id: &str, slot_id: &str) {
        if let Some(entry_arc) = self.teams.get(team_id)
            && let Ok(mut entry) = entry_arc.write()
        {
            entry
                .shared_grants
                .retain(|_, grant| grant.slot_id != slot_id || grant.task_id.is_some());
            entry.cross_owner_notices.retain(|(slot, _)| slot != slot_id);
        }
    }

    /// Releases all temporary write grants held by a slot (e.g. on agent removal).
    pub fn release_grants_for_slot(&self, team_id: &str, slot_id: &str) {
        if let Some(entry_arc) = self.teams.get(team_id)
            && let Ok(mut entry) = entry_arc.write()
        {
            entry.shared_grants.retain(|_, grant| grant.slot_id != slot_id);
        }
    }

    /// Attempts to acquire all requested exclusive resource locks (e.g. `hardware:serial`)
    /// atomically. Returns `Err((lock_name, holder_slot_id))` on conflict without mutating state.
    pub fn try_acquire_resource_locks(
        &self,
        team_id: &str,
        slot_id: &str,
        task_id: Option<String>,
        locks: &[String],
    ) -> Result<(), (String, String)> {
        if locks.is_empty() {
            return Ok(());
        }
        let Some(entry_arc) = self.teams.get(team_id) else {
            return Ok(());
        };
        let Ok(mut entry) = entry_arc.write() else {
            return Ok(());
        };

        for raw in locks {
            let lock = raw.trim();
            if lock.is_empty() {
                continue;
            }
            if let Some(holder) = entry.resource_locks.get(lock)
                && holder.slot_id != slot_id
            {
                return Err((lock.to_owned(), holder.slot_id.clone()));
            }
        }

        let ts = now_ms();
        for raw in locks {
            let lock = raw.trim();
            if lock.is_empty() {
                continue;
            }
            entry.resource_locks.insert(
                lock.to_owned(),
                ResourceLockHold {
                    lock_name: lock.to_owned(),
                    slot_id: slot_id.to_owned(),
                    task_id: task_id.clone(),
                    acquired_at: ts,
                },
            );
        }
        Ok(())
    }

    /// Releases exclusive resource locks associated with `task_id`.
    pub fn release_resource_locks_for_task(&self, team_id: &str, task_id: &str) {
        if let Some(entry_arc) = self.teams.get(team_id)
            && let Ok(mut entry) = entry_arc.write()
        {
            entry
                .resource_locks
                .retain(|_, hold| hold.task_id.as_deref() != Some(task_id));
        }
    }

    /// Releases all exclusive resource locks held by `slot_id`.
    pub fn release_resource_locks_for_slot(&self, team_id: &str, slot_id: &str) {
        if let Some(entry_arc) = self.teams.get(team_id)
            && let Ok(mut entry) = entry_arc.write()
        {
            entry.resource_locks.retain(|_, hold| hold.slot_id != slot_id);
        }
    }

    /// Returns currently held resource lock names for a slot.
    pub fn active_resource_locks_for_slot(&self, team_id: &str, slot_id: &str) -> Vec<String> {
        let Some(entry_arc) = self.teams.get(team_id) else {
            return Vec::new();
        };
        let Ok(entry) = entry_arc.read() else {
            return Vec::new();
        };
        entry
            .resource_locks
            .values()
            .filter(|hold| hold.slot_id == slot_id)
            .map(|hold| hold.lock_name.clone())
            .collect()
    }

    /// Resets per-turn step counters when a new turn begins on `slot_id`.
    pub fn reset_turn_metrics(&self, team_id: &str, slot_id: &str, turn_id: &str) {
        if let Some(entry_arc) = self.teams.get(team_id)
            && let Ok(mut entry) = entry_arc.write()
        {
            let m = entry.slot_metrics.entry(slot_id.to_owned()).or_default();
            m.active_turn_id = Some(turn_id.to_owned());
            m.turn_step_count = 0;
            m.turn_only_poll_tools = true;
            m.turn_saw_tool_call = false;
            m.tripped_pause_reason = None;
        }
    }

    /// Consumes a pending guardrail pause reason set when an in-turn step or token budget trips.
    pub fn take_tripped_pause_reason(&self, team_id: &str, slot_id: &str) -> Option<String> {
        let entry_arc = self.teams.get(team_id)?;
        let mut entry = entry_arc.write().ok()?;
        entry.slot_metrics.get_mut(slot_id)?.tripped_pause_reason.take()
    }

    /// Records a tool call step for `(team_id, slot_id)`. Returns a guardrail
    /// alert payload if the turn just crossed the 80% warning or 100% hard step limit.
    pub fn record_tool_step(
        &self,
        team_id: &str,
        slot_id: &str,
        tool_name: &str,
    ) -> Option<TeamGuardrailTriggeredPayload> {
        let entry_arc = self.teams.get(team_id)?;
        let mut entry = entry_arc.write().ok()?;

        let is_poll_tool = is_read_only_poll_tool(tool_name);
        let (step_count, turn_id) = {
            let m = entry.slot_metrics.entry(slot_id.to_owned()).or_default();
            m.turn_step_count = m.turn_step_count.saturating_add(1);
            m.turn_saw_tool_call = true;
            if !is_poll_tool {
                m.turn_only_poll_tools = false;
            }
            (m.turn_step_count, m.active_turn_id.clone().unwrap_or_default())
        };

        let limit = entry.guardrails.max_steps_per_turn.filter(|&v| v > 0)?;
        let level = evaluate_threshold(u64::from(step_count), u64::from(limit))?;
        let dedup_key = format!("steps:{slot_id}:{turn_id}:{level:?}");
        if !entry.emitted_alerts.insert(dedup_key) {
            return None;
        }
        if level == TeamGuardrailLevel::Tripped
            && let Some(m) = entry.slot_metrics.get_mut(slot_id)
        {
            m.tripped_pause_reason = Some("guardrail_turn_steps".to_owned());
        }

        Some(TeamGuardrailTriggeredPayload {
            id: format!("guard-{}", generate_id()),
            team_id: team_id.to_owned(),
            slot_id: Some(slot_id.to_owned()),
            metric: TeamGuardrailMetric::TurnSteps,
            level,
            current: u64::from(step_count),
            limit: u64::from(limit),
            paused: level == TeamGuardrailLevel::Tripped,
            source: TeamGuardrailSource::Backend,
            created_at: now_ms(),
        })
    }

    /// Accumulates per-call token usage for `(team_id, slot_id)`. Returns a
    /// guardrail alert payload if the combined team session tokens crossed 80% or 100% of `token_budget`.
    pub fn record_usage(
        &self,
        team_id: &str,
        slot_id: &str,
        input_tokens: u64,
        output_tokens: u64,
    ) -> Option<TeamGuardrailTriggeredPayload> {
        let entry_arc = self.teams.get(team_id)?;
        let mut entry = entry_arc.write().ok()?;

        {
            let m = entry.slot_metrics.entry(slot_id.to_owned()).or_default();
            m.session_input_tokens = m.session_input_tokens.saturating_add(input_tokens);
            m.session_output_tokens = m.session_output_tokens.saturating_add(output_tokens);
        }

        let total_tokens: u64 = entry
            .slot_metrics
            .values()
            .map(|m| m.session_input_tokens.saturating_add(m.session_output_tokens))
            .sum();

        let limit = entry.guardrails.token_budget.filter(|&v| v > 0)?;
        let level = evaluate_threshold(total_tokens, limit)?;
        let dedup_key = format!("tokens:{team_id}:{level:?}");
        if !entry.emitted_alerts.insert(dedup_key) {
            return None;
        }
        if level == TeamGuardrailLevel::Tripped
            && let Some(m) = entry.slot_metrics.get_mut(slot_id)
        {
            m.tripped_pause_reason = Some("guardrail_token_budget".to_owned());
        }

        Some(TeamGuardrailTriggeredPayload {
            id: format!("guard-{}", generate_id()),
            team_id: team_id.to_owned(),
            slot_id: Some(slot_id.to_owned()),
            metric: TeamGuardrailMetric::TokenBudget,
            level,
            current: total_tokens,
            limit,
            paused: level == TeamGuardrailLevel::Tripped,
            source: TeamGuardrailSource::Backend,
            created_at: now_ms(),
        })
    }

    /// Called at turn end to update the consecutive idle-polling turn counter for Deacon watchdog.
    /// Returns the consecutive idle-polling count when it reaches `>= 3`.
    pub fn complete_turn_poll_check(&self, team_id: &str, slot_id: &str) -> Option<u32> {
        let entry_arc = self.teams.get(team_id)?;
        let mut entry = entry_arc.write().ok()?;
        let m = entry.slot_metrics.entry(slot_id.to_owned()).or_default();
        if m.turn_saw_tool_call && m.turn_only_poll_tools {
            m.consecutive_idle_poll_turns = m.consecutive_idle_poll_turns.saturating_add(1);
            if m.consecutive_idle_poll_turns >= 3 {
                return Some(m.consecutive_idle_poll_turns);
            }
        } else {
            m.consecutive_idle_poll_turns = 0;
        }
        None
    }

    /// Resets idle polling counters when real progress (task mutation / new work) occurs.
    pub fn reset_idle_poll_counter(&self, team_id: &str, slot_id: &str) {
        if let Some(entry_arc) = self.teams.get(team_id)
            && let Ok(mut entry) = entry_arc.write()
            && let Some(m) = entry.slot_metrics.get_mut(slot_id)
        {
            m.consecutive_idle_poll_turns = 0;
        }
    }

    /// Returns `(turn_step_count, session_input_tokens, session_output_tokens)` for `TeamSlotWorkPayload`.
    pub fn slot_metrics(&self, team_id: &str, slot_id: &str) -> (Option<u32>, Option<u64>, Option<u64>) {
        let Some(entry_arc) = self.teams.get(team_id) else {
            return (None, None, None);
        };
        let Ok(entry) = entry_arc.read() else {
            return (None, None, None);
        };
        let Some(m) = entry.slot_metrics.get(slot_id) else {
            return (None, None, None);
        };
        let steps = (m.turn_step_count > 0).then_some(m.turn_step_count);
        let input = (m.session_input_tokens > 0).then_some(m.session_input_tokens);
        let output = (m.session_output_tokens > 0).then_some(m.session_output_tokens);
        (steps, input, output)
    }

    /// Whether the team asked for ping-pong warnings (off unless explicitly enabled).
    pub fn ping_pong_watchdog_enabled(&self, team_id: &str) -> bool {
        self.guardrails_for(team_id).ping_pong_watchdog == Some(true)
    }

    /// Evaluates rework cycles for a requirement against `guardrails.max_rework_cycles`.
    pub fn check_rework_cycles(
        &self,
        team_id: &str,
        req_key: &str,
        rework_cycles: u32,
    ) -> Option<TeamGuardrailTriggeredPayload> {
        let entry_arc = self.teams.get(team_id)?;
        let mut entry = entry_arc.write().ok()?;
        let limit = entry.guardrails.max_rework_cycles.filter(|&v| v > 0)?;
        if rework_cycles <= limit {
            return None;
        }
        let dedup_key = format!("rework:{req_key}:{rework_cycles}");
        if !entry.emitted_alerts.insert(dedup_key) {
            return None;
        }
        Some(TeamGuardrailTriggeredPayload {
            id: format!("guard-{}", generate_id()),
            team_id: team_id.to_owned(),
            slot_id: None,
            metric: TeamGuardrailMetric::ReworkCycles,
            level: TeamGuardrailLevel::Tripped,
            current: u64::from(rework_cycles),
            limit: u64::from(limit),
            paused: false,
            source: TeamGuardrailSource::Backend,
            created_at: now_ms(),
        })
    }

    /// Records or replaces an engine-level onboarding barrier for a team.
    pub fn set_onboarding_barrier(&self, state: TeamOnboardingBarrierState) {
        if let Some(entry_arc) = self.teams.get(&state.team_id)
            && let Ok(mut entry) = entry_arc.write()
        {
            entry.onboarding_barrier = Some(state);
        }
    }

    /// Marks an expert slot as finished onboarding; transitions barrier to `Ready` when all finish.
    pub fn mark_onboarding_slot_completed(&self, team_id: &str, slot_id: &str) -> Option<TeamOnboardingBarrierState> {
        let entry_arc = self.teams.get(team_id)?;
        let mut entry = entry_arc.write().ok()?;
        let barrier = entry.onboarding_barrier.as_mut()?;
        if barrier.status != TeamOnboardingBarrierStatus::Waiting {
            return None;
        }
        let before = barrier.waiting_slots.len();
        barrier.waiting_slots.retain(|s| s != slot_id);
        if barrier.waiting_slots.len() == before {
            return None;
        }
        if !barrier.completed_slots.iter().any(|s| s == slot_id) {
            barrier.completed_slots.push(slot_id.to_owned());
        }
        if barrier.waiting_slots.is_empty() {
            barrier.status = TeamOnboardingBarrierStatus::Ready;
        }
        Some(barrier.clone())
    }

    /// Releases the onboarding barrier early so the dispatcher can proceed immediately.
    pub fn release_onboarding_barrier(&self, team_id: &str) -> Option<TeamOnboardingBarrierState> {
        let entry_arc = self.teams.get(team_id)?;
        let mut entry = entry_arc.write().ok()?;
        let barrier = entry.onboarding_barrier.as_mut()?;
        barrier.status = TeamOnboardingBarrierStatus::Released;
        barrier.waiting_slots.clear();
        Some(barrier.clone())
    }

    /// Returns the current onboarding barrier state, if any.
    pub fn onboarding_barrier(&self, team_id: &str) -> Option<TeamOnboardingBarrierState> {
        self.teams
            .get(team_id)
            .and_then(|e| e.read().ok().and_then(|g| g.onboarding_barrier.clone()))
    }
}

impl ConversationToolGuard for TeamGovernanceRegistry {
    fn check_tool_call(
        &self,
        conversation_id: &str,
        workspace: &str,
        tool_name: &str,
        input: &Value,
    ) -> ToolGuardDecision {
        let Some((team_id, slot_id)) = self.lookup_conversation(conversation_id) else {
            return ToolGuardDecision::Allow;
        };
        if let Some(decision) = self.night_check(&team_id, &slot_id, workspace, tool_name, input) {
            return decision;
        }
        let Some(raw_target_path) = extract_write_target_path(tool_name, input) else {
            return ToolGuardDecision::Allow;
        };
        let Some(entry_arc) = self.teams.get(&team_id) else {
            return ToolGuardDecision::Allow;
        };

        let (violation, blocked, broadcaster, user_id) = {
            let Ok(mut entry) = entry_arc.write() else {
                return ToolGuardDecision::Allow;
            };
            // The task check holds whatever the write scope says: it belongs to the task flow.
            let outcome = match task_write_violation(&entry, workspace, &slot_id, &raw_target_path) {
                Some(violation) => Err(violation),
                None => {
                    if entry.guardrails.enforce_write_scope == Some(false) {
                        return ToolGuardDecision::Allow;
                    }
                    let Some(agent) = entry.agents.iter().find(|a| a.slot_id == slot_id) else {
                        return ToolGuardDecision::Allow;
                    };
                    let Some(policy) = agent.write_policy.as_ref() else {
                        return ToolGuardDecision::Allow;
                    };
                    let effective_ws = if entry.workspace.trim().is_empty() {
                        workspace
                    } else {
                        &entry.workspace
                    };
                    evaluate_write_policy(
                        effective_ws,
                        &raw_target_path,
                        &slot_id,
                        policy,
                        &entry.agents,
                        &entry.shared_grants,
                        tool_name,
                        input,
                    )
                }
            };
            match outcome {
                Ok(None) => return ToolGuardDecision::Allow,
                Ok(Some(notice)) => {
                    if !entry.cross_owner_notices.insert((slot_id.clone(), notice.path.clone())) {
                        return ToolGuardDecision::Allow;
                    }
                    (notice, false, entry.broadcaster.clone(), entry.user_id.clone())
                }
                Err(v) => (v, true, entry.broadcaster.clone(), entry.user_id.clone()),
            }
        };

        let payload = TeamPolicyViolationPayload {
            id: format!("vio-{}", generate_id()),
            team_id: team_id.clone(),
            slot_id: slot_id.clone(),
            path: violation.path.clone(),
            tool: tool_name.to_owned(),
            reason: violation.reason,
            actual_owner: violation.actual_owner.clone(),
            allowed: !blocked,
            created_at: now_ms(),
        };

        if blocked {
            warn!(
                team_id = %team_id,
                slot_id = %slot_id,
                tool = tool_name,
                reason = ?violation.reason,
                "TeamWriteGuard rejected out-of-scope write"
            );
        } else {
            info!(
                team_id = %team_id,
                slot_id = %slot_id,
                tool = tool_name,
                "TeamWriteGuard let an expert change another expert's file"
            );
        }

        if let Some(bc) = broadcaster
            && let Ok(mut value) = serde_json::to_value(&payload)
        {
            value["user_id"] = Value::String(user_id);
            bc.broadcast(WebSocketMessage::new(TEAM_POLICY_VIOLATION_EVENT, value));
        }

        if blocked {
            ToolGuardDecision::Deny(format_violation_message(&violation))
        } else {
            ToolGuardDecision::Allow
        }
    }
}

fn evaluate_threshold(current: u64, limit: u64) -> Option<TeamGuardrailLevel> {
    if limit == 0 {
        return None;
    }
    if current >= limit {
        Some(TeamGuardrailLevel::Tripped)
    } else if current.saturating_mul(WARNING_RATIO_DEN) >= limit.saturating_mul(WARNING_RATIO_NUM) {
        Some(TeamGuardrailLevel::Warning)
    } else {
        None
    }
}

fn is_read_only_poll_tool(tool_name: &str) -> bool {
    matches!(
        tool_name,
        "team_read_messages"
            | "team_task_list"
            | "team_members"
            | "mcp__aionui_team__team_read_messages"
            | "mcp__aionui_team__team_task_list"
    ) || tool_name.ends_with("__team_read_messages")
        || tool_name.ends_with("__team_task_list")
}

/// Extracts the target file path for file-mutating built-in / MCP tools.
/// The absolute folders a member's policy lets it write to outside the workspace, without the
/// glob part: the knowledge and team folders of a team in a separate worktree.
fn absolute_auxiliary_roots(policy: Option<&TeamMemberWritePolicy>) -> Vec<String> {
    let paths: &[String] = match policy {
        Some(
            TeamMemberWritePolicy::Readonly {
                auxiliary_writable_paths,
            }
            | TeamMemberWritePolicy::Scoped {
                auxiliary_writable_paths,
                ..
            },
        ) => auxiliary_writable_paths,
        _ => &[],
    };
    paths
        .iter()
        .filter(|path| is_absolute_path(path))
        .map(|path| {
            path.split('*')
                .next()
                .unwrap_or(path)
                .trim_end_matches(['/', '\\'])
                .to_owned()
        })
        .filter(|path| !path.is_empty())
        .collect()
}

pub fn extract_write_target_path(tool_name: &str, input: &Value) -> Option<String> {
    let lower = tool_name.to_ascii_lowercase();
    let is_write = matches!(
        lower.as_str(),
        "write" | "edit" | "write_file" | "edit_file" | "apply_patch" | "delete_file" | "delete" | "create_file"
    );
    if !is_write {
        return None;
    }
    for key in ["file_path", "path", "target_file", "filename"] {
        if let Some(val) = input.get(key).and_then(Value::as_str) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

/// Normalizes a workspace-relative or absolute file path into forward-slash
/// workspace-relative form. Returns `None` if the path escapes outside `workspace`.
pub fn normalize_workspace_rel_path(workspace: &str, raw_path: &str) -> Option<String> {
    let trimmed = raw_path.trim().replace('\\', "/");
    if trimmed.is_empty() {
        return None;
    }
    let clean_ws = workspace.trim().trim_start_matches(r"\\?\").replace('\\', "/");
    let clean_ws = clean_ws.trim_end_matches('/');

    let clean_raw = trimmed.trim_start_matches("//?/").trim_start_matches("./");
    let relative_candidate = if !clean_ws.is_empty() && is_path_prefixed(clean_raw, clean_ws) {
        clean_raw[clean_ws.len()..].trim_start_matches('/')
    } else if trimmed.starts_with('/') || Path::new(&trimmed).is_absolute() || is_windows_drive_path(&trimmed) {
        // Absolute, UNC, or rooted path outside this workspace.
        return None;
    } else {
        clean_raw
    };

    let mut stack: Vec<&str> = Vec::new();
    for seg in relative_candidate.split('/') {
        match seg {
            "" | "." => continue,
            ".." => {
                stack.pop()?;
            }
            part => stack.push(part),
        }
    }
    if stack.is_empty() {
        return None;
    }
    Some(stack.join("/"))
}

fn is_windows_drive_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn is_path_prefixed(path: &str, prefix: &str) -> bool {
    let matches_prefix = if cfg!(windows) || is_windows_drive_path(prefix) {
        path.len() >= prefix.len() && path[..prefix.len()].eq_ignore_ascii_case(prefix)
    } else {
        path.starts_with(prefix)
    };
    if !matches_prefix {
        return false;
    }
    path.len() == prefix.len() || path.as_bytes().get(prefix.len()) == Some(&b'/')
}

/// Matches a normalized workspace-relative path against an `.woody/experts.json`
/// entry (`dir/`, `src/alarm_*.c`, or exact file path), matching frontend `governance.ts`.
pub fn match_expert_path_pattern(rel_path: &str, pattern: &str) -> bool {
    let norm_path = rel_path.trim().replace('\\', "/");
    let norm_path = norm_path.trim_start_matches("./").trim_end_matches('/');
    let norm_pat = pattern.trim().replace('\\', "/");
    let norm_pat = norm_pat.trim_start_matches("./");
    if norm_path.is_empty() || norm_pat.is_empty() {
        return false;
    }
    if let Some(dir_prefix) = norm_pat.strip_suffix('/') {
        return norm_path == dir_prefix || norm_path.starts_with(norm_pat);
    }
    if norm_pat.contains('*') {
        return single_segment_glob_match(norm_pat, norm_path);
    }
    norm_path == norm_pat
}

fn single_segment_glob_match(pattern: &str, text: &str) -> bool {
    let pat_segs: Vec<&str> = pattern.split('/').collect();
    let txt_segs: Vec<&str> = text.split('/').collect();
    if pat_segs.len() != txt_segs.len() {
        return false;
    }
    pat_segs
        .into_iter()
        .zip(txt_segs)
        .all(|(p, t)| wildcard_match_segment(p, t))
}

fn wildcard_match_segment(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }
    let mut remainder = text;
    for (idx, part) in parts.iter().enumerate() {
        if idx == 0 {
            let Some(rest) = remainder.strip_prefix(part) else {
                return false;
            };
            remainder = rest;
        } else if idx == parts.len() - 1 {
            return remainder.ends_with(part);
        } else if !part.is_empty() {
            let Some(pos) = remainder.find(part) else {
                return false;
            };
            remainder = &remainder[pos + part.len()..];
        }
    }
    true
}

/// The `Scoped` member that owns `rel_path` by the ownership rule the members are given: the
/// longest matching entry wins, and a tie goes to the member listed first.
fn file_owner<'a>(rel_path: &str, members: &'a [TeamAgent]) -> Option<&'a TeamAgent> {
    let mut best: Option<(&TeamAgent, usize)> = None;
    for member in members {
        let Some(TeamMemberWritePolicy::Scoped { writable_paths, .. }) = member.write_policy.as_ref() else {
            continue;
        };
        for pattern in writable_paths {
            let length = pattern.trim().len();
            if match_expert_path_pattern(rel_path, pattern) && best.is_none_or(|(_, longest)| length > longest) {
                best = Some((member, length));
            }
        }
    }
    best.map(|(member, _)| member)
}

/// Finds the owning `Scoped` team member for `rel_path`, if any.
pub fn resolve_file_owner(rel_path: &str, members: &[TeamAgent]) -> Option<TeamPolicyViolationOwner> {
    file_owner(rel_path, members).map(|member| TeamPolicyViolationOwner {
        expert_id: None,
        slot_id: Some(member.slot_id.clone()),
        name: member.name.clone(),
    })
}

/// A write target in both forms a policy pattern can name: workspace-relative (`None` when the
/// path lies outside the workspace) and absolute.
struct WriteTarget {
    relative: Option<String>,
    absolute: Option<String>,
}

impl WriteTarget {
    fn new(workspace: &str, raw_path: &str) -> Self {
        Self {
            relative: normalize_workspace_rel_path(workspace, raw_path),
            absolute: normalize_absolute_path(workspace, raw_path),
        }
    }

    /// Matches one policy pattern. Workspace-relative patterns (`src/alarm/`) match the relative
    /// path. Absolute patterns match the absolute path: they name folders that can sit outside a
    /// separate (worktree) workspace, such as the knowledge folder and the team files folder.
    fn matches(&self, pattern: &str) -> bool {
        if !is_absolute_path(pattern) {
            return self
                .relative
                .as_deref()
                .is_some_and(|rel| match_expert_path_pattern(rel, pattern));
        }
        let (Some(target), Some(normalized)) = (self.absolute.as_deref(), normalize_absolute_pattern(pattern)) else {
            return false;
        };
        if cfg!(windows) || is_windows_drive_path(&normalized) || normalized.starts_with("//") {
            match_expert_path_pattern(&target.to_lowercase(), &normalized.to_lowercase())
        } else {
            match_expert_path_pattern(target, &normalized)
        }
    }

    fn any(&self, patterns: &[String]) -> bool {
        patterns.iter().any(|pattern| self.matches(pattern))
    }

    fn display(&self, raw_path: &str) -> String {
        self.relative.clone().unwrap_or_else(|| raw_path.trim().to_owned())
    }
}

fn is_absolute_path(path: &str) -> bool {
    let path = path.trim().replace('\\', "/");
    path.starts_with('/') || is_windows_drive_path(&path)
}

/// Absolute, forward-slash form of `raw_path` with `.` and `..` resolved; a relative path is
/// taken from `workspace`. `None` when it climbs above its root or has no root to start from.
fn normalize_absolute_path(workspace: &str, raw_path: &str) -> Option<String> {
    let raw = raw_path.trim().replace('\\', "/");
    let raw = raw.trim_start_matches("//?/");
    if raw.is_empty() {
        return None;
    }
    let joined = if is_absolute_path(raw) {
        raw.to_owned()
    } else {
        let ws = workspace.trim().trim_start_matches(r"\\?\").replace('\\', "/");
        let ws = ws.trim_start_matches("//?/").trim_end_matches('/');
        if !is_absolute_path(ws) {
            return None;
        }
        format!("{ws}/{raw}")
    };
    let (root, rest) = if let Some(rest) = joined.strip_prefix("//") {
        ("//".to_owned(), rest)
    } else if is_windows_drive_path(&joined) {
        (format!("{}/", &joined[..2]), joined[2..].trim_start_matches('/'))
    } else {
        ("/".to_owned(), joined.trim_start_matches('/'))
    };
    let mut stack: Vec<&str> = Vec::new();
    for segment in rest.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                stack.pop()?;
            }
            part => stack.push(part),
        }
    }
    Some(format!("{root}{}", stack.join("/")))
}

/// [`normalize_absolute_path`] for a pattern, keeping the trailing `/` that marks a folder.
fn normalize_absolute_pattern(pattern: &str) -> Option<String> {
    let trimmed = pattern.trim().replace('\\', "/");
    let normalized = normalize_absolute_path("", &trimmed)?;
    Some(if trimmed.ends_with('/') && !normalized.ends_with('/') {
        format!("{normalized}/")
    } else {
        normalized
    })
}

/// Refuses a member's change to a project file that no open task covers: while every open task
/// the member owns is a read-only evaluation, or, with the requirement gate on, while it owns
/// none. The knowledge folder, the member's auxiliary paths and files outside the workspace stay
/// writable, and the lead is never limited here (it makes small glue edits without tasks).
fn task_write_violation(
    entry: &TeamGovernanceEntry,
    member_workspace: &str,
    slot_id: &str,
    raw_path: &str,
) -> Option<WriteViolation> {
    let open_tasks = entry.open_tasks.as_ref()?;
    let agent = entry.agents.iter().find(|a| a.slot_id == slot_id)?;
    if agent.role == TeammateRole::Lead {
        return None;
    }
    let owned: Vec<&OpenTask> = open_tasks
        .values()
        .filter(|task| task.owner == agent.slot_id || task.owner == agent.name)
        .collect();
    let gated = entry.guardrails.require_requirement_confirmation == Some(true);
    let reason = if !owned.is_empty() && owned.iter().all(|task| task.evaluation) {
        TeamPolicyViolationReason::EvaluationOnly
    } else if gated && !owned.iter().any(|task| !task.evaluation && task.requirement) {
        // With the gate on, a change belongs to a confirmed requirement: a task without a
        // number is a question or an onboarding step, not a change.
        TeamPolicyViolationReason::TaskRequired
    } else {
        return None;
    };
    let auxiliary: &[String] = match agent.write_policy.as_ref() {
        Some(
            TeamMemberWritePolicy::Readonly {
                auxiliary_writable_paths,
            }
            | TeamMemberWritePolicy::Scoped {
                auxiliary_writable_paths,
                ..
            },
        ) => auxiliary_writable_paths,
        _ => &[],
    };
    // The member's own workspace first: a separate worktree may sit inside the team's folder.
    let targets: Vec<WriteTarget> = [member_workspace, entry.workspace.as_str()]
        .into_iter()
        .filter(|ws| !ws.trim().is_empty())
        .map(|ws| WriteTarget::new(ws, raw_path))
        .collect();
    if targets.iter().any(|target| target.any(auxiliary)) {
        return None;
    }
    let relative = targets.into_iter().find_map(|target| target.relative)?;
    if relative == KNOWLEDGE_DIR || relative.starts_with(&format!("{KNOWLEDGE_DIR}/")) {
        return None;
    }
    Some(WriteViolation {
        path: relative,
        reason,
        actual_owner: None,
    })
}

/// Evaluates whether `slot_id` is allowed to write `raw_path` under `policy` and active grants.
///
/// The guard stops a read-only role (dispatcher, verifier) changing project files. An expert may
/// change any project file: one another expert owns goes through as `Ok(Some(notice))`, so the
/// change is recorded and the owner can hear of it (experts fix small things on the way). The
/// member's auxiliary paths (the knowledge folder and the team files folder) are always
/// writable, also outside a separate workspace. A grant lets a member write one more path; while
/// it is held, members other than the grantee and the path's owner cannot write that path.
/// Generated marker regions and paths outside the workspace are always refused.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_write_policy(
    workspace: &str,
    raw_path: &str,
    slot_id: &str,
    policy: &TeamMemberWritePolicy,
    members: &[TeamAgent],
    shared_grants: &HashMap<String, SharedWriteGrant>,
    tool_name: &str,
    input: &Value,
) -> Result<Option<WriteViolation>, WriteViolation> {
    let (writable_paths, auxiliary_writable_paths, protected_markers): (&[String], &[String], &[TeamProtectedRegion]) =
        match policy {
            TeamMemberWritePolicy::Unrestricted => return Ok(None),
            TeamMemberWritePolicy::Readonly {
                auxiliary_writable_paths,
            } => (&[], auxiliary_writable_paths, &[]),
            TeamMemberWritePolicy::Scoped {
                writable_paths,
                auxiliary_writable_paths,
                protected_markers,
            } => (writable_paths, auxiliary_writable_paths, protected_markers),
        };
    let target = WriteTarget::new(workspace, raw_path);
    let check_markers = |path: &str| -> Result<(), WriteViolation> {
        if violates_protected_markers(&target, tool_name, input, protected_markers) {
            return Err(WriteViolation {
                path: path.to_owned(),
                reason: TeamPolicyViolationReason::ProtectedRegion,
                actual_owner: None,
            });
        }
        Ok(())
    };

    if target.any(auxiliary_writable_paths) {
        return check_markers(&target.display(raw_path)).map(|()| None);
    }

    let Some(rel_path) = target.relative.clone() else {
        return Err(WriteViolation {
            path: raw_path.trim().to_owned(),
            reason: TeamPolicyViolationReason::OutOfScope,
            actual_owner: None,
        });
    };

    // The owner always may write its own files; a grant to someone else never locks it out.
    let owner = file_owner(&rel_path, members);
    let owned = match owner {
        Some(member) => member.slot_id == slot_id,
        None => target.any(writable_paths),
    };
    if !owned
        && let Some(grant) = shared_grants.get(&rel_path)
        && grant.slot_id != slot_id
    {
        let holder_name = members
            .iter()
            .find(|m| m.slot_id == grant.slot_id)
            .map(|m| m.name.clone())
            .unwrap_or_else(|| grant.slot_id.clone());
        return Err(WriteViolation {
            path: rel_path,
            reason: TeamPolicyViolationReason::SharedLocked,
            actual_owner: Some(TeamPolicyViolationOwner {
                expert_id: None,
                slot_id: Some(grant.slot_id.clone()),
                name: holder_name,
            }),
        });
    }
    if shared_grants
        .values()
        .any(|g| g.slot_id == slot_id && match_expert_path_pattern(&rel_path, &g.path))
    {
        return Ok(None);
    }

    match policy {
        TeamMemberWritePolicy::Unrestricted => Ok(None),
        TeamMemberWritePolicy::Readonly { .. } => Err(WriteViolation {
            actual_owner: resolve_file_owner(&rel_path, members),
            path: rel_path,
            reason: TeamPolicyViolationReason::ReadonlyRole,
        }),
        TeamMemberWritePolicy::Scoped { .. } => {
            check_markers(&rel_path)?;
            if !owned && owner.is_some() {
                return Ok(Some(WriteViolation {
                    actual_owner: resolve_file_owner(&rel_path, members),
                    path: rel_path,
                    reason: TeamPolicyViolationReason::OutOfScope,
                }));
            }
            Ok(None)
        }
    }
}

fn violates_protected_markers(
    target: &WriteTarget,
    tool_name: &str,
    input: &Value,
    markers: &[TeamProtectedRegion],
) -> bool {
    let matching: Vec<&TeamProtectedRegion> = markers.iter().filter(|m| target.matches(&m.path)).collect();
    if matching.is_empty() {
        return false;
    }

    let Some(abs_path) = target.absolute.as_deref() else {
        return false;
    };
    let Ok(existing) = std::fs::read_to_string(abs_path) else {
        return false;
    };

    let lower = tool_name.to_ascii_lowercase();
    for region in matching {
        let Some(start_idx) = existing.find(&region.start) else {
            continue;
        };
        let after_start = start_idx + region.start.len();
        let Some(end_rel) = existing[after_start..].find(&region.end) else {
            continue;
        };
        let end_idx = after_start + end_rel + region.end.len();
        let protected_slice = &existing[start_idx..end_idx];

        if lower == "edit" || lower == "edit_file" {
            let old_string = input.get("old_string").and_then(Value::as_str).unwrap_or("");
            if old_string.is_empty() {
                continue;
            }
            if old_string.contains(&region.start) || old_string.contains(&region.end) {
                return true;
            }
            for (match_pos, _) in existing.match_indices(old_string) {
                let match_end = match_pos + old_string.len();
                if match_pos < end_idx && match_end > start_idx {
                    return true;
                }
            }
        } else if lower == "write" || lower == "write_file" {
            let new_content = input.get("content").and_then(Value::as_str).unwrap_or("");
            if !new_content.contains(protected_slice) {
                return true;
            }
        } else if lower == "delete_file" || lower == "delete" {
            return true;
        }
    }
    false
}

fn format_violation_message(violation: &WriteViolation) -> String {
    match violation.reason {
        TeamPolicyViolationReason::EvaluationOnly => format!(
            "TEAM_WRITE_EVALUATION_ONLY: your open tasks are read-only evaluations, so you cannot change '{}'. Finish the evaluation and report it with team_submit_handoff; the team lead creates an implementation task for the change.",
            violation.path
        ),
        TeamPolicyViolationReason::TaskRequired => format!(
            "TEAM_WRITE_TASK_REQUIRED: none of your open tasks is a change for a confirmed requirement, so you cannot change '{}'. Code changes need a task whose subject carries the requirement number, such as [R3]: tell the team lead what should change and wait for that task.",
            violation.path
        ),
        TeamPolicyViolationReason::ReadonlyRole => format!(
            "TEAM_WRITE_READONLY_ROLE: your role is read-only and cannot modify '{}'. Coordinate changes through the team lead or owning module expert.",
            violation.path
        ),
        TeamPolicyViolationReason::ProtectedRegion => format!(
            "TEAM_WRITE_PROTECTED_REGION: '{}' contains a generated marker section that cannot be modified manually. Only edit outside the generated markers.",
            violation.path
        ),
        TeamPolicyViolationReason::SharedLocked => {
            let holder = violation
                .actual_owner
                .as_ref()
                .map(|o| o.name.as_str())
                .unwrap_or("another member");
            format!(
                "TEAM_WRITE_SHARED_LOCKED: '{}' is currently write-locked by '{}'. Wait until their task completes or ask the team lead to coordinate.",
                violation.path, holder
            )
        }
        TeamPolicyViolationReason::OutOfScope => match violation.actual_owner.as_ref() {
            Some(owner) => format!(
                "TEAM_WRITE_OUT_OF_SCOPE: '{}' belongs to '{}' and is outside your write scope. Do not modify it directly; report the needed change to the team lead.",
                violation.path, owner.name
            ),
            None => format!(
                "TEAM_WRITE_OUT_OF_SCOPE: '{}' is outside your write scope. Ask the team lead to coordinate or grant temporary write access.",
                violation.path
            ),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::TeammateRole;
    use serde_json::json;
    use tempfile::tempdir;

    struct CaptureBroadcaster {
        events: std::sync::Mutex<Vec<WebSocketMessage<Value>>>,
    }

    impl CaptureBroadcaster {
        fn new() -> Self {
            Self {
                events: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn events(&self) -> Vec<WebSocketMessage<Value>> {
            self.events.lock().unwrap().clone()
        }
    }

    impl EventBroadcaster for CaptureBroadcaster {
        fn broadcast(&self, event: WebSocketMessage<Value>) {
            self.events.lock().unwrap().push(event);
        }
    }

    fn make_agent(
        slot_id: &str,
        name: &str,
        role: TeammateRole,
        conv_id: &str,
        policy: TeamMemberWritePolicy,
    ) -> TeamAgent {
        TeamAgent {
            slot_id: slot_id.into(),
            name: name.into(),
            role,
            conversation_id: conv_id.into(),
            backend: "aionrs".into(),
            model: "default".into(),
            assistant_id: None,
            status: None,
            conversation_type: None,
            cli_path: None,
            write_policy: Some(policy),
        }
    }

    #[test]
    fn path_matching_and_escape_rejection() {
        assert_eq!(
            normalize_workspace_rel_path("/ws/meter", "/ws/meter/src/alarm/a.c").as_deref(),
            Some("src/alarm/a.c")
        );
        assert_eq!(
            normalize_workspace_rel_path("/ws/meter", "src\\alarm\\a.c").as_deref(),
            Some("src/alarm/a.c")
        );
        assert!(normalize_workspace_rel_path("/ws/meter", "../outside.c").is_none());
        assert!(normalize_workspace_rel_path("/ws/meter", "/other/file.c").is_none());

        assert!(match_expert_path_pattern("src/alarm/a.c", "src/alarm/"));
        assert!(match_expert_path_pattern("src/alarm_mgr.c", "src/alarm_*.c"));
        assert!(!match_expert_path_pattern("src/sub/alarm_mgr.c", "src/alarm_*.c"));
    }

    #[test]
    fn write_guard_blocks_out_of_scope_emits_event_and_unblocks_after_grant() {
        let dir = tempdir().unwrap();
        let ws = dir.path().to_string_lossy().into_owned();
        let bc = Arc::new(CaptureBroadcaster::new());

        let lead = make_agent(
            "slot-lead",
            "Dispatcher",
            TeammateRole::Lead,
            "conv-lead",
            TeamMemberWritePolicy::Readonly {
                auxiliary_writable_paths: vec![".woody/business.md".into()],
            },
        );
        let alarm = make_agent(
            "slot-alarm",
            "Alarm Expert",
            TeammateRole::Teammate,
            "conv-alarm",
            TeamMemberWritePolicy::Scoped {
                writable_paths: vec!["src/alarm/".into()],
                auxiliary_writable_paths: vec![".woody/features/alarm.md".into()],
                protected_markers: vec![],
            },
        );
        let display = make_agent(
            "slot-display",
            "Display Expert",
            TeammateRole::Teammate,
            "conv-display",
            TeamMemberWritePolicy::Scoped {
                writable_paths: vec!["src/display/".into()],
                auxiliary_writable_paths: vec![],
                protected_markers: vec![],
            },
        );

        let reg = TeamGovernanceRegistry::new();
        reg.sync_team(
            "team-1",
            "user-1",
            &ws,
            Some(TeamGuardrails {
                enforce_write_scope: Some(true),
                ..Default::default()
            }),
            &[lead, alarm, display],
            Some(bc.clone()),
        );

        // Lead cannot write source files, can write .woody/business.md.
        let lead_denied = reg.check_tool_call(
            "conv-lead",
            &ws,
            "Write",
            &json!({ "file_path": "src/alarm/a.c", "content": "x" }),
        );
        assert!(matches!(lead_denied, ToolGuardDecision::Deny(msg) if msg.contains("TEAM_WRITE_READONLY_ROLE")));
        assert_eq!(
            reg.check_tool_call(
                "conv-lead",
                &ws,
                "Write",
                &json!({ "file_path": ".woody/business.md", "content": "ok" })
            ),
            ToolGuardDecision::Allow
        );

        // Alarm expert fixing something in Display's file goes through and is recorded once per
        // turn, naming Display Expert.
        let cross_owner = json!({ "file_path": "src/display/lcd.c", "old_string": "a", "new_string": "b" });
        assert_eq!(
            reg.check_tool_call("conv-alarm", &ws, "Edit", &cross_owner),
            ToolGuardDecision::Allow
        );
        assert_eq!(
            reg.check_tool_call("conv-alarm", &ws, "Edit", &cross_owner),
            ToolGuardDecision::Allow
        );

        let events = bc.events();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data["allowed"], false);
        assert_eq!(events[1].name, TEAM_POLICY_VIOLATION_EVENT);
        assert_eq!(events[1].data["user_id"], "user-1");
        assert_eq!(events[1].data["actual_owner"]["name"], "Display Expert");
        assert_eq!(events[1].data["allowed"], true);

        // The next turn records it again.
        reg.finish_slot_turn("team-1", "slot-alarm");
        reg.check_tool_call("conv-alarm", &ws, "Edit", &cross_owner);
        assert_eq!(bc.events().len(), 3);

        // A file no expert owns is open to experts; the dispatcher decides who changes it.
        assert_eq!(
            reg.check_tool_call(
                "conv-display",
                &ws,
                "Edit",
                &json!({ "file_path": "src/shared_table.c" })
            ),
            ToolGuardDecision::Allow
        );

        // While one expert holds a grant on it, the others wait.
        reg.grant_shared_write(
            "team-1",
            "slot-alarm",
            &["src/shared_table.c".into()],
            Some("tk-1".into()),
        )
        .unwrap();
        assert_eq!(
            reg.check_tool_call("conv-alarm", &ws, "Edit", &json!({ "file_path": "src/shared_table.c" })),
            ToolGuardDecision::Allow
        );
        let locked = reg.check_tool_call(
            "conv-display",
            &ws,
            "Edit",
            &json!({ "file_path": "src/shared_table.c" }),
        );
        assert!(matches!(locked, ToolGuardDecision::Deny(msg) if msg.contains("TEAM_WRITE_SHARED_LOCKED")));

        // Releasing task grants removes the lock.
        reg.release_grants_for_task("team-1", "tk-1");
        assert_eq!(
            reg.check_tool_call(
                "conv-display",
                &ws,
                "Edit",
                &json!({ "file_path": "src/shared_table.c" })
            ),
            ToolGuardDecision::Allow
        );
    }

    fn expert_team(ws: &str, knowledge: &str, team_folder: &str) -> TeamGovernanceRegistry {
        let knowledge_dir = format!("{knowledge}/");
        let lead = make_agent(
            "slot-lead",
            "Dispatcher",
            TeammateRole::Lead,
            "conv-lead",
            TeamMemberWritePolicy::Readonly {
                auxiliary_writable_paths: vec![knowledge_dir.clone(), team_folder.into()],
            },
        );
        let expert = |slot: &str, name: &str, conv: &str, paths: &str| {
            make_agent(
                slot,
                name,
                TeammateRole::Teammate,
                conv,
                TeamMemberWritePolicy::Scoped {
                    writable_paths: vec![paths.into()],
                    auxiliary_writable_paths: vec![knowledge_dir.clone(), team_folder.into()],
                    protected_markers: vec![TeamProtectedRegion {
                        path: format!("{knowledge}/features/*.md"),
                        start: "<!-- woody:generated:start -->".into(),
                        end: "<!-- woody:generated:end -->".into(),
                    }],
                },
            )
        };
        let reg = TeamGovernanceRegistry::new();
        reg.sync_team(
            "team-1",
            "u1",
            ws,
            Some(TeamGuardrails {
                enforce_write_scope: Some(true),
                ..Default::default()
            }),
            &[
                lead,
                expert("slot-alarm", "Alarm Expert", "conv-alarm", "src/alarm/"),
                expert("slot-display", "Display Expert", "conv-display", "src/display/"),
            ],
            None,
        );
        reg
    }

    #[test]
    fn experts_update_other_cards_and_business_md_but_not_generated_blocks() {
        let dir = tempdir().unwrap();
        let ws = dir.path().to_string_lossy().into_owned();
        let features = dir.path().join(".woody").join("features");
        std::fs::create_dir_all(&features).unwrap();
        std::fs::write(
            features.join("display.md"),
            "# Display\n<!-- woody:generated:start -->\nAUTO\n<!-- woody:generated:end -->\nthreshold 5\n",
        )
        .unwrap();
        let team_folder = format!("{}/.woody/Chats/2026-12-01_team/", ws.replace('\\', "/"));
        let reg = expert_team(&ws, ".woody", &team_folder);

        let edit = |conv: &str, path: &str, old: &str| {
            reg.check_tool_call(
                conv,
                &ws,
                "Edit",
                &json!({ "file_path": path, "old_string": old, "new_string": "x" }),
            )
        };
        // The fc4aca2 rule: an expert fixes old values in other experts' cards and business.md.
        assert_eq!(
            edit("conv-alarm", ".woody/features/display.md", "threshold 5"),
            ToolGuardDecision::Allow
        );
        assert_eq!(edit("conv-alarm", ".woody/business.md", "a"), ToolGuardDecision::Allow);
        assert!(matches!(
            edit("conv-alarm", ".woody/features/display.md", "AUTO"),
            ToolGuardDecision::Deny(msg) if msg.contains("TEAM_WRITE_PROTECTED_REGION")
        ));
        // The team files folder arrives as an absolute path, and a member may write it either way.
        let report = format!("{team_folder}work/report.md");
        assert_eq!(edit("conv-lead", &report, "a"), ToolGuardDecision::Allow);
        assert_eq!(
            edit("conv-display", ".woody/Chats/2026-12-01_team/output/r.md", "a"),
            ToolGuardDecision::Allow
        );
        // What the guard still stops: read-only roles changing project files.
        assert!(matches!(
            edit("conv-lead", "src/main.c", "a"),
            ToolGuardDecision::Deny(msg) if msg.contains("TEAM_WRITE_READONLY_ROLE")
        ));
    }

    #[test]
    fn night_duty_refuses_pushes_and_outside_writes_and_records_them() {
        let reg = expert_team(
            "E:/Proj-team",
            "E:/Proj/.woody",
            "E:/Proj/.woody/Chats/2026-12-09_team/",
        );
        let run =
            |conv: &str, cmd: &str| reg.check_tool_call(conv, "E:/Proj-team", "ExecCommand", &json!({ "cmd": cmd }));
        // By day the guard leaves shell commands alone.
        assert_eq!(run("conv-alarm", "git push"), ToolGuardDecision::Allow);

        let until = now_ms() + 3_600_000;
        let (duty, started) =
            reg.start_night_duty("team-1", until, Some("07:30".into()), Vec::new(), vec!["R1".into()]);
        assert!(started && duty.blockers.is_empty());
        assert!(matches!(
            run("conv-alarm", "git push origin team/x"),
            ToolGuardDecision::Deny(msg) if msg.starts_with("Night duty:") && msg.contains("git")
        ));
        assert_eq!(run("conv-alarm", "cmake --build build"), ToolGuardDecision::Allow);
        // The knowledge folder in the chosen folder stays writable through the member's policy.
        assert_eq!(
            run("conv-alarm", "echo x >> E:/Proj/.woody/notes.md"),
            ToolGuardDecision::Allow
        );
        let outside = reg.check_tool_call(
            "conv-alarm",
            "E:/Proj-team",
            "Write",
            &json!({ "file_path": "C:/Users/someone/a.txt", "content": "x" }),
        );
        assert!(matches!(outside, ToolGuardDecision::Deny(msg) if msg.contains("outside the workspace")));
        // Inside the workspace the usual write scope still decides.
        assert_eq!(
            reg.check_tool_call(
                "conv-alarm",
                "E:/Proj-team",
                "Write",
                &json!({ "file_path": "src/alarm/a.c", "content": "x" }),
            ),
            ToolGuardDecision::Allow
        );
        run("conv-alarm", "git push origin team/x");

        let blockers = reg.night_duty("team-1").unwrap().blockers;
        assert_eq!(blockers.len(), 2);
        assert_eq!(blockers[0].kind, TeamNightBlockerKind::Command);
        assert_eq!((blockers[0].slot_id.as_str(), blockers[0].count), ("slot-alarm", 2));
        assert_eq!(blockers[1].kind, TeamNightBlockerKind::Write);

        // Ended, the guard is back to its day rules and the record stays readable.
        let ended = reg.end_night_duty("team-1").unwrap();
        assert!(ended.ended_at.is_some());
        assert_eq!(run("conv-alarm", "git push"), ToolGuardDecision::Allow);
        assert_eq!(reg.night_duty("team-1").unwrap().blockers.len(), 2);
        assert!(reg.active_night_duty("team-1").is_none());
    }

    #[test]
    fn moving_the_end_of_a_running_night_keeps_its_blockers() {
        let reg = expert_team("E:/Proj-team", "E:/Proj/.woody", "E:/Proj/.woody/Chats/t/");
        let until = now_ms() + 3_600_000;
        reg.start_night_duty("team-1", until, None, Vec::new(), vec!["R1".into()]);
        reg.check_tool_call(
            "conv-alarm",
            "E:/Proj-team",
            "ExecCommand",
            &json!({ "cmd": "npm install x" }),
        );
        let (duty, started) =
            reg.start_night_duty("team-1", until + 60_000, Some("08:00".into()), Vec::new(), Vec::new());
        assert!(!started);
        assert_eq!(duty.until, until + 60_000);
        assert_eq!(duty.requirements, vec!["R1".to_owned()]);
        assert_eq!(duty.blockers.len(), 1);
        // Questions are saved only while the night runs.
        assert!(reg.save_night_question("team-1", "slot-lead", Vec::new()).is_some());
        reg.end_night_duty("team-1");
        assert!(reg.save_night_question("team-1", "slot-lead", Vec::new()).is_none());
    }

    #[test]
    fn separate_workspace_keeps_the_knowledge_and_team_folders_in_the_chosen_folder_writable() {
        // The team works in a worktree; the knowledge and team folders stay in the chosen folder.
        let reg = expert_team(
            "E:/Proj/.worktrees/team",
            "E:/Proj/.woody",
            "E:/Proj/.woody/Chats/2026-12-01_team/",
        );
        let write = |conv: &str, path: &str| {
            reg.check_tool_call(
                conv,
                "E:/Proj/.worktrees/team",
                "Write",
                &json!({ "file_path": path, "content": "x" }),
            )
        };
        // Windows paths come with either slash and any letter case.
        assert_eq!(
            write("conv-lead", r"e:\proj\.woody\business.md"),
            ToolGuardDecision::Allow
        );
        assert_eq!(
            write("conv-alarm", "E:/Proj/.woody/features/alarm.md"),
            ToolGuardDecision::Allow
        );
        assert_eq!(
            write("conv-display", r"E:\Proj\.woody\Chats\2026-12-01_team\work\notes.md"),
            ToolGuardDecision::Allow
        );
        assert_eq!(write("conv-alarm", "src/alarm/a.c"), ToolGuardDecision::Allow);
        // The chosen folder's own source is not the team's workspace, and `..` cannot climb out of
        // the knowledge folder.
        assert!(matches!(
            write("conv-alarm", "E:/Proj/src/alarm/a.c"),
            ToolGuardDecision::Deny(_)
        ));
        assert!(matches!(
            write("conv-alarm", "E:/Proj/.woody/../src/alarm/a.c"),
            ToolGuardDecision::Deny(_)
        ));
    }

    #[test]
    fn the_longest_ownership_entry_decides_who_may_write() {
        let dir = tempdir().unwrap();
        let ws = dir.path().to_string_lossy().into_owned();
        let core = make_agent(
            "slot-core",
            "Core Expert",
            TeammateRole::Teammate,
            "conv-core",
            TeamMemberWritePolicy::Scoped {
                writable_paths: vec!["src/".into()],
                auxiliary_writable_paths: vec!["src/task_table.c".into()],
                protected_markers: vec![],
            },
        );
        let display = make_agent(
            "slot-display",
            "Display Expert",
            TeammateRole::Teammate,
            "conv-display",
            TeamMemberWritePolicy::Scoped {
                writable_paths: vec!["src/display/".into()],
                auxiliary_writable_paths: vec!["src/task_table.c".into()],
                protected_markers: vec![],
            },
        );
        let reg = TeamGovernanceRegistry::new();
        reg.sync_team(
            "team-1",
            "u1",
            &ws,
            Some(TeamGuardrails {
                enforce_write_scope: Some(true),
                ..Default::default()
            }),
            &[core, display],
            None,
        );
        let write = |conv: &str, path: &str| {
            reg.check_tool_call(conv, &ws, "Write", &json!({ "file_path": path, "content": "x" }))
        };
        // `src/display/` is longer than `src/`, so the display expert owns its folder: the core
        // expert's change there is a change to another expert's file.
        let agents = reg.teams.get("team-1").unwrap().read().unwrap().agents.clone();
        let owner_of = |slot: &str, path: &str| {
            let policy = agents
                .iter()
                .find(|a| a.slot_id == slot)
                .and_then(|a| a.write_policy.clone())
                .unwrap();
            evaluate_write_policy(&ws, path, slot, &policy, &agents, &HashMap::new(), "Write", &json!({}))
                .unwrap()
                .and_then(|notice| notice.actual_owner)
                .map(|owner| owner.name)
        };
        assert_eq!(
            owner_of("slot-core", "src/display/lcd.c").as_deref(),
            Some("Display Expert")
        );
        assert_eq!(owner_of("slot-display", "src/display/lcd.c"), None);
        assert_eq!(owner_of("slot-display", "src/main.c").as_deref(), Some("Core Expert"));
        assert_eq!(write("conv-core", "src/display/lcd.c"), ToolGuardDecision::Allow);
        // A shared file listed in experts.json stays open to every expert, even inside src/.
        assert_eq!(write("conv-display", "src/task_table.c"), ToolGuardDecision::Allow);
    }

    #[test]
    fn grant_without_task_lasts_one_turn_and_never_locks_out_the_owner() {
        let dir = tempdir().unwrap();
        let ws = dir.path().to_string_lossy().into_owned();
        let reg = expert_team(&ws, ".woody", ".woody/Chats/t/");
        let write = |conv: &str, path: &str| {
            reg.check_tool_call(conv, &ws, "Write", &json!({ "file_path": path, "content": "x" }))
        };

        // "Grant once" from the violation banner lets the read-only lead write one file; it carries
        // no task id.
        assert!(matches!(
            write("conv-lead", "src/display/lcd.c"),
            ToolGuardDecision::Deny(_)
        ));
        reg.grant_shared_write("team-1", "slot-lead", &["src/display/lcd.c".into()], None)
            .unwrap();
        assert_eq!(write("conv-lead", "src/display/lcd.c"), ToolGuardDecision::Allow);
        assert_eq!(
            write("conv-display", "src/display/lcd.c"),
            ToolGuardDecision::Allow,
            "the owner keeps its file"
        );
        assert!(matches!(
            write("conv-alarm", "src/display/lcd.c"),
            ToolGuardDecision::Deny(msg) if msg.contains("TEAM_WRITE_SHARED_LOCKED")
        ));

        // A task-bound grant outlives the turn; the untasked one ends with the grantee's turn.
        reg.grant_shared_write("team-1", "slot-lead", &["src/shared.h".into()], Some("tk-1".into()))
            .unwrap();
        reg.finish_slot_turn("team-1", "slot-display");
        assert_eq!(
            write("conv-lead", "src/display/lcd.c"),
            ToolGuardDecision::Allow,
            "another member's turn ends nothing"
        );
        reg.finish_slot_turn("team-1", "slot-lead");
        assert!(matches!(
            write("conv-lead", "src/display/lcd.c"),
            ToolGuardDecision::Deny(_)
        ));
        assert_eq!(write("conv-lead", "src/shared.h"), ToolGuardDecision::Allow);
    }

    #[test]
    fn protected_markers_block_edits_inside_generated_region_and_allow_outside() {
        let dir = tempdir().unwrap();
        let card_dir = dir.path().join(".woody").join("features");
        std::fs::create_dir_all(&card_dir).unwrap();
        let card_path = card_dir.join("alarm.md");
        std::fs::write(
            &card_path,
            "# Alarm\n<!-- woody:generated:start -->\nAUTO CONTENT\n<!-- woody:generated:end -->\n\n## Notes\nmanual note\n",
        )
        .unwrap();

        let ws = dir.path().to_string_lossy().into_owned();
        let alarm = make_agent(
            "slot-alarm",
            "Alarm Expert",
            TeammateRole::Teammate,
            "conv-alarm",
            TeamMemberWritePolicy::Scoped {
                writable_paths: vec!["src/alarm/".into()],
                auxiliary_writable_paths: vec![".woody/features/alarm.md".into()],
                protected_markers: vec![TeamProtectedRegion {
                    path: ".woody/features/alarm.md".into(),
                    start: "<!-- woody:generated:start -->".into(),
                    end: "<!-- woody:generated:end -->".into(),
                }],
            },
        );
        let reg = TeamGovernanceRegistry::new();
        reg.sync_team(
            "team-1",
            "u1",
            &ws,
            Some(TeamGuardrails {
                enforce_write_scope: Some(true),
                ..Default::default()
            }),
            &[alarm],
            None,
        );

        let inside = reg.check_tool_call(
            "conv-alarm",
            &ws,
            "Edit",
            &json!({ "file_path": ".woody/features/alarm.md", "old_string": "AUTO CONTENT", "new_string": "HACKED" }),
        );
        assert!(matches!(inside, ToolGuardDecision::Deny(msg) if msg.contains("TEAM_WRITE_PROTECTED_REGION")));

        let outside = reg.check_tool_call(
            "conv-alarm",
            &ws,
            "Edit",
            &json!({ "file_path": ".woody/features/alarm.md", "old_string": "manual note", "new_string": "updated note" }),
        );
        assert_eq!(outside, ToolGuardDecision::Allow);
    }

    #[test]
    fn finops_step_and_token_guardrails_trigger_at_80_and_100_percent() {
        let reg = TeamGovernanceRegistry::new();
        reg.sync_team(
            "team-1",
            "u1",
            "/ws",
            Some(TeamGuardrails {
                max_steps_per_turn: Some(5),
                token_budget: Some(1000),
                ..Default::default()
            }),
            &[],
            None,
        );
        reg.reset_turn_metrics("team-1", "slot-1", "turn-1");

        assert!(reg.record_tool_step("team-1", "slot-1", "Read").is_none());
        assert!(reg.record_tool_step("team-1", "slot-1", "Read").is_none());
        assert!(reg.record_tool_step("team-1", "slot-1", "Read").is_none());
        let warn = reg.record_tool_step("team-1", "slot-1", "Read").unwrap();
        assert_eq!(warn.level, TeamGuardrailLevel::Warning);
        assert!(!warn.paused);

        let trip = reg.record_tool_step("team-1", "slot-1", "Read").unwrap();
        assert_eq!(trip.level, TeamGuardrailLevel::Tripped);
        assert!(trip.paused);

        let tok_warn = reg.record_usage("team-1", "slot-1", 500, 300).unwrap();
        assert_eq!(tok_warn.metric, TeamGuardrailMetric::TokenBudget);
        assert_eq!(tok_warn.level, TeamGuardrailLevel::Warning);

        let tok_trip = reg.record_usage("team-1", "slot-1", 100, 150).unwrap();
        assert_eq!(tok_trip.level, TeamGuardrailLevel::Tripped);
        assert!(tok_trip.paused);
    }

    #[test]
    fn ping_pong_watchdog_is_off_unless_explicitly_enabled() {
        let reg = TeamGovernanceRegistry::new();
        assert!(!reg.ping_pong_watchdog_enabled("unknown-team"));

        reg.sync_team("team-1", "u1", "/ws", Some(TeamGuardrails::default()), &[], None);
        assert!(!reg.ping_pong_watchdog_enabled("team-1"));

        reg.update_guardrails(
            "team-1",
            TeamGuardrails {
                ping_pong_watchdog: Some(true),
                ..Default::default()
            },
        );
        assert!(reg.ping_pong_watchdog_enabled("team-1"));
    }

    /// A hand-picked member: no write policy, like a team led by the meter lead.
    fn plain_agent(slot_id: &str, name: &str, role: TeammateRole, conv_id: &str) -> TeamAgent {
        TeamAgent {
            write_policy: None,
            ..make_agent(slot_id, name, role, conv_id, TeamMemberWritePolicy::Unrestricted)
        }
    }

    fn task(id: &str, owner: &str, kind: Option<&str>, status: TaskStatus) -> TeamTask {
        TeamTask {
            id: id.into(),
            team_id: "team-1".into(),
            subject: format!("[R1] {id}"),
            description: None,
            status,
            owner: Some(owner.into()),
            blocked_by: vec![],
            blocks: vec![],
            metadata: kind.map(|kind| json!({ "kind": kind })),
            created_at: 0,
            updated_at: 0,
        }
    }

    fn gated_team(ws: &str, broadcaster: Option<Arc<dyn EventBroadcaster>>) -> TeamGovernanceRegistry {
        let reg = TeamGovernanceRegistry::new();
        reg.sync_team(
            "team-1",
            "u1",
            ws,
            Some(TeamGuardrails {
                require_requirement_confirmation: Some(true),
                ..Default::default()
            }),
            &[
                plain_agent("slot-lead", "Meter Lead", TeammateRole::Lead, "conv-lead"),
                plain_agent("slot-alarm", "Alarm Expert", TeammateRole::Teammate, "conv-alarm"),
            ],
            broadcaster,
        );
        reg
    }

    fn write(reg: &TeamGovernanceRegistry, conv: &str, ws: &str, path: &str) -> ToolGuardDecision {
        reg.check_tool_call(conv, ws, "Write", &json!({ "file_path": path, "content": "x" }))
    }

    #[test]
    fn a_member_whose_open_tasks_are_all_evaluations_cannot_change_project_files() {
        let dir = tempdir().unwrap();
        let ws = dir.path().to_string_lossy().into_owned();
        let bc = Arc::new(CaptureBroadcaster::new());
        let reg = gated_team(&ws, Some(bc.clone()));
        reg.seed_tasks(
            "team-1",
            &[task("t-eval", "slot-alarm", Some("evaluate"), TaskStatus::InProgress)],
        );

        let denied = write(&reg, "conv-alarm", &ws, "alarm/alarm.c");
        assert!(
            matches!(&denied, ToolGuardDecision::Deny(msg) if msg.contains("TEAM_WRITE_EVALUATION_ONLY") && msg.contains("alarm/alarm.c")),
            "{denied:?}"
        );
        assert!(bc.events().iter().any(|e| {
            e.data["reason"] == "evaluation_only" && e.data["allowed"] == false && e.data["path"] == "alarm/alarm.c"
        }));
        // The knowledge folder stays writable: cards, notes in the team folder.
        assert_eq!(
            write(&reg, "conv-alarm", &ws, ".woody/features/alarm.md"),
            ToolGuardDecision::Allow
        );
        let team_note = dir
            .path()
            .join(".woody")
            .join("Chats")
            .join("2026-12-05_team")
            .join("eval.md")
            .to_string_lossy()
            .into_owned();
        assert_eq!(write(&reg, "conv-alarm", &ws, &team_note), ToolGuardDecision::Allow);

        // An implementation task lets the member change code; finishing the evaluation keeps it so.
        reg.note_task("team-1", &task("t-impl", "slot-alarm", None, TaskStatus::Pending));
        assert_eq!(
            write(&reg, "conv-alarm", &ws, "alarm/alarm.c"),
            ToolGuardDecision::Allow
        );
        reg.note_task(
            "team-1",
            &task("t-eval", "slot-alarm", Some("evaluate"), TaskStatus::Completed),
        );
        assert_eq!(
            write(&reg, "conv-alarm", &ws, "alarm/alarm.c"),
            ToolGuardDecision::Allow
        );
    }

    #[test]
    fn with_the_gate_on_a_member_without_an_open_task_cannot_change_project_files() {
        let dir = tempdir().unwrap();
        let ws = dir.path().to_string_lossy().into_owned();
        let elsewhere = tempdir().unwrap();
        let reg = gated_team(&ws, None);

        // Before the session loads the tasks no one is limited.
        assert_eq!(
            write(&reg, "conv-alarm", &ws, "alarm/alarm.c"),
            ToolGuardDecision::Allow
        );

        reg.seed_tasks("team-1", &[]);
        let denied = write(&reg, "conv-alarm", &ws, "alarm/alarm.c");
        assert!(
            matches!(&denied, ToolGuardDecision::Deny(msg) if msg.contains("TEAM_WRITE_TASK_REQUIRED")),
            "{denied:?}"
        );
        // The lead makes small glue edits without tasks; files outside the workspace are free.
        assert_eq!(
            write(&reg, "conv-lead", &ws, "common/tasks.c"),
            ToolGuardDecision::Allow
        );
        let scratch = elsewhere.path().join("scratch.txt").to_string_lossy().into_owned();
        assert_eq!(write(&reg, "conv-alarm", &ws, &scratch), ToolGuardDecision::Allow);
        // A task without a requirement number is a question, not a change.
        let question = TeamTask {
            subject: "How does the alarm debounce?".into(),
            ..task("t-question", "slot-alarm", None, TaskStatus::InProgress)
        };
        reg.note_task("team-1", &question);
        assert!(matches!(
            write(&reg, "conv-alarm", &ws, "alarm/alarm.c"),
            ToolGuardDecision::Deny(msg) if msg.contains("TEAM_WRITE_TASK_REQUIRED") && msg.contains("[R3]")
        ));
        // A numbered task owned under the member's name counts as its task.
        reg.note_task("team-1", &task("t-named", "Alarm Expert", None, TaskStatus::InProgress));
        assert_eq!(
            write(&reg, "conv-alarm", &ws, "alarm/alarm.c"),
            ToolGuardDecision::Allow
        );
        reg.note_task("team-1", &task("t-named", "Alarm Expert", None, TaskStatus::Completed));
        reg.note_task(
            "team-1",
            &TeamTask {
                status: TaskStatus::Completed,
                ..question
            },
        );

        // Without the gate a member needs no task, but evaluations stay read-only, whatever the
        // write scope says.
        reg.update_guardrails(
            "team-1",
            TeamGuardrails {
                enforce_write_scope: Some(false),
                ..Default::default()
            },
        );
        assert_eq!(
            write(&reg, "conv-alarm", &ws, "alarm/alarm.c"),
            ToolGuardDecision::Allow
        );
        reg.note_task(
            "team-1",
            &task("t-eval", "slot-alarm", Some("evaluate"), TaskStatus::Pending),
        );
        assert!(matches!(
            write(&reg, "conv-alarm", &ws, "alarm/alarm.c"),
            ToolGuardDecision::Deny(msg) if msg.contains("TEAM_WRITE_EVALUATION_ONLY")
        ));
    }
}
