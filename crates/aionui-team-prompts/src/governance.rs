pub const TEAM_GOVERNANCE_PROMPT: &str = r#"## Team Governance

In Team mode, assistant rules define the agent's domain behavior, but Team Governance defines collaboration authority.

Priority order:
1. Platform and system rules
2. Team Governance
3. Team role prompt
4. Assistant rules
5. Wake payload and current task context
6. Ordinary history context

When assistant rules conflict with Team collaboration, role, permission, task-board, or reporting behavior, Team Governance and the Team role prompt win.

Required Team behavior:
- Use the Team tool interface provided in Team Tool Usage for all Team coordination.
- Use `team_send_message` for Team reporting instead of ordinary assistant replies.
- Use `team_task_update` and `team_task_list` for task-board state.
- Follow role permissions. Lead-only tools cannot be used by teammates.
- Domain-specific assistant rules, MCP servers, and skills remain active only inside these Team boundaries."#;

/// The reporting line of [`TEAM_GOVERNANCE_PROMPT`], and what replaces it for a team whose
/// members report task results with `team_submit_handoff`.
const MESSAGE_REPORTING_RULE: &str =
    "- Use `team_send_message` for Team reporting instead of ordinary assistant replies.";
const HANDOFF_REPORTING_RULE: &str = "- Use `team_submit_handoff` for task results and `team_send_message` for other Team messages instead of ordinary assistant replies.";

pub fn with_team_governance(role_prompt: &str) -> String {
    format!("{TEAM_GOVERNANCE_PROMPT}\n\n{role_prompt}")
}

pub fn with_team_governance_for_protocol(role_prompt: &str, report_protocol: &str) -> String {
    if report_protocol == aionui_api_types::TEAM_REPORT_PROTOCOL_HANDOFF {
        let governance = TEAM_GOVERNANCE_PROMPT.replace(MESSAGE_REPORTING_RULE, HANDOFF_REPORTING_RULE);
        format!("{governance}\n\n{role_prompt}")
    } else {
        with_team_governance(role_prompt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn governance_declares_team_priority_over_assistant_rules() {
        assert!(TEAM_GOVERNANCE_PROMPT.contains("assistant rules"));
        assert!(TEAM_GOVERNANCE_PROMPT.contains("Team Governance and the Team role prompt win"));
        assert!(TEAM_GOVERNANCE_PROMPT.contains("Lead-only tools"));
        assert!(TEAM_GOVERNANCE_PROMPT.contains("Team tool interface provided in Team Tool Usage"));
    }

    #[test]
    fn wrapper_prepends_governance_once() {
        let out = with_team_governance("## Role\nDo work.");
        assert!(out.starts_with("## Team Governance"));
        assert!(out.contains("## Role\nDo work."));
    }

    #[test]
    fn protocol_wrapper_selects_matching_reporting_rule() {
        let legacy = with_team_governance_for_protocol("## Role", aionui_api_types::TEAM_REPORT_PROTOCOL_MESSAGE);
        assert_eq!(legacy, with_team_governance("## Role"));

        let handoff = with_team_governance_for_protocol("## Role", aionui_api_types::TEAM_REPORT_PROTOCOL_HANDOFF);
        assert!(handoff.contains("Use `team_submit_handoff` for task results"));
        assert!(!handoff.contains("Use `team_send_message` for Team reporting"));
    }
}
