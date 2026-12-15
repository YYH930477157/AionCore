//! The user's confirmation of team requirements (`R1`, `R2`, …) and the task gate built on it.
//!
//! The lead confirms requirements with `team_ask_user` and `confirm_requirements`: picking the
//! only option of the last question confirms, text alone asks for changes, and a second round
//! confirms whatever the answer. There is no third round. In a team with
//! `require_requirement_confirmation`, members get no task for a requirement that is not
//! confirmed, that is finished, or that went past the rework limit since the user confirmed it;
//! past the limit, one more confirmation allows as many correction cycles again.
//!
//! The engine keeps what the lead asked and what the user answered, and adds it to every member
//! task of the requirement, so members work from the user's own words. When the change is done,
//! the user accepts it or sends it back for changes.

use std::collections::{BTreeMap, HashMap, HashSet};

use aionui_api_types::{
    TeamConfirmationExchange, TeamConfirmationRound, TeamQuestionPrompt, TeamRequirementDecision, TeamRequirementItem,
    TeamRequirementStage,
};
use aionui_common::now_ms;
use aionui_db::models::TeamRequirementConfirmationRow;
use serde_json::{Value, json};

use crate::error::TeamError;
use crate::orchestration::{
    TeamTaskOrchestrationMeta, extract_task_requirement_keys, is_verifier_agent, requirement_items_by_key,
};
use crate::scheduler::TeammateManager;
use crate::service::TeamSessionService;
use crate::session::{AskReply, TeamSession, reply_result};
use crate::types::{TaskStatus, TeamAgent, TeamTask, TeammateRole};

const MAX_CONFIRM_KEYS: usize = 20;

/// The user's confirmation state of one requirement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequirementConfirmation {
    pub key: String,
    /// Confirmation rounds the lead asked.
    pub rounds: u32,
    pub confirmed_at: Option<i64>,
    /// The requirement's rework count when the user last confirmed it.
    pub rework_base: u32,
    /// The answered confirmation rounds, oldest first.
    pub record: Vec<TeamConfirmationRound>,
    pub accepted_at: Option<i64>,
    pub accepted_waived: bool,
    pub reopened_at: Option<i64>,
    pub created_at: i64,
}

impl RequirementConfirmation {
    fn new(key: &str, now: i64) -> Self {
        Self {
            key: key.to_owned(),
            rounds: 0,
            confirmed_at: None,
            rework_base: 0,
            record: Vec::new(),
            accepted_at: None,
            accepted_waived: false,
            reopened_at: None,
            created_at: now,
        }
    }

    fn from_row(row: TeamRequirementConfirmationRow) -> Self {
        Self {
            key: row.req_key,
            rounds: u32::try_from(row.rounds.max(0)).unwrap_or(u32::MAX),
            confirmed_at: row.confirmed_at,
            rework_base: u32::try_from(row.rework_base.max(0)).unwrap_or(u32::MAX),
            record: serde_json::from_str(&row.record_json).unwrap_or_default(),
            accepted_at: row.accepted_at,
            accepted_waived: row.accepted_waived,
            reopened_at: row.reopened_at,
            created_at: row.created_at,
        }
    }

    fn to_row(&self, team_id: &str, now: i64) -> TeamRequirementConfirmationRow {
        TeamRequirementConfirmationRow {
            team_id: team_id.to_owned(),
            req_key: self.key.clone(),
            rounds: i64::from(self.rounds),
            confirmed_at: self.confirmed_at,
            rework_base: i64::from(self.rework_base),
            record_json: serde_json::to_string(&self.record).unwrap_or_else(|_| "[]".to_owned()),
            accepted_at: self.accepted_at,
            accepted_waived: self.accepted_waived,
            reopened_at: self.reopened_at,
            created_at: self.created_at,
            updated_at: now,
        }
    }

    /// What the user confirmed, for the description of a member's task: the lead's questions
    /// and the user's answers, word for word. `None` before any answered round.
    pub fn brief(&self) -> Option<String> {
        if self.record.is_empty() {
            return None;
        }
        let mut lines = vec![
            String::new(),
            "---".to_owned(),
            format!(
                "{BRIEF_MARKER} {} (added by the engine: the lead's questions and the user's answers, word for word; \
                 where the task text above disagrees, follow the user's answers, and where a later round differs \
                 from an earlier one, follow the later round):",
                self.key
            ),
        ];
        for (index, round) in self.record.iter().enumerate() {
            let label = match round.kind.as_str() {
                ROUND_KIND_CONTINUE => "continue after the correction limit",
                ROUND_KIND_REVIEW => "the user reviewed the finished change and sent it back",
                _ => "confirmation",
            };
            lines.push(format!("Round {} ({label}):", index + 1));
            if round.kind == ROUND_KIND_REVIEW {
                for exchange in &round.exchanges {
                    let wanted = clip(&exchange.answer.join(" / "), BRIEF_TEXT_MAX);
                    lines.push(format!("- User asked for: {wanted}"));
                }
                continue;
            }
            for exchange in &round.exchanges {
                lines.push(format!("- Asked: {}", clip(&exchange.question, BRIEF_TEXT_MAX)));
                let answer = if exchange.answer.is_empty() {
                    "(no answer)".to_owned()
                } else {
                    clip(&exchange.answer.join(" / "), BRIEF_TEXT_MAX)
                };
                lines.push(format!("  User: {answer}"));
            }
        }
        Some(lines.join("\n"))
    }
}

/// Starts the confirmation block the engine adds to a member's task description.
pub const BRIEF_MARKER: &str = "User-confirmed requirement";
const ROUND_KIND_CONFIRM: &str = "confirm";
const ROUND_KIND_CONTINUE: &str = "continue";
/// A round the user added when sending the finished change back: what should change.
pub(crate) const ROUND_KIND_REVIEW: &str = "review";
const REVIEW_QUESTION: &str = "The user reviewed the finished change: what should change?";
const BRIEF_TEXT_MAX: usize = 1200;

fn clip(text: &str, max_chars: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let kept: String = text.chars().take(max_chars).collect();
    format!("{kept}…")
}

/// The answered round of one confirmation call.
fn answered_round(
    round: ConfirmRound,
    asked: &[TeamQuestionPrompt],
    answers: &[Vec<String>],
    picked: bool,
    now: i64,
) -> TeamConfirmationRound {
    let kind = if round == ConfirmRound::Continue {
        ROUND_KIND_CONTINUE
    } else {
        ROUND_KIND_CONFIRM
    };
    TeamConfirmationRound {
        kind: kind.to_owned(),
        picked,
        exchanges: asked
            .iter()
            .enumerate()
            .map(|(index, prompt)| TeamConfirmationExchange {
                question: prompt.question.clone(),
                answer: answers.get(index).cloned().unwrap_or_default(),
            })
            .collect(),
        answered_at: now,
    }
}

/// What one confirmation call asks for a requirement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmRound {
    /// The first round: only the pick confirms.
    First,
    /// The second and last round: any answer confirms.
    Second,
    /// Past the rework limit: the pick allows as many correction cycles again.
    Continue,
}

/// Everything the gate decides on for one team.
#[derive(Debug, Clone, Default)]
pub struct GateState {
    pub confirmations: HashMap<String, RequirementConfirmation>,
    pub items: BTreeMap<String, TeamRequirementItem>,
    /// The rework limit the gate enforces; `None` when the gate is off or has no limit.
    pub rework_limit: Option<u32>,
    /// Whether the team has a verifier, whose pass a requirement needs to be done.
    pub has_verifier: bool,
    /// Requirements that have at least one `verify`-kind task, even without a verifier agent.
    pub verified_requirements: HashSet<String>,
}

impl GateState {
    fn has_verifier_for(&self, key: &str) -> bool {
        self.has_verifier || self.verified_requirements.contains(key)
    }
    /// The next requirement number no task and no confirmation uses yet.
    pub fn next_free_key(&self) -> String {
        let highest = self
            .items
            .keys()
            .chain(self.confirmations.keys())
            .filter_map(|key| key.strip_prefix('R').and_then(|n| n.parse::<u32>().ok()))
            .max()
            .unwrap_or(0);
        format!("R{}", highest.saturating_add(1))
    }

    fn is_confirmed(&self, key: &str) -> bool {
        self.confirmations
            .get(key)
            .is_some_and(|confirmation| confirmation.confirmed_at.is_some())
    }

    /// Accepted by the user, or done and not sent back for changes.
    fn is_finished(&self, key: &str) -> bool {
        let confirmation = self.confirmations.get(key);
        if confirmation.is_some_and(|c| c.accepted_at.is_some()) {
            return true;
        }
        if confirmation.is_some_and(|c| c.reopened_at.is_some()) {
            return false;
        }
        self.items
            .get(key)
            .is_some_and(|item| item.stage == TeamRequirementStage::Done)
    }

    fn rework_cycles(&self, key: &str) -> u32 {
        self.items.get(key).map_or(0, |item| item.rework_cycles)
    }

    /// `(cycles since the confirmation, limit)` when the requirement went past the limit.
    fn over_rework_limit(&self, key: &str) -> Option<(u32, u32)> {
        let limit = self.rework_limit?;
        let base = self.confirmations.get(key).map_or(0, |c| c.rework_base);
        let cycles = self.rework_cycles(key).saturating_sub(base);
        (cycles > limit).then_some((cycles, limit))
    }

    fn finished_note(&self, key: &str) -> String {
        format!(
            "{key} is finished: all its tasks are done. A new or changed requirement takes a new number, {}, \
             and its own confirmation; a task that changes no project file can go without a requirement number.",
            self.next_free_key()
        )
    }
}

/// Trims, upper-cases and de-duplicates requirement numbers; refuses anything that is not `R<n>`.
pub fn normalize_requirement_keys(raw: &[String]) -> Result<Vec<String>, String> {
    let mut keys: Vec<String> = Vec::new();
    for value in raw {
        let key = value.trim().to_ascii_uppercase();
        let valid = key
            .strip_prefix('R')
            .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
        if !valid {
            return Err(format!(
                "confirm_requirements takes requirement numbers such as R1; \"{}\" is not one. Nothing was asked.",
                value.trim()
            ));
        }
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    if keys.len() > MAX_CONFIRM_KEYS {
        return Err(format!(
            "confirm_requirements accepts at most {MAX_CONFIRM_KEYS} requirements per call. Nothing was asked."
        ));
    }
    Ok(keys)
}

/// Why the questions cannot carry a confirmation, if they cannot: the last question needs
/// exactly one option (the confirmation) and must not allow several picks.
pub fn confirm_question_error(questions: &[TeamQuestionPrompt]) -> Option<String> {
    let last = questions.last()?;
    let options = last.options.iter().filter(|o| !o.label.trim().is_empty()).count();
    (options != 1 || last.multiple).then(|| {
        "With confirm_requirements, the last question asks whether your understanding is right and has \
         exactly one option meaning confirmed (for example \"Confirmed, go ahead\"), with multiple off; the \
         user types any change in the text field. Nothing was asked."
            .to_owned()
    })
}

/// Decides the round each requirement of a confirmation call is in, or why the call is refused.
pub fn plan_confirmation(state: &GateState, keys: &[String]) -> Result<Vec<(String, ConfirmRound)>, String> {
    let mut plan = Vec::new();
    let mut refusals = Vec::new();
    for key in keys {
        if state.is_finished(key) {
            refusals.push(state.finished_note(key));
            continue;
        }
        match state.confirmations.get(key) {
            Some(confirmation) if confirmation.confirmed_at.is_some() => {
                if state.over_rework_limit(key).is_some() {
                    plan.push((key.clone(), ConfirmRound::Continue));
                } else {
                    refusals.push(format!(
                        "{key} is already confirmed; there is no further confirmation round. Ask what the \
                         confirmed requirement leaves open without confirm_requirements, or decide it and record \
                         the assumption."
                    ));
                }
            }
            Some(confirmation) if confirmation.rounds >= 1 => plan.push((key.clone(), ConfirmRound::Second)),
            _ => plan.push((key.clone(), ConfirmRound::First)),
        }
    }
    if refusals.is_empty() {
        Ok(plan)
    } else {
        Err(format!("{} Nothing was asked.", refusals.join(" ")))
    }
}

/// What a confirmation call ended with.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfirmationOutcome {
    /// Confirmed by this answer.
    pub confirmed: Vec<String>,
    /// First round answered without the pick: the user wants changes.
    pub pending: Vec<String>,
    /// Past the rework limit and allowed to go on.
    pub continued: Vec<String>,
    /// Past the rework limit and not allowed to go on.
    pub stopped: Vec<String>,
}

impl ConfirmationOutcome {
    fn to_json(&self) -> Value {
        json!({
            "confirmed": self.confirmed,
            "needs_second_round": self.pending,
            "continued": self.continued,
            "not_continued": self.stopped,
        })
    }

    /// Sentences for the lead, appended to the tool result summary.
    fn note(&self, rework_limit: Option<u32>) -> String {
        let quoted = |keys: &[String]| {
            keys.iter()
                .map(|key| format!("\"{key}\""))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut parts = Vec::new();
        if !self.confirmed.is_empty() {
            parts.push(format!(
                "The engine recorded {} as confirmed by the user: go on without asking the user to confirm again, \
                 and apply any text the user wrote as corrections.",
                self.confirmed.join(", ")
            ));
        }
        if !self.pending.is_empty() {
            parts.push(format!(
                "{} is not confirmed yet: the user answered without picking the confirmation, so the user wants \
                 changes. Correct your understanding and ask once more with confirm_requirements [{}]; any answer \
                 to that round confirms, and there is no third round.",
                self.pending.join(", "),
                quoted(&self.pending)
            ));
        }
        if !self.continued.is_empty() {
            let cycles = rework_limit.map_or_else(|| "more".to_owned(), |limit| limit.to_string());
            parts.push(format!(
                "The user allowed {} to go on: up to {cycles} more correction cycles.",
                self.continued.join(", ")
            ));
        }
        if !self.stopped.is_empty() {
            parts.push(format!(
                "The user did not allow more corrections for {}: report what remains and wait for the user.",
                self.stopped.join(", ")
            ));
        }
        parts.join(" ")
    }
}

/// Applies the user's answer to a confirmation call: the changed confirmations and the outcome.
pub fn apply_confirmation(
    state: &GateState,
    plan: &[(String, ConfirmRound)],
    picked: bool,
    now: i64,
) -> (Vec<RequirementConfirmation>, ConfirmationOutcome) {
    let mut updates = Vec::new();
    let mut outcome = ConfirmationOutcome::default();
    for (key, round) in plan {
        let mut confirmation = state
            .confirmations
            .get(key)
            .cloned()
            .unwrap_or_else(|| RequirementConfirmation::new(key, now));
        let cycles = state.rework_cycles(key);
        match round {
            ConfirmRound::First if picked => {
                confirmation.rounds = 1;
                confirmation.confirmed_at = Some(now);
                confirmation.rework_base = cycles;
                outcome.confirmed.push(key.clone());
            }
            ConfirmRound::First => {
                confirmation.rounds = 1;
                confirmation.confirmed_at = None;
                outcome.pending.push(key.clone());
            }
            ConfirmRound::Second => {
                confirmation.rounds = confirmation.rounds.saturating_add(1).max(2);
                confirmation.confirmed_at = Some(now);
                confirmation.rework_base = cycles;
                outcome.confirmed.push(key.clone());
            }
            ConfirmRound::Continue if picked => {
                confirmation.rework_base = cycles;
                outcome.continued.push(key.clone());
            }
            ConfirmRound::Continue => {
                outcome.stopped.push(key.clone());
                continue;
            }
        }
        updates.push(confirmation);
    }
    (updates, outcome)
}

/// Whether members may get a task for `keys`; the refusal tells the lead what to do instead.
pub fn check_task_gate(state: &GateState, keys: &[String]) -> Result<(), String> {
    for key in keys {
        if state.is_finished(key) {
            let accepted = state.confirmations.get(key).is_some_and(|c| c.accepted_at.is_some());
            let verdict_hint = if accepted || !state.has_verifier_for(key) {
                ""
            } else {
                " If the verifier asked for changes only in a message, record that verdict first: call \
                 team_submit_handoff on the verification task with status changes_requested, then assign the \
                 correction."
            };
            return Err(format!(
                "{}{verdict_hint} The task was not assigned.",
                state.finished_note(key)
            ));
        }
        if !state.is_confirmed(key) {
            return Err(format!(
                "{key} is not confirmed by the user, so no member gets a task for it yet. Confirm it first: call \
                 team_ask_user with confirm_requirements [\"{key}\"] and, as the last question, whether your \
                 understanding is right, with one option meaning confirmed. The task was not assigned."
            ));
        }
        if let Some((cycles, limit)) = state.over_rework_limit(key) {
            return Err(format!(
                "{key} has gone through {cycles} correction cycles since the user confirmed it; the team's limit is \
                 {limit}. Report the remaining findings to the user and end your turn. To go on, ask the user with \
                 team_ask_user and confirm_requirements [\"{key}\"], the last question with one option meaning \
                 continue; a pick allows {limit} more cycles. The task was not assigned."
            ));
        }
    }
    Ok(())
}

fn gate_enabled(service: &TeamSessionService, team_id: &str) -> bool {
    service
        .governance()
        .guardrails_for(team_id)
        .require_requirement_confirmation
        == Some(true)
}

async fn load_gate_state(
    service: &TeamSessionService,
    user_id: &str,
    team_id: &str,
    tasks: &[TeamTask],
    agents: &[TeamAgent],
) -> Result<GateState, TeamError> {
    let rows = service.repo().list_requirement_confirmations(user_id, team_id).await?;
    let rework_limit = if gate_enabled(service, team_id) {
        service
            .governance()
            .guardrails_for(team_id)
            .max_rework_cycles
            .filter(|&limit| limit > 0)
    } else {
        None
    };
    let verified_requirements = tasks
        .iter()
        .filter(|task| task.status != TaskStatus::Deleted)
        .filter(|task| TeamTaskOrchestrationMeta::from_metadata(task.metadata.as_ref()).is_verification())
        .flat_map(extract_task_requirement_keys)
        .collect();
    Ok(GateState {
        confirmations: rows
            .into_iter()
            .map(RequirementConfirmation::from_row)
            .map(|confirmation| (confirmation.key.clone(), confirmation))
            .collect(),
        items: requirement_items_by_key(tasks, agents),
        rework_limit,
        has_verifier: agents.iter().any(is_verifier_agent),
        verified_requirements,
    })
}

/// Refuses to give `owner` a task for `keys` when the team requires confirmed requirements and
/// one of them is not ready. Tasks of the lead and tasks without a requirement are not gated.
/// Returns what the user confirmed for `keys`, for the member's task description.
pub(crate) async fn check_task_assignment(
    service: &TeamSessionService,
    scheduler: &TeammateManager,
    team_id: &str,
    owner: Option<&str>,
    keys: &[String],
) -> Result<Option<String>, String> {
    let Some(owner) = owner.map(str::trim).filter(|owner| !owner.is_empty()) else {
        return Ok(None);
    };
    if keys.is_empty() || !gate_enabled(service, team_id) {
        return Ok(None);
    }
    let agents = scheduler.list_agents().await;
    if agents
        .iter()
        .any(|agent| agent.slot_id == owner && agent.role == TeammateRole::Lead)
    {
        return Ok(None);
    }
    let unchecked = |error: TeamError| {
        format!("Could not check the requirement confirmation ({error}); the task was not assigned. Try again.")
    };
    let tasks = scheduler.list_tasks().await.map_err(unchecked)?;
    let user_id = service.team_owner_user_id(team_id).await.map_err(unchecked)?;
    let state = load_gate_state(service, &user_id, team_id, &tasks, &agents)
        .await
        .map_err(unchecked)?;
    check_task_gate(&state, keys)?;
    let briefs: Vec<String> = keys
        .iter()
        .filter_map(|key| state.confirmations.get(key))
        .filter_map(RequirementConfirmation::brief)
        .collect();
    Ok((!briefs.is_empty()).then(|| briefs.join("\n")))
}

/// `description` with the confirmation brief appended once.
pub fn with_brief(description: Option<&str>, brief: &str) -> String {
    let description = description.unwrap_or_default();
    if description.contains(BRIEF_MARKER) {
        return description.to_owned();
    }
    format!("{}{brief}", description.trim_end())
}

/// Confirmed requirements the lead left without work: nothing is open and there is no
/// implementation task, or the user sent the change back and no task came after. Each comes
/// with its task count, which changes once the lead acts.
pub fn unplanned_requirements(state: &GateState, tasks: &[TeamTask]) -> Vec<(String, usize)> {
    let mut unplanned = Vec::new();
    for (key, confirmation) in &state.confirmations {
        if confirmation.confirmed_at.is_none() || state.is_finished(key) {
            continue;
        }
        let own: Vec<&TeamTask> = tasks
            .iter()
            .filter(|task| task.status != TaskStatus::Deleted && extract_task_requirement_keys(task).contains(key))
            .collect();
        if own
            .iter()
            .any(|task| matches!(task.status, TaskStatus::Pending | TaskStatus::InProgress))
        {
            continue;
        }
        let implemented = own.iter().any(|task| {
            let meta = TeamTaskOrchestrationMeta::from_metadata(task.metadata.as_ref());
            !meta.is_evaluation() && !meta.is_verification()
        });
        let rework_waiting = confirmation
            .reopened_at
            .is_some_and(|at| !own.iter().any(|task| task.created_at >= at));
        if !implemented || rework_waiting {
            unplanned.push((key.clone(), own.len()));
        }
    }
    unplanned.sort();
    unplanned
}

/// Requirements a team can work on unattended, with their titles, in number order: confirmed by
/// the user, not accepted, and not finished and waiting for the user's review. One the user sent
/// back counts until a correction task has been created and everything is done again.
pub fn night_work(state: &GateState, tasks: &[TeamTask]) -> Vec<(String, String)> {
    let mut work: Vec<(u32, String, String)> = Vec::new();
    for (key, confirmation) in &state.confirmations {
        if confirmation.confirmed_at.is_none() || confirmation.accepted_at.is_some() {
            continue;
        }
        let item = state.items.get(key);
        let done = item.is_some_and(|item| item.stage == TeamRequirementStage::Done);
        let corrected = confirmation.reopened_at.is_none_or(|at| {
            tasks
                .iter()
                .any(|task| task.created_at >= at && extract_task_requirement_keys(task).contains(key))
        });
        if done && corrected {
            continue;
        }
        let title = item
            .map(|item| item.title.trim().to_owned())
            .filter(|title| !title.is_empty())
            .or_else(|| {
                confirmation
                    .record
                    .iter()
                    .flat_map(|round| round.exchanges.iter())
                    .map(|exchange| exchange.question.trim())
                    .find(|question| !question.is_empty())
                    .map(|question| question.chars().take(80).collect())
            })
            .unwrap_or_default();
        let number = key.strip_prefix('R').and_then(|n| n.parse().ok()).unwrap_or(u32::MAX);
        work.push((number, key.clone(), title));
    }
    work.sort();
    work.into_iter().map(|(_, key, title)| (key, title)).collect()
}

/// [`night_work`] of a team; empty without the gate, which is what confirms requirements.
pub(crate) async fn night_work_for_team(
    service: &TeamSessionService,
    user_id: &str,
    team_id: &str,
    tasks: &[TeamTask],
    agents: &[TeamAgent],
) -> Result<Vec<(String, String)>, TeamError> {
    if !gate_enabled(service, team_id) {
        return Ok(Vec::new());
    }
    let state = load_gate_state(service, user_id, team_id, tasks, agents).await?;
    Ok(night_work(&state, tasks))
}

/// [`unplanned_requirements`] of a team with the gate on; empty without the gate.
pub(crate) async fn unplanned_for_team(
    service: &TeamSessionService,
    user_id: &str,
    team_id: &str,
    tasks: &[TeamTask],
    agents: &[TeamAgent],
) -> Result<Vec<(String, usize)>, TeamError> {
    if !gate_enabled(service, team_id) {
        return Ok(Vec::new());
    }
    let state = load_gate_state(service, user_id, team_id, tasks, agents).await?;
    Ok(unplanned_requirements(&state, tasks))
}

/// The lead's reminder of requirements left without work.
pub fn unplanned_note(keys: &[String]) -> String {
    format!(
        "Requirement check by the engine: {} confirmed by the user but nothing is being done for it: no task is \
         open, and there is no implementation task (or the user sent the change back and no correction task \
         followed). Create the implementation or correction task now, with the requirement number in the subject. \
         If no change is needed, tell the user why in your reply.",
        if keys.len() == 1 {
            format!("{} is", keys[0])
        } else {
            format!("{} are", keys.join(", "))
        }
    )
}

/// Why the user's decision on `key` cannot be recorded, if it cannot. A plain acceptance needs
/// the requirement done: all its tasks completed and, in a team with a verifier, a pass that
/// covers its latest change. Accepting anyway stays open as a waiver.
pub fn review_refusal(state: &GateState, key: &str, decision: TeamRequirementDecision) -> Option<String> {
    let Some(item) = state.items.get(key) else {
        return Some(format!("{key} has no tasks to review"));
    };
    (decision == TeamRequirementDecision::Accept && item.stage != TeamRequirementStage::Done).then(|| {
        let missing = if state.has_verifier_for(key) {
            "no passing check covers its latest change"
        } else {
            "some of its tasks are still open or blocked"
        };
        format!("{key} is not done yet: {missing}. Send it back for changes, or accept it anyway.")
    })
}

/// Applies the user's review of a finished requirement to its confirmation. When the user sends
/// it back with a note, the note joins the record, so the correction task's brief carries the
/// user's latest words rather than only the confirmation they replace.
pub fn apply_review(
    state: &GateState,
    key: &str,
    decision: TeamRequirementDecision,
    note: Option<&str>,
    now: i64,
) -> RequirementConfirmation {
    let mut confirmation = state
        .confirmations
        .get(key)
        .cloned()
        .unwrap_or_else(|| RequirementConfirmation::new(key, now));
    match decision {
        TeamRequirementDecision::Accept | TeamRequirementDecision::Waive => {
            confirmation.accepted_at = Some(now);
            confirmation.accepted_waived = decision == TeamRequirementDecision::Waive;
            confirmation.reopened_at = None;
        }
        TeamRequirementDecision::Changes => {
            confirmation.accepted_at = None;
            confirmation.accepted_waived = false;
            confirmation.reopened_at = Some(now);
            // The user asked for this round, so it does not count against the limit.
            confirmation.rework_base = state.rework_cycles(key);
            if let Some(note) = note.map(str::trim).filter(|note| !note.is_empty()) {
                confirmation.record.push(TeamConfirmationRound {
                    kind: ROUND_KIND_REVIEW.to_owned(),
                    picked: false,
                    exchanges: vec![TeamConfirmationExchange {
                        question: REVIEW_QUESTION.to_owned(),
                        answer: vec![note.to_owned()],
                    }],
                    answered_at: now,
                });
            }
        }
    }
    confirmation
}

/// The lead's notice when the user sends a requirement back for changes.
pub fn changes_note(key: &str, note: Option<&str>) -> String {
    match note.map(str::trim).filter(|note| !note.is_empty()) {
        Some(note) => format!(
            "The user reviewed {key} and sent it back for changes. The user wrote: \"{note}\". Create a correction \
             task with [{key}] in the subject for the member who owns the change; the user allowed this round, so \
             the correction limit counts from here. When it is done and checked, the user reviews {key} again."
        ),
        None => format!(
            "The user reviewed {key} and sent it back for changes without saying what should change. Ask the user \
             with team_ask_user what should change, then create a correction task with [{key}] in the subject."
        ),
    }
}

/// The user's decision on a requirement: records it and, for changes, tells the lead.
pub(crate) async fn review_requirement(
    service: &TeamSessionService,
    session: &TeamSession,
    team_id: &str,
    raw_key: &str,
    decision: TeamRequirementDecision,
    note: Option<&str>,
) -> Result<(), TeamError> {
    let key = normalize_requirement_keys(&[raw_key.to_owned()])
        .map_err(TeamError::InvalidRequest)?
        .into_iter()
        .next()
        .ok_or_else(|| TeamError::InvalidRequest("a requirement number is required".into()))?;
    let user_id = session.user_id().to_owned();
    let scheduler = session.scheduler();
    let agents = scheduler.list_agents().await;
    let tasks = scheduler.list_tasks().await?;
    let state = load_gate_state(service, &user_id, team_id, &tasks, &agents).await?;
    if let Some(refusal) = review_refusal(&state, &key, decision) {
        return Err(TeamError::InvalidRequest(refusal));
    }
    let now = now_ms();
    let confirmation = apply_review(&state, &key, decision, note, now);
    service
        .repo()
        .upsert_requirement_confirmation(&user_id, &confirmation.to_row(team_id, now))
        .await?;
    if decision == TeamRequirementDecision::Changes {
        session.notify_leader_requirement(&changes_note(&key, note)).await?;
    }
    service.sync_batches_best_effort(team_id).await;
    Ok(())
}

/// `team_ask_user` with `confirm_requirements`: asks, records the user's confirmation and adds
/// the outcome to the tool result.
pub(crate) async fn ask_user_confirming(
    service: &TeamSessionService,
    session: &TeamSession,
    team_id: &str,
    slot_id: &str,
    questions: Vec<TeamQuestionPrompt>,
    raw_keys: Vec<String>,
) -> Result<String, TeamError> {
    let keys = normalize_requirement_keys(&raw_keys).map_err(TeamError::InvalidRequest)?;
    if let Some(error) = confirm_question_error(&questions) {
        return Err(TeamError::InvalidRequest(error));
    }
    let user_id = session.user_id().to_owned();
    let scheduler = session.scheduler();
    let agents = scheduler.list_agents().await;
    let tasks = scheduler.list_tasks().await?;
    let state = load_gate_state(service, &user_id, team_id, &tasks, &agents).await?;
    let plan = plan_confirmation(&state, &keys).map_err(TeamError::InvalidRequest)?;

    let (asked, reply) = session.ask_user_raw(slot_id, questions, keys).await?;
    let mut result = reply_result(&asked, &reply);
    let AskReply::Answered(answers) = &reply else {
        return Ok(result.to_string());
    };
    let confirm_index = asked.len().saturating_sub(1);
    let confirm_label = asked
        .last()
        .and_then(|question| question.options.first())
        .map(|option| option.label.as_str())
        .unwrap_or_default();
    let picked = answers
        .get(confirm_index)
        .is_some_and(|answer| answer.iter().any(|value| value == confirm_label));

    // The team kept working while the user read the questions: decide on its current state.
    let tasks = scheduler.list_tasks().await?;
    let state = load_gate_state(service, &user_id, team_id, &tasks, &agents).await?;
    let now = now_ms();
    let (mut updates, outcome) = apply_confirmation(&state, &plan, picked, now);
    for confirmation in &mut updates {
        let round = plan
            .iter()
            .find(|(key, _)| *key == confirmation.key)
            .map_or(ConfirmRound::First, |&(_, round)| round);
        confirmation
            .record
            .push(answered_round(round, &asked, answers, picked, now));
    }
    for confirmation in &updates {
        service
            .repo()
            .upsert_requirement_confirmation(&user_id, &confirmation.to_row(team_id, now))
            .await?;
    }
    let note = outcome.note(state.rework_limit);
    result["confirmation"] = outcome.to_json();
    if let Some(summary) = result.get("summary").and_then(Value::as_str) {
        result["summary"] = Value::String(format!("{summary} {note}"));
    }
    service.sync_batches_best_effort(team_id).await;
    Ok(result.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use aionui_api_types::TeamQuestionOption;

    fn item(key: &str, stage: TeamRequirementStage, rework_cycles: u32) -> TeamRequirementItem {
        TeamRequirementItem {
            id: key.into(),
            batch_id: String::new(),
            key: key.into(),
            title: key.into(),
            stage,
            owner_slots: Vec::new(),
            rework_cycles,
            task_ids: Vec::new(),
            handoffs: Vec::new(),
            resource_locks: Vec::new(),
            confirmed_at: None,
            confirmation_rounds: Vec::new(),
            accepted_at: None,
            accepted_waived: false,
            reopened_at: None,
            created_at: 0,
            updated_at: 0,
        }
    }

    fn confirmation(key: &str, rounds: u32, confirmed_at: Option<i64>, rework_base: u32) -> RequirementConfirmation {
        RequirementConfirmation {
            key: key.into(),
            rounds,
            confirmed_at,
            rework_base,
            record: Vec::new(),
            accepted_at: None,
            accepted_waived: false,
            reopened_at: None,
            created_at: 1,
        }
    }

    fn state(
        confirmations: Vec<RequirementConfirmation>,
        items: Vec<TeamRequirementItem>,
        rework_limit: Option<u32>,
    ) -> GateState {
        GateState {
            confirmations: confirmations.into_iter().map(|c| (c.key.clone(), c)).collect(),
            items: items.into_iter().map(|i| (i.key.clone(), i)).collect(),
            rework_limit,
            has_verifier: true,
            verified_requirements: HashSet::new(),
        }
    }

    fn keys(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| (*v).to_owned()).collect()
    }

    fn prompt(options: &[&str], multiple: bool) -> TeamQuestionPrompt {
        TeamQuestionPrompt {
            question: "Is this right?".into(),
            header: String::new(),
            options: options
                .iter()
                .map(|label| TeamQuestionOption {
                    label: (*label).into(),
                    description: String::new(),
                })
                .collect(),
            multiple,
        }
    }

    #[test]
    fn keys_are_normalized_and_anything_else_is_refused() {
        assert_eq!(
            normalize_requirement_keys(&keys(&[" r2", "R1", "R2"])).unwrap(),
            keys(&["R2", "R1"])
        );
        assert!(normalize_requirement_keys(&keys(&["R"])).is_err());
        assert!(normalize_requirement_keys(&keys(&["Req1"])).is_err());
        assert!(normalize_requirement_keys(&keys(&["R1a"])).is_err());
    }

    #[test]
    fn the_last_question_must_offer_exactly_one_option() {
        assert!(confirm_question_error(&[prompt(&["Confirmed, go ahead"], false)]).is_none());
        assert!(confirm_question_error(&[prompt(&["A", "B"], false), prompt(&["Confirmed"], false)]).is_none());
        assert!(confirm_question_error(&[prompt(&["Yes", "No"], false)]).is_some());
        assert!(confirm_question_error(&[prompt(&[], false)]).is_some());
        assert!(confirm_question_error(&[prompt(&["Confirmed"], true)]).is_some());
    }

    #[test]
    fn the_pick_confirms_and_text_alone_needs_a_second_round() {
        let empty = state(Vec::new(), Vec::new(), None);
        let plan = plan_confirmation(&empty, &keys(&["R1"])).unwrap();
        assert_eq!(plan, vec![("R1".to_owned(), ConfirmRound::First)]);

        let (updates, outcome) = apply_confirmation(&empty, &plan, true, 50);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].rounds, 1);
        assert_eq!(updates[0].confirmed_at, Some(50));
        assert_eq!(updates[0].created_at, 50);
        assert_eq!(outcome.confirmed, keys(&["R1"]));

        let (updates, outcome) = apply_confirmation(&empty, &plan, false, 50);
        assert_eq!(updates[0].rounds, 1);
        assert_eq!(updates[0].confirmed_at, None);
        assert_eq!(outcome.pending, keys(&["R1"]));
        assert!(outcome.note(None).contains("ask once more"));
    }

    #[test]
    fn any_answer_to_the_second_round_confirms_and_there_is_no_third() {
        let after_text = state(vec![confirmation("R1", 1, None, 0)], Vec::new(), None);
        let plan = plan_confirmation(&after_text, &keys(&["R1"])).unwrap();
        assert_eq!(plan, vec![("R1".to_owned(), ConfirmRound::Second)]);
        let (updates, outcome) = apply_confirmation(&after_text, &plan, false, 80);
        assert_eq!(updates[0].rounds, 2);
        assert_eq!(updates[0].confirmed_at, Some(80));
        assert_eq!(outcome.confirmed, keys(&["R1"]));

        let confirmed = state(vec![confirmation("R1", 2, Some(80), 0)], Vec::new(), None);
        let refused = plan_confirmation(&confirmed, &keys(&["R1"])).unwrap_err();
        assert!(refused.contains("already confirmed"), "{refused}");
    }

    #[test]
    fn one_refused_requirement_refuses_the_whole_call() {
        let mixed = state(vec![confirmation("R1", 1, Some(5), 0)], Vec::new(), None);
        assert!(plan_confirmation(&mixed, &keys(&["R2", "R1"])).is_err());
    }

    #[test]
    fn members_get_tasks_only_for_confirmed_requirements() {
        let gate = state(
            vec![confirmation("R1", 1, Some(5), 0), confirmation("R2", 1, None, 0)],
            vec![item("R1", TeamRequirementStage::Implementing, 0)],
            Some(2),
        );
        assert!(check_task_gate(&gate, &keys(&["R1"])).is_ok());
        let refused = check_task_gate(&gate, &keys(&["R1", "R2"])).unwrap_err();
        assert!(refused.contains("R2 is not confirmed"), "{refused}");
        assert!(check_task_gate(&gate, &keys(&["R3"])).is_err());
        assert!(check_task_gate(&gate, &[]).is_ok());
    }

    #[test]
    fn a_finished_requirement_points_to_the_next_free_number() {
        let gate = state(
            vec![confirmation("R1", 1, Some(5), 0), confirmation("R4", 1, None, 0)],
            vec![item("R1", TeamRequirementStage::Done, 0)],
            None,
        );
        let refused = check_task_gate(&gate, &keys(&["R1"])).unwrap_err();
        assert!(refused.contains("R5"), "{refused}");
        let refused = plan_confirmation(&gate, &keys(&["R1"])).unwrap_err();
        assert!(refused.contains("is finished"), "{refused}");
    }

    #[test]
    fn past_the_rework_limit_the_user_allows_more_cycles() {
        let over = state(
            vec![confirmation("R1", 1, Some(5), 0)],
            vec![item("R1", TeamRequirementStage::Blocked, 3)],
            Some(2),
        );
        let refused = check_task_gate(&over, &keys(&["R1"])).unwrap_err();
        assert!(refused.contains("3 correction cycles"), "{refused}");

        let plan = plan_confirmation(&over, &keys(&["R1"])).unwrap();
        assert_eq!(plan, vec![("R1".to_owned(), ConfirmRound::Continue)]);
        let (updates, outcome) = apply_confirmation(&over, &plan, true, 90);
        assert_eq!(updates[0].rework_base, 3);
        assert_eq!(updates[0].confirmed_at, Some(5));
        assert_eq!(outcome.continued, keys(&["R1"]));

        let continued = state(updates, vec![item("R1", TeamRequirementStage::Blocked, 3)], Some(2));
        assert!(check_task_gate(&continued, &keys(&["R1"])).is_ok());

        let (updates, outcome) = apply_confirmation(&over, &plan, false, 90);
        assert!(updates.is_empty());
        assert_eq!(outcome.stopped, keys(&["R1"]));
    }

    #[test]
    fn without_a_limit_rework_never_blocks() {
        let gate = state(
            vec![confirmation("R1", 1, Some(5), 0)],
            vec![item("R1", TeamRequirementStage::Blocked, 9)],
            None,
        );
        assert!(check_task_gate(&gate, &keys(&["R1"])).is_ok());
    }

    #[test]
    fn next_free_key_counts_tasks_and_confirmations() {
        let gate = state(
            vec![confirmation("R7", 1, None, 0)],
            vec![item("R2", TeamRequirementStage::Done, 0)],
            None,
        );
        assert_eq!(gate.next_free_key(), "R8");
        assert_eq!(GateState::default().next_free_key(), "R1");
    }

    fn gate_task(id: &str, subject: &str, kind: Option<&str>, status: TaskStatus, created_at: i64) -> TeamTask {
        TeamTask {
            id: id.into(),
            team_id: "team-1".into(),
            subject: subject.into(),
            description: None,
            status,
            owner: Some("slot-alarm".into()),
            blocked_by: vec![],
            blocks: vec![],
            metadata: kind.map(|kind| json!({ "kind": kind })),
            created_at,
            updated_at: created_at,
        }
    }

    #[test]
    fn members_read_the_users_own_words_in_their_tasks() {
        let asked = vec![
            TeamQuestionPrompt {
                question: "R2: the undervoltage default becomes 187.0 V?".into(),
                ..prompt(&[], false)
            },
            prompt(&["Confirmed, start"], false),
        ];
        let first = answered_round(
            ConfirmRound::First,
            &asked,
            &[vec!["186.0 V, not 187.0 V".into()], vec![]],
            false,
            10,
        );
        let second = answered_round(
            ConfirmRound::Second,
            &asked,
            &[vec![], vec!["Confirmed, start".into()]],
            true,
            20,
        );
        let mut confirmed = confirmation("R2", 2, Some(20), 0);
        assert_eq!(confirmed.brief(), None, "nothing to add before an answered round");
        confirmed.record = vec![first, second];

        let brief = confirmed.brief().unwrap();
        assert!(brief.contains(BRIEF_MARKER) && brief.contains("R2"), "{brief}");
        assert!(brief.contains("Round 1 (confirmation):") && brief.contains("Round 2 (confirmation):"));
        assert!(brief.contains("User: 186.0 V, not 187.0 V"), "{brief}");
        assert!(brief.contains("User: (no answer)"), "{brief}");
        assert!(brief.contains("User: Confirmed, start"), "{brief}");

        // Added once, after what the lead wrote; a long answer is cut.
        let described = with_brief(Some("Change the default.\n"), &brief);
        assert!(described.starts_with("Change the default.\n---"));
        assert_eq!(with_brief(Some(&described), &brief), described);
        assert_eq!(with_brief(None, &brief), brief);
        assert_eq!(clip(&"x".repeat(5), 3), "xxx…");
    }

    #[test]
    fn night_work_is_what_the_user_confirmed_and_is_not_waiting_for_review() {
        let tasks = vec![
            gate_task("i1", "[R1] change", None, TaskStatus::InProgress, 10),
            gate_task("i3", "[R3] change", None, TaskStatus::Completed, 10),
            gate_task("i4", "[R4] change", None, TaskStatus::Completed, 10),
            gate_task("i5", "[R5] change", None, TaskStatus::Completed, 10),
            gate_task("c5", "[R5] correction", None, TaskStatus::Completed, 40),
        ];
        let mut sent_back = confirmation("R4", 1, Some(5), 0);
        sent_back.reopened_at = Some(30);
        let mut corrected = confirmation("R5", 1, Some(5), 0);
        corrected.reopened_at = Some(30);
        let mut accepted = confirmation("R6", 1, Some(5), 0);
        accepted.accepted_at = Some(50);
        let mut unstarted = confirmation("R10", 1, Some(5), 0);
        unstarted.record = vec![TeamConfirmationRound {
            kind: "confirm".into(),
            picked: true,
            exchanges: vec![TeamConfirmationExchange {
                question: "Raise the overvoltage threshold to 186.0 V?".into(),
                answer: vec!["Confirmed".into()],
            }],
            answered_at: 5,
        }];
        let mut implementing = item("R1", TeamRequirementStage::Implementing, 0);
        implementing.title = "Overvoltage threshold".into();
        let gate = state(
            vec![
                confirmation("R1", 1, Some(5), 0),
                confirmation("R2", 1, None, 0),
                confirmation("R3", 1, Some(5), 0),
                sent_back,
                corrected,
                accepted,
                unstarted,
            ],
            vec![
                implementing,
                item("R3", TeamRequirementStage::Done, 0),
                item("R4", TeamRequirementStage::Done, 0),
                item("R5", TeamRequirementStage::Done, 1),
            ],
            None,
        );
        // R1 is being changed, R4 was sent back with no correction yet, R10 has nothing yet.
        // Not R2 (not confirmed), R3 (done, waiting for review), R5 (corrected, waiting for
        // review) or R6 (accepted). Numbers sort as numbers.
        assert_eq!(
            night_work(&gate, &tasks),
            vec![
                ("R1".to_owned(), "Overvoltage threshold".to_owned()),
                ("R4".to_owned(), "R4".to_owned()),
                (
                    "R10".to_owned(),
                    "Raise the overvoltage threshold to 186.0 V?".to_owned()
                ),
            ]
        );
    }

    #[test]
    fn confirmed_requirements_left_without_work_are_found() {
        let tasks = vec![
            gate_task("e1", "[R1] evaluate", Some("evaluate"), TaskStatus::Completed, 10),
            gate_task("e2", "[R2] evaluate", Some("evaluate"), TaskStatus::InProgress, 10),
            gate_task("e3", "[R3] evaluate", Some("evaluate"), TaskStatus::Completed, 10),
            gate_task("i3", "[R3] change", None, TaskStatus::Completed, 20),
            gate_task("i5", "[R5] change", None, TaskStatus::Completed, 20),
        ];
        let mut reopened = confirmation("R5", 1, Some(5), 0);
        reopened.reopened_at = Some(30);
        let mut accepted = confirmation("R6", 1, Some(5), 0);
        accepted.accepted_at = Some(40);
        let gate = state(
            vec![
                confirmation("R1", 1, Some(5), 0),
                confirmation("R2", 1, Some(5), 0),
                confirmation("R3", 1, Some(5), 0),
                confirmation("R4", 1, Some(5), 0),
                reopened,
                accepted,
                confirmation("R7", 1, None, 0),
            ],
            vec![],
            None,
        );
        // R1: evaluated, no change task. R4: confirmed, nothing at all. R5: sent back, no
        // correction yet. Not R2 (an evaluation is open), R3 (changed), R6 (accepted) or R7
        // (not confirmed).
        assert_eq!(
            unplanned_requirements(&gate, &tasks),
            vec![("R1".to_owned(), 1), ("R4".to_owned(), 0), ("R5".to_owned(), 1)]
        );

        let mut corrected = tasks.clone();
        corrected.push(gate_task("i5b", "[R5] correction", None, TaskStatus::Pending, 35));
        assert!(
            !unplanned_requirements(&gate, &corrected)
                .iter()
                .any(|(key, _)| key == "R5")
        );
        assert!(unplanned_note(&keys(&["R1", "R4"])).contains("R1, R4 are confirmed"));
        assert!(unplanned_note(&keys(&["R1"])).contains("R1 is confirmed"));
    }

    #[test]
    fn a_plain_acceptance_needs_the_requirement_done() {
        let verifying = state(
            vec![confirmation("R1", 1, Some(5), 0)],
            vec![item("R1", TeamRequirementStage::Verifying, 1)],
            None,
        );
        let refusal = review_refusal(&verifying, "R1", TeamRequirementDecision::Accept).expect("refused");
        assert!(refusal.contains("R1 is not done yet"), "{refusal}");
        assert_eq!(review_refusal(&verifying, "R1", TeamRequirementDecision::Waive), None);
        assert_eq!(review_refusal(&verifying, "R1", TeamRequirementDecision::Changes), None);
        assert_eq!(
            review_refusal(&verifying, "R2", TeamRequirementDecision::Waive).as_deref(),
            Some("R2 has no tasks to review")
        );

        let done = state(Vec::new(), vec![item("R1", TeamRequirementStage::Done, 0)], None);
        assert_eq!(review_refusal(&done, "R1", TeamRequirementDecision::Accept), None);

        let without_verifier = GateState {
            has_verifier: false,
            ..state(
                Vec::new(),
                vec![item("R1", TeamRequirementStage::Implementing, 0)],
                None,
            )
        };
        assert_eq!(
            review_refusal(&without_verifier, "R1", TeamRequirementDecision::Accept).as_deref(),
            Some(
                "R1 is not done yet: some of its tasks are still open or blocked. Send it back for changes, or accept it anyway."
            )
        );
    }

    #[test]
    fn a_finished_refusal_tells_the_lead_how_to_record_a_verdict_sent_by_message() {
        let done = state(
            vec![confirmation("R1", 1, Some(5), 0)],
            vec![item("R1", TeamRequirementStage::Done, 0)],
            None,
        );
        let refusal = check_task_gate(&done, &keys(&["R1"])).unwrap_err();
        assert!(
            refusal.starts_with("R1 is finished: all its tasks are done."),
            "{refusal}"
        );
        assert!(
            refusal.contains("team_submit_handoff on the verification task"),
            "{refusal}"
        );

        let mut accepted = confirmation("R1", 1, Some(5), 0);
        accepted.accepted_at = Some(9);
        let refusal = check_task_gate(&state(vec![accepted], Vec::new(), None), &keys(&["R1"])).unwrap_err();
        assert!(
            !refusal.contains("team_submit_handoff"),
            "an accepted requirement is not reopened: {refusal}"
        );

        let without_verifier = GateState {
            has_verifier: false,
            ..done
        };
        let refusal = check_task_gate(&without_verifier, &keys(&["R1"])).unwrap_err();
        assert!(
            !refusal.contains("verifier"),
            "a team without a verifier gets no verdict to record: {refusal}"
        );
    }

    #[test]
    fn the_users_review_accepts_or_reopens_the_requirement() {
        let done = state(
            vec![confirmation("R1", 1, Some(5), 0)],
            vec![item("R1", TeamRequirementStage::Done, 3)],
            Some(2),
        );
        assert!(done.is_finished("R1"));

        let accepted = apply_review(&done, "R1", TeamRequirementDecision::Accept, None, 50);
        assert_eq!((accepted.accepted_at, accepted.accepted_waived), (Some(50), false));
        let waived = apply_review(&done, "R1", TeamRequirementDecision::Waive, None, 50);
        assert_eq!((waived.accepted_at, waived.accepted_waived), (Some(50), true));

        // Sent back: no longer finished, and the correction round the user asked for is allowed
        // past the limit.
        let reopened = apply_review(
            &done,
            "R1",
            TeamRequirementDecision::Changes,
            Some(" 186.0 V, not 187.0 V "),
            60,
        );
        assert_eq!((reopened.accepted_at, reopened.reopened_at), (None, Some(60)));
        assert_eq!(reopened.rework_base, 3);
        // The user's note joins the record, so the correction task carries the latest words.
        let review = reopened.record.last().expect("review round");
        assert_eq!((review.kind.as_str(), review.answered_at), (ROUND_KIND_REVIEW, 60));
        assert_eq!(review.exchanges[0].answer, vec!["186.0 V, not 187.0 V"]);
        let brief = reopened.brief().expect("brief");
        assert!(
            brief.contains("sent it back):\n- User asked for: 186.0 V, not 187.0 V"),
            "{brief}"
        );
        assert!(brief.contains("follow the later round"), "{brief}");
        let silent = apply_review(&done, "R1", TeamRequirementDecision::Changes, Some("  "), 60);
        assert_eq!(silent.record.len(), done.confirmations["R1"].record.len());
        let after = state(
            vec![reopened.clone()],
            vec![item("R1", TeamRequirementStage::Done, 4)],
            Some(2),
        );
        assert!(!after.is_finished("R1"));
        assert!(check_task_gate(&after, &keys(&["R1"])).is_ok());

        // Accepting again finishes it, whatever the stage says.
        let mut again = reopened;
        again.accepted_at = Some(70);
        let finished = state(
            vec![again],
            vec![item("R1", TeamRequirementStage::Implementing, 4)],
            Some(2),
        );
        assert!(finished.is_finished("R1"));

        assert!(changes_note("R1", Some(" 阈值再低一点 ")).contains("\"阈值再低一点\""));
        assert!(changes_note("R1", Some("  ")).contains("team_ask_user"));
    }

    #[test]
    fn verify_kind_task_counts_as_having_a_verifier_without_verifier_agent() {
        let verified_without_agent = GateState {
            has_verifier: false,
            verified_requirements: HashSet::from(["R1".to_owned()]),
            ..state(
                vec![confirmation("R1", 1, Some(5), 0)],
                vec![item("R1", TeamRequirementStage::Done, 0)],
                None,
            )
        };
        let refusal = check_task_gate(&verified_without_agent, &keys(&["R1"])).unwrap_err();
        assert!(
            refusal.contains("team_submit_handoff on the verification task"),
            "verify-kind requirement should get the verifier verdict hint: {refusal}"
        );

        let verifying_without_agent = GateState {
            has_verifier: false,
            verified_requirements: HashSet::from(["R1".to_owned()]),
            ..state(Vec::new(), vec![item("R1", TeamRequirementStage::Verifying, 0)], None)
        };
        assert_eq!(
            review_refusal(&verifying_without_agent, "R1", TeamRequirementDecision::Accept).as_deref(),
            Some(
                "R1 is not done yet: no passing check covers its latest change. Send it back for changes, or accept it anyway."
            )
        );
    }
}
