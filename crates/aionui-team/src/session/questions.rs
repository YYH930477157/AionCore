//! Questions a team member asks the user through `team_ask_user`.
//!
//! The tool call waits until the user answers in the UI (like opencode's
//! `question` tool): the question set is kept here with a oneshot sender, the
//! UI is told through `team.questionChanged`, and the answer comes back over
//! REST. A question never outlives the turn that asked it: stopping the turn,
//! the turn ending any other way, or dropping the tool call cancels it.

use std::collections::HashMap;

use aionui_api_types::{TeamQuestionChange, TeamQuestionPrompt, TeamUserQuestionResponse};
use aionui_common::{generate_id, now_ms};
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tracing::info;

use super::TeamSession;
use crate::error::TeamError;

const MAX_QUESTIONS: usize = 4;
const MAX_OPTIONS: usize = 6;
const MAX_HEADER_CHARS: usize = 30;

const DISMISSED_NOTE: &str = "The user dismissed these questions without answering. Do not ask them again now: \
end your turn and wait for the user's next message.";
const CANCELLED_NOTE: &str = "The question was withdrawn because your turn was stopped.";

pub(super) enum QuestionReply {
    Answered(Vec<Vec<String>>),
    Dismissed,
}

/// How a question set left the pending list, as the asking tool call sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AskReply {
    /// One list of chosen labels or typed text per question, in question order.
    Answered(Vec<Vec<String>>),
    Dismissed,
    /// The turn that asked was stopped.
    Cancelled,
}

pub(super) struct PendingQuestion {
    question: TeamUserQuestionResponse,
    reply: oneshot::Sender<QuestionReply>,
}

pub(super) type PendingQuestions = HashMap<String, PendingQuestion>;

/// Cancels the question if the asking tool call is dropped before a reply.
struct PendingGuard<'a> {
    session: &'a TeamSession,
    id: String,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        // A no-op once the question was answered, dismissed or cancelled.
        self.session.finish_question(&self.id, TeamQuestionChange::Cancelled);
    }
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

/// Trims the model's input and enforces the limits the tool schema states.
fn normalize_questions(questions: Vec<TeamQuestionPrompt>) -> Result<Vec<TeamQuestionPrompt>, TeamError> {
    if questions.is_empty() {
        return Err(TeamError::InvalidRequest(
            "Invalid params: team_ask_user needs at least one question".into(),
        ));
    }
    if questions.len() > MAX_QUESTIONS {
        return Err(TeamError::InvalidRequest(format!(
            "Invalid params: team_ask_user accepts at most {MAX_QUESTIONS} questions per call"
        )));
    }
    questions
        .into_iter()
        .map(|mut prompt| {
            prompt.question = prompt.question.trim().to_owned();
            if prompt.question.is_empty() {
                return Err(TeamError::InvalidRequest(
                    "Invalid params: every question needs its text".into(),
                ));
            }
            prompt.header = truncate_chars(prompt.header.trim(), MAX_HEADER_CHARS);
            prompt.options.retain_mut(|option| {
                option.label = option.label.trim().to_owned();
                option.description = option.description.trim().to_owned();
                !option.label.is_empty()
            });
            if prompt.options.len() > MAX_OPTIONS {
                return Err(TeamError::InvalidRequest(format!(
                    "Invalid params: a question accepts at most {MAX_OPTIONS} options"
                )));
            }
            Ok(prompt)
        })
        .collect()
}

/// The tool result the model reads for `reply`.
pub(crate) fn reply_result(questions: &[TeamQuestionPrompt], reply: &AskReply) -> Value {
    match reply {
        AskReply::Answered(answers) => answered_result(questions, answers),
        AskReply::Dismissed => json!({ "status": "dismissed", "summary": DISMISSED_NOTE }),
        AskReply::Cancelled => json!({ "status": "cancelled", "summary": CANCELLED_NOTE }),
    }
}

/// The tool result the model reads after the user answered.
fn answered_result(questions: &[TeamQuestionPrompt], answers: &[Vec<String>]) -> Value {
    let pairs = questions
        .iter()
        .enumerate()
        .map(|(index, prompt)| {
            let answer = answers.get(index).cloned().unwrap_or_default();
            (prompt.question.clone(), answer)
        })
        .collect::<Vec<_>>();
    let summary = pairs
        .iter()
        .map(|(question, answer)| {
            let text = if answer.is_empty() {
                "Unanswered".to_owned()
            } else {
                answer.join(", ")
            };
            format!("\"{question}\"=\"{text}\"")
        })
        .collect::<Vec<_>>()
        .join(", ");
    json!({
        "status": "answered",
        "answers": pairs
            .iter()
            .map(|(question, answer)| json!({ "question": question, "answer": answer }))
            .collect::<Vec<_>>(),
        "summary": format!(
            "User has answered your questions: {summary}. You can now continue with the user's answers in mind."
        ),
    })
}

impl TeamSession {
    fn lock_questions(&self) -> std::sync::MutexGuard<'_, PendingQuestions> {
        self.questions.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Show the questions to the user and wait for the answer. Returns the
    /// tool result as JSON text.
    pub async fn ask_user(&self, slot_id: &str, questions: Vec<TeamQuestionPrompt>) -> Result<String, TeamError> {
        let (asked, reply) = self.ask_user_raw(slot_id, questions, Vec::new()).await?;
        Ok(reply_result(&asked, &reply).to_string())
    }

    /// Show the questions to the user and wait. Returns the questions as shown
    /// (trimmed) and the reply. `confirm_requirements` marks the last question
    /// as the confirmation of those requirements in the UI.
    pub(crate) async fn ask_user_raw(
        &self,
        slot_id: &str,
        questions: Vec<TeamQuestionPrompt>,
        confirm_requirements: Vec<String>,
    ) -> Result<(Vec<TeamQuestionPrompt>, AskReply), TeamError> {
        let questions = normalize_questions(questions)?;
        let agent = self.scheduler.get_agent(slot_id).await?;
        let question = TeamUserQuestionResponse {
            id: generate_id(),
            team_id: self.team.id.clone(),
            slot_id: slot_id.to_owned(),
            conversation_id: agent.conversation_id,
            questions,
            confirm_requirements,
            created_at: now_ms(),
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        self.lock_questions().insert(
            question.id.clone(),
            PendingQuestion {
                question: question.clone(),
                reply: reply_tx,
            },
        );
        let _guard = PendingGuard {
            session: self,
            id: question.id.clone(),
        };
        self.team_event_emitter()
            .broadcast_question_changed(question.clone(), TeamQuestionChange::Asked);
        info!(
            team_id = %self.team.id,
            slot_id,
            question_id = %question.id,
            question_count = question.questions.len(),
            "team member asked the user"
        );
        let reply = match reply_rx.await {
            Ok(QuestionReply::Answered(answers)) => AskReply::Answered(answers),
            Ok(QuestionReply::Dismissed) => AskReply::Dismissed,
            Err(_) => AskReply::Cancelled,
        };
        Ok((question.questions, reply))
    }

    /// Questions still waiting for the user, oldest first.
    pub fn pending_questions(&self) -> Vec<TeamUserQuestionResponse> {
        let mut questions = self
            .lock_questions()
            .values()
            .map(|pending| pending.question.clone())
            .collect::<Vec<_>>();
        questions.sort_by(|a, b| a.created_at.cmp(&b.created_at).then_with(|| a.id.cmp(&b.id)));
        questions
    }

    /// Deliver the user's answers: one list of chosen labels or typed text per
    /// question, in question order.
    pub fn answer_question(&self, question_id: &str, answers: Vec<Vec<String>>) -> Result<(), TeamError> {
        let answers = answers
            .into_iter()
            .map(|answer| {
                answer
                    .into_iter()
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty())
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        if answers.iter().all(Vec::is_empty) {
            return Err(TeamError::InvalidRequest("answer at least one question".into()));
        }
        let pending = self.take_question(question_id)?;
        let question = pending.question.clone();
        let _ = pending.reply.send(QuestionReply::Answered(answers));
        self.team_event_emitter()
            .broadcast_question_changed(question, TeamQuestionChange::Answered);
        Ok(())
    }

    /// The user closed the questions without answering.
    pub fn dismiss_question(&self, question_id: &str) -> Result<(), TeamError> {
        let pending = self.take_question(question_id)?;
        let question = pending.question.clone();
        let _ = pending.reply.send(QuestionReply::Dismissed);
        self.team_event_emitter()
            .broadcast_question_changed(question, TeamQuestionChange::Dismissed);
        Ok(())
    }

    /// Cancel every question `slot_id` is waiting on; its turn ended or is
    /// being stopped, so nobody would read the answer.
    pub(crate) fn cancel_questions_for_slot(&self, slot_id: &str) {
        let ids = self
            .lock_questions()
            .values()
            .filter(|pending| pending.question.slot_id == slot_id)
            .map(|pending| pending.question.id.clone())
            .collect::<Vec<_>>();
        for id in ids {
            self.finish_question(&id, TeamQuestionChange::Cancelled);
        }
    }

    pub(super) fn cancel_all_questions(&self) {
        let ids = self.lock_questions().keys().cloned().collect::<Vec<_>>();
        for id in ids {
            self.finish_question(&id, TeamQuestionChange::Cancelled);
        }
    }

    fn take_question(&self, question_id: &str) -> Result<PendingQuestion, TeamError> {
        self.lock_questions().remove(question_id).ok_or_else(|| {
            TeamError::InvalidRequest(format!("question is no longer waiting for an answer: {question_id}"))
        })
    }

    /// Remove a pending question (dropping its sender wakes the tool call)
    /// and tell the UI. Does nothing when it is already gone.
    fn finish_question(&self, question_id: &str, change: TeamQuestionChange) {
        let Some(pending) = self.lock_questions().remove(question_id) else {
            return;
        };
        self.team_event_emitter()
            .broadcast_question_changed(pending.question, change);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aionui_api_types::TeamQuestionOption;

    fn prompt(question: &str, options: &[&str]) -> TeamQuestionPrompt {
        TeamQuestionPrompt {
            question: question.into(),
            header: String::new(),
            options: options
                .iter()
                .map(|label| TeamQuestionOption {
                    label: (*label).into(),
                    description: String::new(),
                })
                .collect(),
            multiple: false,
        }
    }

    #[test]
    fn normalize_trims_drops_blank_options_and_caps_the_header() {
        let mut input = prompt("  Which one?  ", &["A", "  ", " B "]);
        input.header = "a header that is much longer than thirty characters".into();
        let normalized = normalize_questions(vec![input]).unwrap();
        assert_eq!(normalized[0].question, "Which one?");
        assert_eq!(normalized[0].header.chars().count(), MAX_HEADER_CHARS);
        let labels = normalized[0]
            .options
            .iter()
            .map(|o| o.label.as_str())
            .collect::<Vec<_>>();
        assert_eq!(labels, vec!["A", "B"]);
    }

    #[test]
    fn normalize_rejects_empty_and_oversized_input() {
        assert!(normalize_questions(Vec::new()).is_err());
        assert!(normalize_questions(vec![prompt("   ", &["A"])]).is_err());
        assert!(normalize_questions(vec![prompt("Q", &[]); MAX_QUESTIONS + 1]).is_err());
        assert!(normalize_questions(vec![prompt("Q", &["1", "2", "3", "4", "5", "6", "7"])]).is_err());
        assert!(normalize_questions(vec![prompt("Free text only?", &[])]).is_ok());
    }

    #[test]
    fn answered_result_pairs_questions_with_answers_like_opencode() {
        let result = answered_result(
            &[prompt("Which DB?", &["SQLite"]), prompt("Ship now?", &["Yes"])],
            &[vec!["SQLite".into(), "and a cache".into()]],
        );
        assert_eq!(result["status"], "answered");
        assert_eq!(result["answers"][0]["answer"], json!(["SQLite", "and a cache"]));
        assert_eq!(
            result["summary"],
            "User has answered your questions: \"Which DB?\"=\"SQLite, and a cache\", \"Ship now?\"=\"Unanswered\". \
             You can now continue with the user's answers in mind."
        );
    }
}
