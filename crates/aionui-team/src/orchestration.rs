use std::collections::{BTreeMap, BTreeSet, HashMap};

use aionui_api_types::{
    TeamBatchState, TeamBatchStatus, TeamHandoffStatus, TeamRequirementItem, TeamRequirementStage,
    TeamStructuredHandoff,
};
use aionui_common::now_ms;
use aionui_db::ITeamRepository;
use aionui_db::models::{TeamBatchRow, TeamRequirementConfirmationRow, TeamRequirementRow};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::OnceLock;
use tracing::{debug, warn};

use crate::error::TeamError;
use crate::events::TeamEventEmitter;
use crate::governance::TeamGovernanceRegistry;
use crate::types::{TaskStatus, TeamAgent, TeamTask, TeammateRole};

/// Structured Phase 3 orchestration metadata persisted inside `team_tasks.metadata`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamTaskOrchestrationMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requirement_key: Option<String>,
    /// [`TASK_KIND_EVALUATE`] for a read-only evaluation before a change, [`TASK_KIND_VERIFY`]
    /// for a verification task; `None` otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_stage: Option<TeamRequirementStage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff: Option<TeamStructuredHandoff>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resource_locks: Vec<String>,
    /// When the task last became completed (ms). Written by the task board.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<i64>,
    /// When the task's last blocker was cleared (ms). A task created without blockers is ready
    /// from its creation and carries none. Written by the task board.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_at: Option<i64>,
}

/// Task kind of a read-only evaluation: it changes no file and is not a correction round.
pub const TASK_KIND_EVALUATE: &str = "evaluate";

/// Task kind of a verification task: checks a requirement's change before it is marked done.
pub const TASK_KIND_VERIFY: &str = "verify";

impl TeamTaskOrchestrationMeta {
    pub fn is_evaluation(&self) -> bool {
        self.kind.as_deref() == Some(TASK_KIND_EVALUATE)
    }

    pub fn is_verification(&self) -> bool {
        self.kind
            .as_deref()
            .is_some_and(|kind| kind.eq_ignore_ascii_case(TASK_KIND_VERIFY))
    }

    pub fn from_metadata(metadata: Option<&Value>) -> Self {
        let Some(value) = metadata else {
            return Self::default();
        };
        serde_json::from_value(value.clone()).unwrap_or_default()
    }

    pub fn merge_into(&self, existing: Option<&Value>) -> Value {
        let mut map = existing.and_then(Value::as_object).cloned().unwrap_or_default();
        if let Some(ref req) = self.requirement_key {
            map.insert("requirement_key".into(), Value::String(req.clone()));
        }
        if let Some(ref kind) = self.kind {
            map.insert("kind".into(), Value::String(kind.clone()));
        }
        if let Some(ref batch) = self.batch_id {
            map.insert("batch_id".into(), Value::String(batch.clone()));
        }
        if let Some(stage) = self.delivery_stage
            && let Ok(val) = serde_json::to_value(stage)
        {
            map.insert("delivery_stage".into(), val);
        }
        if let Some(ref handoff) = self.handoff
            && let Ok(val) = serde_json::to_value(handoff)
        {
            map.insert("handoff".into(), val);
        }
        if !self.resource_locks.is_empty()
            && let Ok(val) = serde_json::to_value(&self.resource_locks)
        {
            map.insert("resource_locks".into(), val);
        }
        if let Some(at) = self.completed_at {
            map.insert("completed_at".into(), Value::from(at));
        }
        if let Some(at) = self.ready_at {
            map.insert("ready_at".into(), Value::from(at));
        }
        Value::Object(map)
    }

    /// The latest structured verdict on the task, if any.
    pub fn handoff_status(&self) -> Option<TeamHandoffStatus> {
        self.handoff.as_ref().map(|handoff| handoff.status)
    }
}

/// `metadata` with `key` set to `at`, keeping every other field.
pub fn stamp_metadata(metadata: Option<&Value>, key: &str, at: i64) -> Value {
    let mut map = metadata.and_then(Value::as_object).cloned().unwrap_or_default();
    map.insert(key.to_owned(), Value::from(at));
    Value::Object(map)
}

/// Whether marking a task completed lets its downstream tasks start. A task already completed
/// whose latest verdict asks for changes, such as a check that failed, keeps them waiting. A task
/// sent back for changes and completed later carries the correction, so it lets them start.
pub fn completion_releases_dependents(metadata: Option<&Value>, was_completed: bool) -> bool {
    !was_completed
        || TeamTaskOrchestrationMeta::from_metadata(metadata).handoff_status()
            != Some(TeamHandoffStatus::ChangesRequested)
}

fn bracket_req_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)(?:\[|【)\s*(R\d+)\s*(?:\]|】)").expect("valid bracket req regex"))
}

fn leading_req_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^\s*(R\d+)\s*[:：\-—]\s*").expect("valid leading req regex"))
}

fn verifier_name_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(verifier|review|reviewer|testing|tester|qa)\b|验证员|校验员|复核员|检查员|审查员|测试验证|代码审查")
            .expect("valid verifier name regex")
    })
}

/// Extracts uppercase requirement keys (`R1`, `R2`, ...) from task metadata or subject.
pub fn extract_task_requirement_keys(task: &TeamTask) -> Vec<String> {
    let meta = TeamTaskOrchestrationMeta::from_metadata(task.metadata.as_ref());
    requirement_keys_for(&task.subject, meta.requirement_key.as_deref())
}

/// Requirement keys of a task with this subject and `requirement_key`: the key when it is set,
/// otherwise the `[R1]` tags of the subject (or a leading `R1:`).
pub fn requirement_keys_for(subject: &str, requirement_key: Option<&str>) -> Vec<String> {
    if let Some(key) = requirement_key.map(str::trim).filter(|k| !k.is_empty()) {
        return vec![key.to_ascii_uppercase()];
    }

    let mut keys = Vec::new();
    for cap in bracket_req_regex().captures_iter(subject) {
        if let Some(m) = cap.get(1) {
            let upper = m.as_str().to_ascii_uppercase();
            if !keys.contains(&upper) {
                keys.push(upper);
            }
        }
    }
    if keys.is_empty()
        && let Some(cap) = leading_req_regex().captures(subject)
        && let Some(m) = cap.get(1)
    {
        keys.push(m.as_str().to_ascii_uppercase());
    }
    keys
}

/// Strips leading `[R1]` / `R1:` tags for a clean requirement card title.
pub fn strip_requirement_prefix(subject: &str) -> String {
    let without_brackets = bracket_req_regex().replace_all(subject, " ");
    let without_leading = leading_req_regex().replace(&without_brackets, "");
    let collapsed: String = without_leading.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        subject.trim().to_owned()
    } else {
        collapsed
    }
}

/// The built-in verifier, which stays a verifier whatever name the lead gives the member.
pub const BUILTIN_VERIFIER_ID: &str = "woody-verifier";

pub fn is_verifier_agent(agent: &TeamAgent) -> bool {
    agent.role != TeammateRole::Lead
        && (agent.assistant_id.as_deref() == Some(BUILTIN_VERIFIER_ID) || verifier_name_regex().is_match(&agent.name))
}

/// A task is a verification task when its owner is a verifier agent or its `kind` is `verify`.
pub fn is_verification_task(task: &TeamTask, verifier_slots: &BTreeSet<&str>) -> bool {
    task.owner.as_deref().is_some_and(|slot| verifier_slots.contains(slot))
        || TeamTaskOrchestrationMeta::from_metadata(task.metadata.as_ref()).is_verification()
}

/// Renders a structured handoff into a concise, human- and LLM-readable mailbox message.
pub fn format_handoff_mailbox_content(task: &TeamTask, handoff: &TeamStructuredHandoff) -> String {
    let status_str = match handoff.status {
        TeamHandoffStatus::Passed => "passed",
        TeamHandoffStatus::Blocked => "blocked",
        TeamHandoffStatus::ChangesRequested => "changes_requested",
    };
    let mut lines = vec![
        format!("[Handoff] {} (task_id: {})", task.subject, task.id),
        format!("status: {status_str}"),
        format!("summary: {}", handoff.summary),
    ];
    if !handoff.files_changed.is_empty() {
        lines.push(format!("files_changed: {}", handoff.files_changed.join(", ")));
    }
    if !handoff.interfaces.is_empty() {
        lines.push(format!("interfaces: {}", handoff.interfaces.join("; ")));
    }
    if !handoff.evidence.is_empty() {
        lines.push(format!("evidence:\n- {}", handoff.evidence.join("\n- ")));
    }
    if let Some(updated) = handoff.card_updated {
        lines.push(format!("card_updated: {updated}"));
    }
    if !handoff.open_questions.is_empty() {
        lines.push(format!("open_questions:\n- {}", handoff.open_questions.join("\n- ")));
    }
    if !handoff.concerns.is_empty() {
        lines.push(format!("concerns:\n- {}", handoff.concerns.join("\n- ")));
    }
    lines.join("\n")
}

/// Loads all Convoy batches and their nested requirements for `team_id`.
pub async fn load_team_batches(
    repo: &dyn ITeamRepository,
    user_id: &str,
    team_id: &str,
) -> Result<Vec<TeamBatchState>, TeamError> {
    let batch_rows = repo.list_batches_by_team(user_id, team_id).await?;
    let confirmations = confirmations_by_key(repo, user_id, team_id).await;
    let mut result = Vec::with_capacity(batch_rows.len());
    for batch_row in batch_rows {
        let req_rows = repo.list_requirements_by_batch(user_id, team_id, &batch_row.id).await?;
        let requirements = req_rows
            .into_iter()
            .map(requirement_row_to_item)
            .map(|mut item| {
                if let Some(row) = confirmations.get(&item.key) {
                    apply_confirmation_row(&mut item, row);
                }
                item
            })
            .collect();
        result.push(TeamBatchState {
            id: batch_row.id,
            team_id: batch_row.team_id,
            status: parse_batch_status(&batch_row.status),
            max_concurrent_workers: u32::try_from(batch_row.max_concurrent_workers.max(1)).unwrap_or(3),
            requirements,
            created_at: batch_row.created_at,
            updated_at: batch_row.updated_at,
        });
    }
    Ok(result)
}

/// Recomputes and persists the Convoy batch state from the team's active tasks,
/// evaluates rework-cycle guardrails, and broadcasts `team.batchChanged`.
pub async fn sync_team_batches(
    repo: &dyn ITeamRepository,
    user_id: &str,
    team_id: &str,
    agents: &[TeamAgent],
    governance: Option<&TeamGovernanceRegistry>,
    emitter: Option<&TeamEventEmitter>,
) -> Result<Option<TeamBatchState>, TeamError> {
    let rows = repo.list_tasks(user_id, team_id).await?;
    let tasks: Vec<TeamTask> = rows
        .iter()
        .filter_map(|r| TeamTask::from_row(r).ok())
        .filter(|t| t.status != TaskStatus::Deleted)
        .collect();

    let mut by_req: BTreeMap<String, Vec<TeamTask>> = BTreeMap::new();
    let mut batch_id_hint: Option<String> = None;
    for task in tasks {
        let meta = TeamTaskOrchestrationMeta::from_metadata(task.metadata.as_ref());
        if batch_id_hint.is_none() {
            batch_id_hint = meta.batch_id.clone();
        }
        for key in extract_task_requirement_keys(&task) {
            by_req.entry(key).or_default().push(task.clone());
        }
    }
    // A requirement the user was asked to confirm shows before it has any task.
    let confirmations = confirmations_by_key(repo, user_id, team_id).await;
    for key in confirmations.keys() {
        by_req.entry(key.clone()).or_default();
    }

    if by_req.is_empty() {
        return Ok(None);
    }

    let verifier_slots: BTreeSet<&str> = agents
        .iter()
        .filter(|a| is_verifier_agent(a))
        .map(|a| a.slot_id.as_str())
        .collect();
    let leader_slots: BTreeSet<&str> = agents
        .iter()
        .filter(|a| a.role == TeammateRole::Lead)
        .map(|a| a.slot_id.as_str())
        .collect();
    let has_verifier = !verifier_slots.is_empty();
    let related = related_work_by_key(&by_req, &leader_slots, &verifier_slots);

    let batch_id = batch_id_hint.unwrap_or_else(|| format!("batch-{team_id}"));
    let max_concurrent = governance
        .and_then(|g| g.guardrails_for(team_id).max_concurrent_workers)
        .unwrap_or(3)
        .max(1);
    let ts = now_ms();

    let mut requirements = Vec::with_capacity(by_req.len());
    let mut req_rows = Vec::with_capacity(by_req.len());
    let mut all_done = true;

    for (req_key, req_tasks) in by_req {
        let mut item = build_requirement_item(
            &batch_id,
            &req_key,
            &req_tasks,
            &leader_slots,
            &verifier_slots,
            has_verifier,
            related.get(&req_key).map_or(&[][..], Vec::as_slice),
        );
        let confirmation = confirmations.get(&req_key);
        let rework_base = confirmation.map_or(0, |row| u32::try_from(row.rework_base.max(0)).unwrap_or(u32::MAX));
        if let Some(row) = confirmation {
            apply_confirmation_row(&mut item, row);
            if req_tasks.is_empty() {
                item.title = confirmation_title(&item);
                item.created_at = row.created_at;
                item.updated_at = row.updated_at;
            } else if let Some(title) = title_after_send_back(&item, &req_tasks, &verifier_slots) {
                item.title = title;
            }
        }
        if item.stage != TeamRequirementStage::Done {
            all_done = false;
        }

        // Counted from the user's last confirmation, which may have allowed more cycles.
        if let Some(gov) = governance
            && let Some(alert) =
                gov.check_rework_cycles(team_id, &req_key, item.rework_cycles.saturating_sub(rework_base))
            && let Some(em) = emitter
        {
            em.broadcast_guardrail_triggered(alert);
        }

        let req_row = TeamRequirementRow {
            id: item.id.clone(),
            batch_id: batch_id.clone(),
            team_id: team_id.to_owned(),
            req_key: item.key.clone(),
            title: item.title.clone(),
            stage: stage_to_str(item.stage).to_owned(),
            owner_slots: serde_json::to_string(&item.owner_slots).unwrap_or_else(|_| "[]".into()),
            rework_cycles: i64::from(item.rework_cycles),
            task_ids: serde_json::to_string(&item.task_ids).unwrap_or_else(|_| "[]".into()),
            handoffs_json: serde_json::to_string(&item.handoffs).unwrap_or_else(|_| "[]".into()),
            resource_locks_json: serde_json::to_string(&item.resource_locks).unwrap_or_else(|_| "[]".into()),
            created_at: item.created_at,
            updated_at: item.updated_at,
        };
        req_rows.push(req_row);
        requirements.push(item);
    }

    let created_at = requirements.iter().map(|r| r.created_at).min().unwrap_or(ts);
    let batch_status = if all_done {
        TeamBatchStatus::Completed
    } else {
        TeamBatchStatus::Active
    };

    // Parent batch row must be upserted BEFORE child requirement rows to satisfy FK(batch_id).
    let batch_row = TeamBatchRow {
        id: batch_id.clone(),
        team_id: team_id.to_owned(),
        status: batch_status_to_str(batch_status).to_owned(),
        max_concurrent_workers: i64::from(max_concurrent),
        created_at,
        updated_at: ts,
    };
    repo.upsert_batch(user_id, &batch_row).await?;
    for req_row in &req_rows {
        repo.upsert_requirement(user_id, req_row).await?;
    }

    let state = TeamBatchState {
        id: batch_id,
        team_id: team_id.to_owned(),
        status: batch_status,
        max_concurrent_workers: max_concurrent,
        requirements,
        created_at,
        updated_at: ts,
    };

    debug!(
        team_id,
        batch_id = %state.id,
        requirement_count = state.requirements.len(),
        status = ?state.status,
        "Synced Convoy batch state"
    );

    if let Some(em) = emitter {
        em.broadcast_batch_changed(state.clone());
    }

    Ok(Some(state))
}

/// A task that changes the project for a requirement: not a verification, not a read-only
/// evaluation, and not the lead's own bookkeeping.
fn is_work_task(task: &TeamTask, leader_slots: &BTreeSet<&str>, verifier_slots: &BTreeSet<&str>) -> bool {
    let owner = task.owner.as_deref();
    !is_verification_task(task, verifier_slots)
        && !owner.is_some_and(|slot| leader_slots.contains(slot))
        && !TeamTaskOrchestrationMeta::from_metadata(task.metadata.as_ref()).is_evaluation()
}

/// For each requirement, the work tasks of the other requirements it shares a work task with:
/// a correction made for one of them may change the code they share.
fn related_work_by_key(
    by_req: &BTreeMap<String, Vec<TeamTask>>,
    leader_slots: &BTreeSet<&str>,
    verifier_slots: &BTreeSet<&str>,
) -> HashMap<String, Vec<TeamTask>> {
    let mut related: HashMap<String, Vec<TeamTask>> = HashMap::new();
    for (key, tasks) in by_req {
        let partners: BTreeSet<String> = tasks
            .iter()
            .filter(|task| is_work_task(task, leader_slots, verifier_slots))
            .flat_map(extract_task_requirement_keys)
            .filter(|other| other != key)
            .collect();
        let mut work: Vec<TeamTask> = Vec::new();
        for partner in &partners {
            for task in by_req.get(partner).into_iter().flatten() {
                let shared_with_key = extract_task_requirement_keys(task).iter().any(|k| k == key);
                if !shared_with_key
                    && is_work_task(task, leader_slots, verifier_slots)
                    && !work.iter().any(|seen| seen.id == task.id)
                {
                    work.push(task.clone());
                }
            }
        }
        if !work.is_empty() {
            related.insert(key.clone(), work);
        }
    }
    related
}

/// When a verification started covering the work: when its last blocker cleared, or its
/// creation when it had none.
fn verification_start(verification: &TeamTask) -> i64 {
    TeamTaskOrchestrationMeta::from_metadata(verification.metadata.as_ref())
        .ready_at
        .unwrap_or(verification.created_at)
}

/// Whether `work` was completed after `verification` started, so the verification did not see it.
fn completed_after(work: &TeamTask, verification: &TeamTask, start: i64) -> bool {
    if work.status != TaskStatus::Completed {
        return false;
    }
    match TeamTaskOrchestrationMeta::from_metadata(work.metadata.as_ref()).completed_at {
        Some(at) => at > start,
        // Completed before completion times were recorded: only work created later is newer.
        None => work.created_at > verification.created_at,
    }
}

/// Whether a verification still covers the requirement: no work of its own was completed after
/// it started, and no correction was made since then on a requirement sharing its work.
fn verification_is_current(verification: &TeamTask, own_work: &[&TeamTask], related_work: &[TeamTask]) -> bool {
    let start = verification_start(verification);
    !own_work.iter().any(|work| completed_after(work, verification, start))
        && !related_work
            .iter()
            .any(|work| work.created_at > start && completed_after(work, verification, start))
}

fn build_requirement_item(
    batch_id: &str,
    req_key: &str,
    tasks: &[TeamTask],
    leader_slots: &BTreeSet<&str>,
    verifier_slots: &BTreeSet<&str>,
    has_verifier: bool,
    related_work: &[TeamTask],
) -> TeamRequirementItem {
    let mut owners: Vec<String> = Vec::new();
    let mut task_ids: Vec<String> = Vec::new();
    let mut handoffs: Vec<TeamStructuredHandoff> = Vec::new();
    let mut locks: BTreeSet<String> = BTreeSet::new();
    let mut owner_impl_counts: HashMap<&str, u32> = HashMap::new();
    let mut verifier_tasks = Vec::new();
    let mut impl_tasks = Vec::new();
    let mut evaluation_tasks = Vec::new();
    let mut changes_requested_count: u32 = 0;
    let mut latest_bad_at: i64 = -1;
    let mut latest_bad = false;
    let mut verifier_passes: Vec<(&TeamTask, i64)> = Vec::new();

    for task in tasks {
        task_ids.push(task.id.clone());
        let meta = TeamTaskOrchestrationMeta::from_metadata(task.metadata.as_ref());
        let is_evaluation = meta.is_evaluation();
        for lock in meta.resource_locks {
            locks.insert(lock);
        }
        let is_verifier = is_verification_task(task, verifier_slots);

        if let Some(owner) = task.owner.as_deref() {
            if !owners.iter().any(|existing| existing == owner) {
                owners.push(owner.to_owned());
            }
            // An evaluation before the change is part of the plan, not a correction round.
            if !is_verifier && !is_evaluation {
                *owner_impl_counts.entry(owner).or_insert(0) += 1;
            }
        }

        if is_verifier {
            verifier_tasks.push(task);
        } else if is_evaluation {
            evaluation_tasks.push(task);
        } else {
            impl_tasks.push(task);
        }

        if let Some(handoff) = meta.handoff {
            let ts = handoff.submitted_at.unwrap_or(task.updated_at);
            match handoff.status {
                TeamHandoffStatus::Blocked => {
                    if ts >= latest_bad_at {
                        latest_bad_at = ts;
                        latest_bad = true;
                    }
                }
                TeamHandoffStatus::ChangesRequested => {
                    changes_requested_count += 1;
                    if ts >= latest_bad_at {
                        latest_bad_at = ts;
                        latest_bad = true;
                    }
                }
                TeamHandoffStatus::Passed => {
                    if is_verifier {
                        verifier_passes.push((task, ts));
                    }
                }
            }
            handoffs.push(handoff);
        }
    }

    // Only a verification that still covers the work counts: a correction completed after it
    // started makes its pass stale, so the requirement goes back to verifying.
    let own_work: Vec<&TeamTask> = impl_tasks
        .iter()
        .copied()
        .filter(|task| is_work_task(task, leader_slots, verifier_slots))
        .collect();
    let is_current = |verification: &TeamTask| verification_is_current(verification, &own_work, related_work);
    if verifier_passes
        .iter()
        .any(|(verification, ts)| *ts >= latest_bad_at && is_current(verification))
    {
        latest_bad = false;
    }
    let has_current_verification = verifier_tasks.iter().any(|verification| {
        verification.status == TaskStatus::Completed
            && is_current(verification)
            && TeamTaskOrchestrationMeta::from_metadata(verification.metadata.as_ref())
                .handoff_status()
                .is_none_or(|status| status == TeamHandoffStatus::Passed)
    });

    let max_owner_extra = owner_impl_counts
        .values()
        .map(|&count| count.saturating_sub(1))
        .max()
        .unwrap_or(0);
    let extra_verifier_rounds = u32::try_from(verifier_tasks.len().saturating_sub(1)).unwrap_or(0);
    let rework_cycles = changes_requested_count.max(max_owner_extra).max(extra_verifier_rounds);

    let has_newer_active = latest_bad_at >= 0
        && tasks
            .iter()
            .any(|t| matches!(t.status, TaskStatus::Pending | TaskStatus::InProgress) && t.created_at > latest_bad_at);

    let stage = if tasks.is_empty() {
        // Only asked or confirmed so far.
        TeamRequirementStage::Planning
    } else if latest_bad && !has_newer_active {
        TeamRequirementStage::Blocked
    } else if impl_tasks.is_empty() && verifier_tasks.is_empty() && !evaluation_tasks.is_empty() {
        // Only evaluations so far: the change is still being planned.
        TeamRequirementStage::Planning
    } else if !impl_tasks.is_empty()
        && verifier_tasks.is_empty()
        && impl_tasks
            .iter()
            .all(|t| t.status != TaskStatus::Completed && t.owner.as_deref().is_none_or(|o| leader_slots.contains(o)))
    {
        TeamRequirementStage::Planning
    } else if impl_tasks
        .iter()
        .any(|t| matches!(t.status, TaskStatus::Pending | TaskStatus::InProgress))
    {
        TeamRequirementStage::Implementing
    } else if verifier_tasks
        .iter()
        .any(|t| matches!(t.status, TaskStatus::Pending | TaskStatus::InProgress))
    {
        TeamRequirementStage::Verifying
    } else if tasks.iter().all(|t| t.status == TaskStatus::Completed) {
        if (has_verifier || !verifier_tasks.is_empty()) && !impl_tasks.is_empty() && !has_current_verification {
            TeamRequirementStage::Verifying
        } else {
            TeamRequirementStage::Done
        }
    } else {
        TeamRequirementStage::Implementing
    };

    // Name the card after the change, not an evaluation or verification task.
    let title = tasks
        .iter()
        .find(|t| {
            !evaluation_tasks.iter().any(|e: &&TeamTask| e.id == t.id)
                && !verifier_tasks.iter().any(|v: &&TeamTask| v.id == t.id)
        })
        .or_else(|| tasks.first())
        .map(|t| strip_requirement_prefix(&t.subject))
        .unwrap_or_else(|| req_key.to_owned());
    let created_at = tasks.iter().map(|t| t.created_at).min().unwrap_or_else(now_ms);
    let updated_at = tasks.iter().map(|t| t.updated_at).max().unwrap_or(created_at);

    TeamRequirementItem {
        id: format!("{batch_id}:{req_key}"),
        batch_id: batch_id.to_owned(),
        key: req_key.to_owned(),
        title,
        stage,
        owner_slots: owners,
        rework_cycles,
        task_ids,
        handoffs,
        resource_locks: locks.into_iter().collect(),
        confirmed_at: None,
        confirmation_rounds: Vec::new(),
        accepted_at: None,
        accepted_waived: false,
        reopened_at: None,
        created_at,
        updated_at,
    }
}

/// Requirement items of the team's tasks, keyed by requirement key (batch id left empty).
pub fn requirement_items_by_key(tasks: &[TeamTask], agents: &[TeamAgent]) -> BTreeMap<String, TeamRequirementItem> {
    let mut by_req: BTreeMap<String, Vec<TeamTask>> = BTreeMap::new();
    for task in tasks.iter().filter(|t| t.status != TaskStatus::Deleted) {
        for key in extract_task_requirement_keys(task) {
            by_req.entry(key).or_default().push(task.clone());
        }
    }
    let verifier_slots: BTreeSet<&str> = agents
        .iter()
        .filter(|a| is_verifier_agent(a))
        .map(|a| a.slot_id.as_str())
        .collect();
    let leader_slots: BTreeSet<&str> = agents
        .iter()
        .filter(|a| a.role == TeammateRole::Lead)
        .map(|a| a.slot_id.as_str())
        .collect();
    let has_verifier = !verifier_slots.is_empty();
    let related = related_work_by_key(&by_req, &leader_slots, &verifier_slots);
    by_req
        .iter()
        .map(|(key, req_tasks)| {
            let item = build_requirement_item(
                "",
                key,
                req_tasks,
                &leader_slots,
                &verifier_slots,
                has_verifier,
                related.get(key).map_or(&[][..], Vec::as_slice),
            );
            (key.clone(), item)
        })
        .collect()
}

/// The user's confirmation and review of each requirement the lead asked about, by key.
async fn confirmations_by_key(
    repo: &dyn ITeamRepository,
    user_id: &str,
    team_id: &str,
) -> HashMap<String, TeamRequirementConfirmationRow> {
    match repo.list_requirement_confirmations(user_id, team_id).await {
        Ok(rows) => rows.into_iter().map(|row| (row.req_key.clone(), row)).collect(),
        Err(error) => {
            warn!(team_id, error = %error, "failed to load requirement confirmations");
            HashMap::new()
        }
    }
}

/// Copies the user's confirmation and review into the requirement card.
fn apply_confirmation_row(item: &mut TeamRequirementItem, row: &TeamRequirementConfirmationRow) {
    item.confirmed_at = row.confirmed_at;
    item.confirmation_rounds = serde_json::from_str(&row.record_json).unwrap_or_default();
    item.accepted_at = row.accepted_at;
    item.accepted_waived = row.accepted_waived;
    item.reopened_at = row.reopened_at;
}

/// After the user sent a finished change back, the requirement is named after the first change
/// made since then: the earlier title may still carry the value the user corrected.
fn title_after_send_back(
    item: &TeamRequirementItem,
    tasks: &[TeamTask],
    verifier_slots: &BTreeSet<&str>,
) -> Option<String> {
    let sent_back = item
        .confirmation_rounds
        .iter()
        .filter(|round| round.kind == crate::requirement_gate::ROUND_KIND_REVIEW)
        .map(|round| round.answered_at)
        .max()?;
    tasks
        .iter()
        .filter(|task| task.created_at >= sent_back)
        .filter(|task| !is_verification_task(task, verifier_slots))
        .filter(|task| !TeamTaskOrchestrationMeta::from_metadata(task.metadata.as_ref()).is_evaluation())
        .min_by_key(|task| task.created_at)
        .map(|task| strip_requirement_prefix(&task.subject))
}

const CONFIRMATION_TITLE_MAX: usize = 60;

/// The title of a requirement without tasks: the confirmation question of the first round (it
/// comes last; earlier questions settle details), first line, up to its first sentence end.
fn confirmation_title(item: &TeamRequirementItem) -> String {
    let question = item
        .confirmation_rounds
        .first()
        .and_then(|round| round.exchanges.last())
        .map(|exchange| exchange.question.trim())
        .and_then(|question| question.lines().find(|line| !line.trim().is_empty()))
        .map(str::trim)
        .unwrap_or_default();
    if question.is_empty() {
        return item.key.clone();
    }
    let stripped = strip_requirement_prefix(question);
    let title = first_sentence(&stripped);
    if title.chars().count() <= CONFIRMATION_TITLE_MAX {
        title
    } else {
        format!("{}…", title.chars().take(CONFIRMATION_TITLE_MAX).collect::<String>())
    }
}

/// The text before the first sentence end, when there is any; otherwise the whole text.
fn first_sentence(text: &str) -> String {
    let end = text.find(['。', '？', '！', '?', '!']);
    match end.map(|end| text[..end].trim()) {
        Some(sentence) if !sentence.is_empty() => sentence.to_owned(),
        _ => text.to_owned(),
    }
}

fn requirement_row_to_item(row: TeamRequirementRow) -> TeamRequirementItem {
    TeamRequirementItem {
        id: row.id,
        batch_id: row.batch_id,
        key: row.req_key,
        title: row.title,
        stage: parse_stage(&row.stage),
        owner_slots: serde_json::from_str(&row.owner_slots).unwrap_or_default(),
        rework_cycles: u32::try_from(row.rework_cycles.max(0)).unwrap_or(0),
        task_ids: serde_json::from_str(&row.task_ids).unwrap_or_default(),
        handoffs: serde_json::from_str(&row.handoffs_json).unwrap_or_default(),
        resource_locks: serde_json::from_str(&row.resource_locks_json).unwrap_or_default(),
        confirmed_at: None,
        confirmation_rounds: Vec::new(),
        accepted_at: None,
        accepted_waived: false,
        reopened_at: None,
        created_at: row.created_at,
        updated_at: row.updated_at,
    }
}

fn stage_to_str(stage: TeamRequirementStage) -> &'static str {
    match stage {
        TeamRequirementStage::Planning => "planning",
        TeamRequirementStage::Implementing => "implementing",
        TeamRequirementStage::Verifying => "verifying",
        TeamRequirementStage::Blocked => "blocked",
        TeamRequirementStage::Done => "done",
    }
}

fn parse_stage(raw: &str) -> TeamRequirementStage {
    match raw {
        "planning" => TeamRequirementStage::Planning,
        "implementing" => TeamRequirementStage::Implementing,
        "verifying" => TeamRequirementStage::Verifying,
        "blocked" => TeamRequirementStage::Blocked,
        "done" => TeamRequirementStage::Done,
        _ => TeamRequirementStage::Implementing,
    }
}

fn batch_status_to_str(status: TeamBatchStatus) -> &'static str {
    match status {
        TeamBatchStatus::Draft => "draft",
        TeamBatchStatus::Active => "active",
        TeamBatchStatus::Completed => "completed",
        TeamBatchStatus::Cancelled => "cancelled",
    }
}

fn parse_batch_status(raw: &str) -> TeamBatchStatus {
    match raw {
        "draft" => TeamBatchStatus::Draft,
        "active" => TeamBatchStatus::Active,
        "completed" => TeamBatchStatus::Completed,
        "cancelled" => TeamBatchStatus::Cancelled,
        _ => TeamBatchStatus::Active,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_task(
        id: &str,
        subject: &str,
        owner: Option<&str>,
        status: TaskStatus,
        metadata: Option<Value>,
    ) -> TeamTask {
        TeamTask {
            id: id.into(),
            team_id: "t1".into(),
            subject: subject.into(),
            description: None,
            status,
            owner: owner.map(str::to_owned),
            blocked_by: vec![],
            blocks: vec![],
            metadata,
            created_at: 1000,
            updated_at: 2000,
        }
    }

    fn member(name: &str, assistant_id: Option<&str>, role: TeammateRole) -> TeamAgent {
        TeamAgent {
            slot_id: name.into(),
            name: name.into(),
            role,
            conversation_id: String::new(),
            backend: "aionrs".into(),
            model: String::new(),
            assistant_id: assistant_id.map(str::to_owned),
            status: None,
            conversation_type: None,
            cli_path: None,
            write_policy: None,
        }
    }

    #[test]
    fn the_built_in_verifier_counts_whatever_the_lead_names_it() {
        // As a meter lead spawned it in a live night run.
        assert!(is_verifier_agent(&member(
            "复核员",
            Some(BUILTIN_VERIFIER_ID),
            TeammateRole::Teammate
        )));
        assert!(is_verifier_agent(&member(
            "小李",
            Some(BUILTIN_VERIFIER_ID),
            TeammateRole::Teammate
        )));
        assert!(is_verifier_agent(&member("检查员", None, TeammateRole::Teammate)));
    }

    #[test]
    fn experts_and_the_lead_are_not_verifiers() {
        assert!(!is_verifier_agent(&member(
            "告警专家",
            Some("woody-alarm-expert"),
            TeammateRole::Teammate
        )));
        assert!(!is_verifier_agent(&member(
            "复核员",
            Some(BUILTIN_VERIFIER_ID),
            TeammateRole::Lead
        )));
    }

    #[test]
    fn extracts_bracketed_chinese_and_metadata_requirement_keys() {
        let t1 = sample_task("1", "[R1][R2] Update alarm", None, TaskStatus::Pending, None);
        assert_eq!(extract_task_requirement_keys(&t1), vec!["R1", "R2"]);

        let t2 = sample_task("2", "【r3】修复冻结", None, TaskStatus::Pending, None);
        assert_eq!(extract_task_requirement_keys(&t2), vec!["R3"]);

        let t3 = sample_task(
            "3",
            "No tag",
            None,
            TaskStatus::Pending,
            Some(serde_json::json!({ "requirement_key": "r9" })),
        );
        assert_eq!(extract_task_requirement_keys(&t3), vec!["R9"]);
    }

    #[test]
    fn fan_in_moves_completed_implementation_to_verifying_then_done() {
        let leader = BTreeSet::from(["lead"]);
        let verifiers = BTreeSet::from(["verifier"]);

        let impl_done = sample_task("t1", "[R1] Impl alarm", Some("alarm"), TaskStatus::Completed, None);
        let req_verifying = build_requirement_item(
            "b1",
            "R1",
            std::slice::from_ref(&impl_done),
            &leader,
            &verifiers,
            true,
            &[],
        );
        assert_eq!(req_verifying.stage, TeamRequirementStage::Verifying);

        let verify_done = sample_task(
            "t2",
            "[R1] Verify alarm",
            Some("verifier"),
            TaskStatus::Completed,
            Some(serde_json::json!({
                "handoff": {
                    "task_id": "t2",
                    "status": "passed",
                    "summary": "All checked",
                    "files_changed": [],
                    "evidence": ["Checked (src/alarm.c:10)"],
                    "submitted_at": 3000
                }
            })),
        );
        let req_done = build_requirement_item("b1", "R1", &[impl_done, verify_done], &leader, &verifiers, true, &[]);
        assert_eq!(req_done.stage, TeamRequirementStage::Done);
    }

    #[test]
    fn changes_requested_handoff_marks_blocked_and_increments_rework() {
        let leader = BTreeSet::from(["lead"]);
        let verifiers = BTreeSet::from(["verifier"]);

        let t1 = sample_task("t1", "[R2] Impl", Some("alarm"), TaskStatus::Completed, None);
        let t2 = sample_task(
            "t2",
            "[R2] Verify",
            Some("verifier"),
            TaskStatus::Completed,
            Some(serde_json::json!({
                "handoff": {
                    "task_id": "t2",
                    "status": "changes_requested",
                    "summary": "Missing guard",
                    "files_changed": [],
                    "submitted_at": 3000
                }
            })),
        );
        let item = build_requirement_item("b1", "R2", &[t1, t2], &leader, &verifiers, true, &[]);
        assert_eq!(item.stage, TeamRequirementStage::Blocked);
        assert_eq!(item.rework_cycles, 1);
    }

    /// A task with explicit times; `meta` adds fields such as `completed_at`, `ready_at` or a handoff.
    fn timed_task(id: &str, subject: &str, owner: &str, created_at: i64, meta: Value) -> TeamTask {
        let mut task = sample_task(id, subject, Some(owner), TaskStatus::Completed, Some(meta));
        task.created_at = created_at;
        task.updated_at = created_at;
        task
    }

    fn passed_at(task_id: &str, at: i64) -> Value {
        serde_json::json!({ "task_id": task_id, "status": "passed", "summary": "ok", "submitted_at": at })
    }

    #[test]
    fn a_pass_from_before_a_correction_no_longer_counts() {
        let leader = BTreeSet::from(["lead"]);
        let verifiers = BTreeSet::from(["verifier"]);
        let change = timed_task(
            "i1",
            "[R1] Change the threshold",
            "alarm",
            100,
            serde_json::json!({ "completed_at": 150 }),
        );
        let check = timed_task(
            "v1",
            "[R1] Check the threshold",
            "verifier",
            200,
            serde_json::json!({ "completed_at": 250, "handoff": passed_at("v1", 250) }),
        );
        let first = build_requirement_item(
            "b1",
            "R1",
            &[change.clone(), check.clone()],
            &leader,
            &verifiers,
            true,
            &[],
        );
        assert_eq!(first.stage, TeamRequirementStage::Done);

        // The user sends it back; the correction is done, but nobody checked it yet.
        let correction = timed_task(
            "i2",
            "[R1] Correct the threshold",
            "alarm",
            300,
            serde_json::json!({ "completed_at": 350 }),
        );
        let tasks = vec![change, check, correction];
        let corrected = build_requirement_item("b1", "R1", &tasks, &leader, &verifiers, true, &[]);
        assert_eq!(
            corrected.stage,
            TeamRequirementStage::Verifying,
            "the old pass is stale"
        );

        let recheck = timed_task(
            "v2",
            "[R1] Check the correction",
            "verifier",
            400,
            serde_json::json!({ "completed_at": 450, "handoff": passed_at("v2", 450) }),
        );
        let mut rechecked_tasks = tasks.clone();
        rechecked_tasks.push(recheck);
        let rechecked = build_requirement_item("b1", "R1", &rechecked_tasks, &leader, &verifiers, true, &[]);
        assert_eq!(rechecked.stage, TeamRequirementStage::Done);

        // A check reported only by message (no handoff) is stale the same way.
        let mut message_only = tasks.clone();
        message_only[1].metadata = Some(serde_json::json!({ "completed_at": 250 }));
        let item = build_requirement_item("b1", "R1", &message_only, &leader, &verifiers, true, &[]);
        assert_eq!(item.stage, TeamRequirementStage::Verifying);
    }

    #[test]
    fn a_check_waiting_on_the_change_counts_from_when_it_became_ready() {
        let leader = BTreeSet::from(["lead"]);
        let verifiers = BTreeSet::from(["verifier"]);
        // Created first, blocked by the change, ready when the change completed.
        let check = timed_task(
            "v1",
            "[R1] Check",
            "verifier",
            50,
            serde_json::json!({ "ready_at": 150, "completed_at": 200, "handoff": passed_at("v1", 200) }),
        );
        let change = timed_task(
            "i1",
            "[R1] Change",
            "alarm",
            100,
            serde_json::json!({ "completed_at": 150 }),
        );
        let item = build_requirement_item(
            "b1",
            "R1",
            &[check.clone(), change.clone()],
            &leader,
            &verifiers,
            true,
            &[],
        );
        assert_eq!(item.stage, TeamRequirementStage::Done);

        // The change was completed again after the check began: the check did not see it.
        let mut again = change;
        again.metadata = Some(serde_json::json!({ "completed_at": 180 }));
        let item = build_requirement_item("b1", "R1", &[check, again], &leader, &verifiers, true, &[]);
        assert_eq!(item.stage, TeamRequirementStage::Verifying);
    }

    #[test]
    fn tasks_from_before_completion_times_compare_creation() {
        let leader = BTreeSet::from(["lead"]);
        let verifiers = BTreeSet::from(["verifier"]);
        let change = timed_task("i1", "[R1] Change", "alarm", 100, serde_json::json!({}));
        let check = timed_task("v1", "[R1] Check", "verifier", 200, serde_json::json!({}));
        let item = build_requirement_item(
            "b1",
            "R1",
            &[change.clone(), check.clone()],
            &leader,
            &verifiers,
            true,
            &[],
        );
        assert_eq!(item.stage, TeamRequirementStage::Done);

        let later = timed_task("i2", "[R1] Correction", "alarm", 300, serde_json::json!({}));
        let item = build_requirement_item("b1", "R1", &[change, check, later], &leader, &verifiers, true, &[]);
        assert_eq!(item.stage, TeamRequirementStage::Verifying);
    }

    #[test]
    fn the_leads_own_bookkeeping_does_not_make_a_check_stale() {
        let leader = BTreeSet::from(["lead"]);
        let verifiers = BTreeSet::from(["verifier"]);
        let change = timed_task(
            "i1",
            "[R1] Change",
            "alarm",
            100,
            serde_json::json!({ "completed_at": 150 }),
        );
        let check = timed_task(
            "v1",
            "[R1] Check",
            "verifier",
            200,
            serde_json::json!({ "completed_at": 250, "handoff": passed_at("v1", 250) }),
        );
        let note = timed_task(
            "l1",
            "[R1] Write up the result",
            "lead",
            300,
            serde_json::json!({ "completed_at": 350 }),
        );
        let item = build_requirement_item("b1", "R1", &[change, check, note], &leader, &verifiers, true, &[]);
        assert_eq!(item.stage, TeamRequirementStage::Done);
    }

    #[test]
    fn a_correction_on_a_requirement_sharing_the_change_makes_the_check_stale() {
        let agents = vec![
            member("lead", None, TeammateRole::Lead),
            member("alarm", None, TeammateRole::Teammate),
            member("display", None, TeammateRole::Teammate),
            member("verifier", None, TeammateRole::Teammate),
        ];
        // R1 and R2 were done together; R1 also needed the display change, done before R2's check.
        let shared = timed_task(
            "i1",
            "[R1][R2] Shared table",
            "alarm",
            100,
            serde_json::json!({ "completed_at": 150 }),
        );
        let r1_display = timed_task(
            "i2",
            "[R1] Display",
            "display",
            120,
            serde_json::json!({ "completed_at": 400 }),
        );
        let r2_check = timed_task(
            "v2",
            "[R2] Check",
            "verifier",
            200,
            serde_json::json!({ "completed_at": 250, "handoff": passed_at("v2", 250) }),
        );
        let mut tasks = vec![shared, r1_display, r2_check];
        let items = requirement_items_by_key(&tasks, &agents);
        assert_eq!(
            items["R2"].stage,
            TeamRequirementStage::Done,
            "R1's planned work, created before R2's check began, does not reopen R2"
        );

        // R1 is corrected after R2 passed: the correction may change the shared table.
        tasks.push(timed_task(
            "i3",
            "[R1] Correct the table",
            "alarm",
            500,
            serde_json::json!({ "completed_at": 550 }),
        ));
        let items = requirement_items_by_key(&tasks, &agents);
        assert_eq!(items["R2"].stage, TeamRequirementStage::Verifying);
    }

    #[test]
    fn an_evaluation_before_the_change_is_planning_and_not_rework() {
        let leader = BTreeSet::from(["lead"]);
        let verifiers = BTreeSet::from(["verifier"]);
        let evaluation = sample_task(
            "t1",
            "[R3] Evaluate the alarm change",
            Some("alarm"),
            TaskStatus::Completed,
            Some(serde_json::json!({ "kind": "evaluate" })),
        );
        assert!(TeamTaskOrchestrationMeta::from_metadata(evaluation.metadata.as_ref()).is_evaluation());

        let planned = build_requirement_item(
            "b1",
            "R3",
            std::slice::from_ref(&evaluation),
            &leader,
            &verifiers,
            true,
            &[],
        );
        assert_eq!(planned.stage, TeamRequirementStage::Planning);
        assert_eq!(planned.rework_cycles, 0);
        assert_eq!(planned.title, "Evaluate the alarm change");

        // The same expert then gets the change itself: still no correction round.
        let change = sample_task(
            "t2",
            "[R3] Change the alarm",
            Some("alarm"),
            TaskStatus::InProgress,
            None,
        );
        let implementing = build_requirement_item("b1", "R3", &[evaluation, change], &leader, &verifiers, true, &[]);
        assert_eq!(implementing.stage, TeamRequirementStage::Implementing);
        assert_eq!(implementing.rework_cycles, 0);
        assert_eq!(
            implementing.title, "Change the alarm",
            "the card is named after the change"
        );
    }

    #[test]
    fn the_task_kind_survives_a_metadata_merge() {
        let meta = TeamTaskOrchestrationMeta {
            kind: Some(TASK_KIND_EVALUATE.to_owned()),
            ..Default::default()
        };
        let merged = meta.merge_into(Some(&serde_json::json!({ "other": 1 })));
        assert_eq!(merged["kind"], "evaluate");
        assert_eq!(merged["other"], 1);
        assert_eq!(requirement_keys_for("[R4][r5] Both", None), vec!["R4", "R5"]);
        assert_eq!(requirement_keys_for("[R4] Tagged", Some(" r7 ")), vec!["R7"]);
    }

    #[test]
    fn a_requirement_sent_back_is_named_after_the_correction() {
        let verifiers = BTreeSet::from(["verifier"]);
        let mut first = sample_task(
            "t1",
            "[R1] 实现欠压告警默认阈值1870 dV",
            Some("alarm"),
            TaskStatus::Completed,
            None,
        );
        first.created_at = 100;
        let mut check = sample_task("t2", "[R1] 复查欠压阈值", Some("verifier"), TaskStatus::Completed, None);
        check.created_at = 600;
        let mut correction = sample_task(
            "t3",
            "[R1] 修正欠压告警默认阈值为1860 dV",
            Some("alarm"),
            TaskStatus::Completed,
            None,
        );
        correction.created_at = 700;
        let tasks = vec![first, check, correction];
        let mut item = build_requirement_item("b1", "R1", &tasks, &BTreeSet::from(["lead"]), &verifiers, true, &[]);
        assert_eq!(item.title, "实现欠压告警默认阈值1870 dV");
        assert_eq!(
            title_after_send_back(&item, &tasks, &verifiers),
            None,
            "never sent back"
        );

        item.confirmation_rounds = serde_json::from_value(serde_json::json!([
            { "kind": "confirm", "picked": true, "exchanges": [], "answered_at": 50 },
            { "kind": "review", "picked": false, "exchanges": [], "answered_at": 500 }
        ]))
        .unwrap();
        assert_eq!(
            title_after_send_back(&item, &tasks, &verifiers).as_deref(),
            Some("修正欠压告警默认阈值为1860 dV"),
            "the verifier's recheck does not name the requirement"
        );
        assert_eq!(
            title_after_send_back(&item, &tasks[..2], &verifiers),
            None,
            "no correction yet"
        );
    }

    #[test]
    fn a_requirement_only_asked_about_is_planning_and_named_after_the_question() {
        let leader = BTreeSet::from(["lead"]);
        let verifiers = BTreeSet::new();
        let mut item = build_requirement_item("b1", "R6", &[], &leader, &verifiers, false, &[]);
        assert_eq!(item.stage, TeamRequirementStage::Planning, "no task is not done");

        let row = TeamRequirementConfirmationRow {
            team_id: "t1".into(),
            req_key: "R6".into(),
            rounds: 1,
            confirmed_at: None,
            rework_base: 0,
            record_json: serde_json::json!([{
                "kind": "confirm",
                "picked": false,
                "exchanges": [{ "question": "\n[R6] 开盖后液晶提示 OPEN，开盖状态由告警模块提供查询接口\n第二行", "answer": ["先不做查询接口"] }],
                "answered_at": 5
            }])
            .to_string(),
            accepted_at: Some(9),
            accepted_waived: true,
            reopened_at: None,
            created_at: 3,
            updated_at: 5,
        };
        apply_confirmation_row(&mut item, &row);
        assert_eq!(item.confirmation_rounds.len(), 1);
        assert_eq!(item.confirmation_rounds[0].exchanges[0].answer, vec!["先不做查询接口"]);
        assert_eq!((item.accepted_at, item.accepted_waived), (Some(9), true));
        assert_eq!(
            confirmation_title(&item),
            "开盖后液晶提示 OPEN，开盖状态由告警模块提供查询接口"
        );

        // The confirmation question comes last; a detail question before it does not name the card.
        item.confirmation_rounds[0].exchanges.insert(
            0,
            aionui_api_types::TeamConfirmationExchange {
                question: "现场旧表要不要一起改？".into(),
                answer: vec!["不改".into()],
            },
        );
        item.confirmation_rounds[0].exchanges[1].question = "R6：在显示屏上显示开盖次数。这样理解对吗？".into();
        assert_eq!(confirmation_title(&item), "在显示屏上显示开盖次数");

        item.confirmation_rounds[0].exchanges[1].question = "x".repeat(70);
        assert_eq!(confirmation_title(&item).chars().count(), CONFIRMATION_TITLE_MAX + 1);
        item.confirmation_rounds.clear();
        assert_eq!(confirmation_title(&item), "R6");
    }

    #[test]
    fn verify_kind_task_drives_verifying_and_done_without_a_verifier_named_member() {
        let agents = vec![
            member("lead", None, TeammateRole::Lead),
            member("alice", Some("woody-alarm-expert"), TeammateRole::Teammate),
            member("bob", Some("woody-display-expert"), TeammateRole::Teammate),
        ];
        assert!(agents.iter().all(|agent| !is_verifier_agent(agent)));

        let impl_done = timed_task(
            "i1",
            "[R1] Implement alarm",
            "alice",
            100,
            serde_json::json!({ "completed_at": 150 }),
        );
        let mut verify_pending = sample_task(
            "v1",
            "[R1] Verify alarm",
            Some("bob"),
            TaskStatus::Pending,
            Some(serde_json::json!({ "kind": TASK_KIND_VERIFY })),
        );
        verify_pending.created_at = 200;
        verify_pending.updated_at = 200;

        assert!(TeamTaskOrchestrationMeta::from_metadata(verify_pending.metadata.as_ref()).is_verification());
        assert!(is_verification_task(&verify_pending, &BTreeSet::new()));
        assert!(!is_work_task(
            &verify_pending,
            &BTreeSet::from(["lead"]),
            &BTreeSet::new()
        ));

        // While the verify-kind task is open, the requirement waits in Verifying.
        let items = requirement_items_by_key(&[impl_done.clone(), verify_pending.clone()], &agents);
        assert_eq!(items["R1"].stage, TeamRequirementStage::Verifying);

        // Once the verify-kind task gets a passed handoff, the requirement is Done.
        let verify_passed = timed_task(
            "v1",
            "[R1] Verify alarm",
            "bob",
            200,
            serde_json::json!({
                "kind": TASK_KIND_VERIFY,
                "completed_at": 250,
                "handoff": passed_at("v1", 250)
            }),
        );
        let items = requirement_items_by_key(&[impl_done.clone(), verify_passed.clone()], &agents);
        assert_eq!(items["R1"].stage, TeamRequirementStage::Done);

        // A later correction makes the earlier verify-kind pass stale -> Verifying again, even
        // though the team has no verifier-named member.
        let correction = timed_task(
            "i2",
            "[R1] Fix alarm",
            "alice",
            300,
            serde_json::json!({ "completed_at": 350 }),
        );
        let items = requirement_items_by_key(&[impl_done.clone(), verify_passed, correction], &agents);
        assert_eq!(items["R1"].stage, TeamRequirementStage::Verifying);

        // A changes_requested handoff on a verify-kind task marks Blocked with rework_cycles == 1.
        let verify_rejected = timed_task(
            "v2",
            "[R1] Verify alarm round 2",
            "bob",
            400,
            serde_json::json!({
                "kind": TASK_KIND_VERIFY,
                "completed_at": 450,
                "handoff": {
                    "task_id": "v2",
                    "status": "changes_requested",
                    "summary": "Edge case fails",
                    "submitted_at": 450
                }
            }),
        );
        let items = requirement_items_by_key(&[impl_done, verify_rejected], &agents);
        assert_eq!(items["R1"].stage, TeamRequirementStage::Blocked);
        assert_eq!(items["R1"].rework_cycles, 1);
    }
}
