use std::sync::Arc;

use aion_agent::pre_tool_guard::{PreToolGuard, PreToolGuardDecision};
use serde_json::Value;

/// Decision returned by a [`ConversationToolGuard`] immediately before an agent
/// executes a tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolGuardDecision {
    Allow,
    Deny(String),
}

/// Host-level pre-tool guard consulted before an embedded `aionrs` agent runs
/// any tool call (including in YOLO / auto-approve mode).
pub trait ConversationToolGuard: Send + Sync {
    fn check_tool_call(
        &self,
        conversation_id: &str,
        workspace: &str,
        tool_name: &str,
        input: &Value,
    ) -> ToolGuardDecision;
}

/// Adapts a shared [`ConversationToolGuard`] bound to a specific conversation
/// and workspace into `aion_agent`'s synchronous [`PreToolGuard`].
pub(crate) struct BoundConversationToolGuard {
    conversation_id: String,
    workspace: String,
    guard: Arc<dyn ConversationToolGuard>,
}

impl BoundConversationToolGuard {
    pub(crate) fn new(conversation_id: String, workspace: String, guard: Arc<dyn ConversationToolGuard>) -> Self {
        Self {
            conversation_id,
            workspace,
            guard,
        }
    }
}

impl PreToolGuard for BoundConversationToolGuard {
    fn check(&self, tool_name: &str, input: &Value) -> PreToolGuardDecision {
        match self
            .guard
            .check_tool_call(&self.conversation_id, &self.workspace, tool_name, input)
        {
            ToolGuardDecision::Allow => PreToolGuardDecision::Allow,
            ToolGuardDecision::Deny(reason) => PreToolGuardDecision::Deny(reason),
        }
    }
}
