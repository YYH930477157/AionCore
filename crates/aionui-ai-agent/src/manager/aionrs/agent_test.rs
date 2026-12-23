use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use aion_config::config::{McpServerConfig, TransportType};
use tokio::sync::broadcast::error::TryRecvError;
use tokio::time::timeout;

use aionui_api_types::ConfigOptionConfirmation;

use super::*;
use crate::agent_task::IAgentTask;
use crate::protocol::events::FinishEventData;

async fn assert_no_stop_signal(agent: &AionrsAgentManager) {
    let notified = agent.cancel_notify.notified();
    tokio::pin!(notified);

    assert!(
        timeout(Duration::from_millis(20), &mut notified).await.is_err(),
        "idle stop must not leave a stale cancellation signal for the next turn"
    );
}

fn make_test_config() -> AionrsResolvedConfig {
    AionrsResolvedConfig {
        provider: "anthropic".into(),
        api_key: "sk-test-key".into(),
        model: "claude-sonnet-4-20250514".into(),
        base_url: None,
        system_prompt: None,
        max_tokens: None,
        context_window: None,
        max_turns: None,
        max_tool_call_malformed_turns: None,
        max_tool_call_failure_turns: None,
        compat_overrides: Default::default(),
        session_directory: env::temp_dir().join("aionrs-test-sessions"),
        session_mode: None,
        thought_level: None,
        skills: Vec::new(),
        extra_mcp_servers: HashMap::new(),
        bedrock_config: None,
        runtime_env: Vec::new(),
        prompt_dump_dir: None,
    }
}

fn make_effort_test_config() -> AionrsResolvedConfig {
    let mut config = make_test_config();
    config.provider = "openai".into();
    config.model = "gpt-test".into();
    config
}

fn make_cli_args(project_dir: PathBuf, provider: &str, model: &str) -> CliArgs {
    CliArgs {
        provider: Some(provider.to_owned()),
        api_key: Some("sk-test-key".to_owned()),
        base_url: None,
        model: Some(model.to_owned()),
        max_tokens: None,
        thinking: None,
        thinking_budget: None,
        max_turns: None,
        max_tool_call_malformed_turns: None,
        max_tool_call_failure_turns: None,
        system_prompt: None,
        profile: None,
        auto_approve: false,
        project_dir: Some(project_dir),
    }
}

#[test]
fn resolve_aionui_config_discards_standalone_max_token_settings() {
    let project = tempfile::tempdir().unwrap();
    fs::write(
        project.path().join(".aionrs.toml"),
        r#"
[default]
max_tokens = 1234

[providers.openai.compat]
default_max_tokens = 2345

[[providers.openai.compat.model_max_tokens]]
pattern = "gpt-test"
max_tokens = 3456
"#,
    )
    .unwrap();
    let cli_args = make_cli_args(project.path().to_path_buf(), "openai", "gpt-test");

    let standalone = Config::resolve(&cli_args).unwrap();
    assert_eq!(standalone.max_tokens, Some(1234));
    assert_eq!(standalone.compat.default_max_tokens_for_model("gpt-test"), Some(3456));

    let embedded = resolve_aionui_config(&cli_args).unwrap();
    assert_eq!(embedded.max_tokens, None);
    assert_eq!(embedded.compat.default_max_tokens_for_model("gpt-test"), None);
}

#[test]
fn resolve_aionui_config_keeps_builtin_provider_max_token_policy() {
    let project = tempfile::tempdir().unwrap();
    fs::write(
        project.path().join(".aionrs.toml"),
        r#"
[providers.anthropic.compat]
default_max_tokens = 42

[[providers.anthropic.compat.model_max_tokens]]
pattern = "claude-sonnet-4-6"
max_tokens = 42
"#,
    )
    .unwrap();
    let cli_args = make_cli_args(project.path().to_path_buf(), "anthropic", "claude-sonnet-4-6");

    let embedded = resolve_aionui_config(&cli_args).unwrap();
    assert_eq!(embedded.max_tokens, None);
    assert_eq!(
        embedded.compat.default_max_tokens_for_model("claude-sonnet-4-6"),
        Some(128_000)
    );
}

#[test]
fn aionrs_final_input_dump_value_contains_raw_split_input_and_context() {
    let mut mcp_env = HashMap::new();
    mcp_env.insert("TOKEN".to_owned(), "raw-token-value".to_owned());

    let mut mcp_servers = HashMap::new();
    mcp_servers.insert(
        "raw-mcp".to_owned(),
        McpServerConfig {
            transport: TransportType::Stdio,
            command: Some("/bin/raw-mcp".to_owned()),
            args: Some(vec!["--serve".to_owned()]),
            env: Some(mcp_env),
            url: None,
            headers: None,
            deferred: Some(false),
            startup_timeout_ms: None,
        },
    );

    let context = AionrsFinalInputDumpContext {
        dump_dir: PathBuf::from("/tmp/prompt-dumps"),
        provider: "openai".to_owned(),
        model: "gpt-test".to_owned(),
        base_url: Some("https://example.test/v1".to_owned()),
        system_prompt: Some("assistant rule raw".to_owned()),
        session_mode: Some("yolo".to_owned()),
        skills: vec!["aionui-config".to_owned()],
        mcp_servers,
        runtime_env: vec![("AIONUI_RAW".to_owned(), "raw-env-value".to_owned())],
    };
    let data = SendMessageData {
        content: "team wake raw content".to_owned(),
        msg_id: "msg-aionrs-final".to_owned(),
        turn_id: Some("turn-aionrs-final".to_owned()),
        files: Vec::new(),
        inject_skills: Vec::new(),
    };

    let value = build_aionrs_final_input_dump_value("conv-aionrs", "/workspace", &context, &data);

    assert_eq!(value["kind"], "aionrs-final-input");
    assert_eq!(value["backend"], "aionrs");
    assert_eq!(value["conversation_id"], "conv-aionrs");
    assert_eq!(value["msg_id"], "msg-aionrs-final");
    assert_eq!(value["turn_id"], "turn-aionrs-final");
    assert_eq!(value["input"]["system_prompt"], "assistant rule raw");
    assert_eq!(value["input"]["user_content"], "team wake raw content");
    assert_eq!(value["resolved_context"]["provider"], "openai");
    assert_eq!(value["resolved_context"]["model"], "gpt-test");
    assert_eq!(value["resolved_context"]["workspace"]["path"], "/workspace");
    assert_eq!(value["resolved_context"]["skills"][0], "aionui-config");
    assert_eq!(
        value["resolved_context"]["mcp_servers"]["raw-mcp"]["env"]["TOKEN"],
        "raw-token-value"
    );
    assert_eq!(value["resolved_context"]["runtime_env"][0][1], "raw-env-value");
}

#[tokio::test]
async fn aionrs_agent_returns_correct_type() {
    let agent = AionrsAgentManager::new("conv-1".into(), "/project".into(), make_test_config(), None)
        .await
        .unwrap();
    assert_eq!(agent.agent_type(), AgentType::Aionrs);
    assert_eq!(agent.workspace(), "/project");
    assert_eq!(agent.conversation_id(), "conv-1");
}

#[tokio::test]
async fn aionrs_agent_initial_status_is_pending() {
    let agent = AionrsAgentManager::new("conv-1".into(), "/project".into(), make_test_config(), None)
        .await
        .unwrap();
    assert_eq!(agent.status(), Some(ConversationStatus::Pending));
}

#[tokio::test]
async fn aionrs_agent_subscribe_returns_receiver() {
    let agent = AionrsAgentManager::new("conv-1".into(), "/project".into(), make_test_config(), None)
        .await
        .unwrap();
    let _rx = agent.subscribe();
}

#[tokio::test]
async fn aionrs_exposes_provider_effort_levels_as_thought_level_option() {
    let agent = AionrsAgentManager::new(
        "conv-aionrs-effort".into(),
        "/project".into(),
        make_effort_test_config(),
        None,
    )
    .await
    .unwrap();

    let options = agent.config_options().await.unwrap().config_options;
    let effort = options
        .iter()
        .find(|option| option.category.as_deref() == Some("thought_level"))
        .expect("aionrs should expose effort when the provider supports it");

    assert_eq!(effort.id, "reasoning_effort");
    assert_eq!(effort.option_type, "select");
    assert_eq!(
        effort
            .options
            .iter()
            .map(|option| option.value.as_str())
            .collect::<Vec<_>>(),
        vec!["none", "minimal", "low", "medium", "high", "xhigh"]
    );
}

#[tokio::test]
async fn aionrs_uses_discovered_effort_levels_and_distinguishes_provider_none() {
    let mut config = make_effort_test_config();
    config.compat_overrides.reasoning = Some(aionui_common::model_reasoning::ModelReasoningCapability {
        supported: Some(true),
        efforts: Some(vec!["none".into(), "high".into(), "xhigh".into()]),
    });
    let agent = AionrsAgentManager::new("discovered-effort".into(), "/project".into(), config, None)
        .await
        .unwrap();
    let options = agent.config_options().await.unwrap().config_options;
    let effort = options.iter().find(|option| option.id == "reasoning_effort").unwrap();
    assert_eq!(
        effort
            .options
            .iter()
            .map(|item| item.value.as_str())
            .collect::<Vec<_>>(),
        ["none", "provider_none", "high", "xhigh"]
    );
    assert!(agent.set_config_option("reasoning_effort", "low").await.is_err());
    agent
        .set_config_option("reasoning_effort", "provider_none")
        .await
        .unwrap();
    agent.set_config_option("reasoning_effort", "xhigh").await.unwrap();
}

#[tokio::test]
async fn aionrs_discovery_denial_blocks_remembered_effort() {
    let mut config = make_effort_test_config();
    config.thought_level = Some("high".into());
    config.compat_overrides.reasoning = Some(aionui_common::model_reasoning::ModelReasoningCapability {
        supported: Some(false),
        efforts: None,
    });
    let agent = AionrsAgentManager::new("denied-effort".into(), "/project".into(), config, None)
        .await
        .unwrap();
    assert!(!agent.engine.lock().await.compat().supports_effort());
    assert!(agent.set_config_option("reasoning_effort", "high").await.is_err());
}

#[tokio::test]
async fn aionrs_runtime_effort_switch_is_observed() {
    let agent = AionrsAgentManager::new(
        "conv-aionrs-effort-switch".into(),
        "/project".into(),
        make_effort_test_config(),
        None,
    )
    .await
    .unwrap();

    let response = agent.set_config_option("reasoning_effort", "high").await.unwrap();

    assert_eq!(response.confirmation, ConfigOptionConfirmation::Observed);
    let options = response.config_options.unwrap();
    let effort = options
        .iter()
        .find(|option| option.id == "reasoning_effort")
        .expect("response should include the effort option");
    assert_eq!(effort.current_value.as_deref(), Some("high"));
}

#[tokio::test]
async fn aionrs_none_clears_high_and_remains_selectable() {
    let mut config = make_effort_test_config();
    config.thought_level = Some("none".into());
    let agent = AionrsAgentManager::new("conv-none-effort".into(), "/project".into(), config, None)
        .await
        .unwrap();
    assert_eq!(agent.reasoning_effort.read().unwrap().as_deref(), Some("none"));
    agent.set_config_option("reasoning_effort", "high").await.unwrap();
    let cleared = agent.set_config_option("reasoning_effort", "none").await.unwrap();
    let options = cleared.config_options.unwrap();
    let effort = options.iter().find(|item| item.id == "reasoning_effort").unwrap();
    assert_eq!(effort.current_value.as_deref(), Some("none"));
    agent.set_config_option("reasoning_effort", "low").await.unwrap();
    assert_eq!(agent.reasoning_effort.read().unwrap().as_deref(), Some("low"));
}

#[tokio::test]
async fn aionrs_rejects_invalid_effort_without_overwriting_current_value() {
    let agent = AionrsAgentManager::new(
        "conv-aionrs-effort-invalid".into(),
        "/project".into(),
        make_effort_test_config(),
        None,
    )
    .await
    .unwrap();

    agent.set_config_option("reasoning_effort", "high").await.unwrap();
    let error = agent.set_config_option("reasoning_effort", "max").await.unwrap_err();

    assert!(
        matches!(&error, AgentError::BadRequest(message) if message == "Value 'max' is not selectable for config option 'reasoning_effort'"),
        "unexpected error: {error:?}"
    );
    let options = agent.config_options().await.unwrap().config_options;
    let effort = options
        .iter()
        .find(|option| option.id == "reasoning_effort")
        .expect("effort option should remain available");
    assert_eq!(effort.current_value.as_deref(), Some("high"));
}

#[tokio::test]
async fn aionrs_applies_valid_initial_effort_seed() {
    let mut config = make_effort_test_config();
    config.thought_level = Some("high".into());

    let agent = AionrsAgentManager::new("conv-aionrs-effort-seed".into(), "/project".into(), config, None)
        .await
        .unwrap();

    assert_eq!(agent.reasoning_effort.read().unwrap().as_deref(), Some("high"));
}

#[tokio::test]
async fn aionrs_ignores_invalid_initial_effort_seed() {
    let mut config = make_effort_test_config();
    config.thought_level = Some("max".into());

    let agent = AionrsAgentManager::new(
        "conv-aionrs-effort-invalid-seed".into(),
        "/project".into(),
        config,
        None,
    )
    .await
    .unwrap();

    assert_eq!(agent.reasoning_effort.read().unwrap().as_deref(), Some("none"));
}

#[tokio::test]
async fn aionrs_hides_effort_option_when_provider_does_not_support_it() {
    let agent = AionrsAgentManager::new(
        "conv-aionrs-no-effort".into(),
        "/project".into(),
        make_test_config(),
        None,
    )
    .await
    .unwrap();

    let options = agent.config_options().await.unwrap().config_options;

    assert!(
        options
            .iter()
            .all(|option| option.category.as_deref() != Some("thought_level")),
        "unsupported providers must not expose a thought-level picker"
    );
}

#[tokio::test]
async fn aionrs_agent_kill_succeeds() {
    let agent = AionrsAgentManager::new("conv-1".into(), "/project".into(), make_test_config(), None)
        .await
        .unwrap();
    assert!(agent.kill(None).is_ok());
    // Idle kill only clears transient state; task-manager removal owns lifecycle cleanup.
    assert_eq!(agent.status(), Some(ConversationStatus::Pending));
}

#[tokio::test]
async fn aionrs_agent_kill_with_reason_succeeds() {
    let agent = AionrsAgentManager::new("conv-1".into(), "/project".into(), make_test_config(), None)
        .await
        .unwrap();
    assert!(agent.kill(Some(AgentKillReason::IdleTimeout)).is_ok());
}

#[tokio::test]
async fn aionrs_agent_kill_running_turn_sends_stop_signal() {
    let agent = AionrsAgentManager::new("conv-1".into(), "/project".into(), make_test_config(), None)
        .await
        .unwrap();
    agent.runtime.reset_for_new_turn(ConversationStatus::Running);

    let notified = agent.cancel_notify.notified();
    tokio::pin!(notified);
    assert!(timeout(Duration::from_millis(20), &mut notified).await.is_err());

    agent
        .kill(Some(AgentKillReason::ConversationDeleted))
        .expect("kill should request stop");

    timeout(Duration::from_millis(50), &mut notified)
        .await
        .expect("running kill should wake in-flight turn");
}

#[tokio::test]
async fn aionrs_agent_kill_and_wait_waits_for_running_turn_terminal() {
    let agent = AionrsAgentManager::new("conv-1".into(), "/project".into(), make_test_config(), None)
        .await
        .unwrap();
    agent.runtime.reset_for_new_turn(ConversationStatus::Running);

    let wait = agent.kill_and_wait(Some(AgentKillReason::ConversationDeleted));
    tokio::pin!(wait);
    assert!(
        timeout(Duration::from_millis(20), &mut wait).await.is_err(),
        "kill_and_wait must not return before a running turn reaches a terminal event"
    );

    agent.runtime.emit_finish(None);
    agent.turn_finished_notify.notify_waiters();

    timeout(Duration::from_millis(50), &mut wait)
        .await
        .expect("kill_and_wait should return after terminal notification");
}

#[tokio::test]
async fn aionrs_agent_kill_idle_turn_does_not_leave_stale_stop_signal() {
    let agent = AionrsAgentManager::new("conv-1".into(), "/project".into(), make_test_config(), None)
        .await
        .unwrap();

    agent
        .kill(Some(AgentKillReason::ConversationDeleted))
        .expect("idle kill should be harmless");

    assert_no_stop_signal(&agent).await;
}

#[tokio::test]
async fn aionrs_agent_confirmations_initially_empty() {
    let agent = AionrsAgentManager::new("conv-1".into(), "/project".into(), make_test_config(), None)
        .await
        .unwrap();
    assert!(agent.get_confirmations().is_empty());
}

#[tokio::test]
async fn aionrs_agent_get_slash_commands_does_not_wait_for_engine_lock() {
    let agent = AionrsAgentManager::new("conv-1".into(), "/project".into(), make_test_config(), None)
        .await
        .unwrap();

    let _engine_guard = agent.engine.lock().await;
    let commands = timeout(Duration::from_millis(50), agent.get_slash_commands())
        .await
        .expect("slash command metadata should not wait for an active engine run")
        .unwrap();

    assert!(!commands.is_empty());
}

#[tokio::test]
async fn aionrs_agent_check_approval_returns_false_by_default() {
    let agent = AionrsAgentManager::new("conv-1".into(), "/project".into(), make_test_config(), None)
        .await
        .unwrap();
    assert!(!agent.check_approval("any_action", None));
}

#[tokio::test]
async fn stop_only_signals_in_flight_run() {
    let agent = AionrsAgentManager::new("conv-stop".into(), "/project".into(), make_test_config(), None)
        .await
        .unwrap();
    let mut rx = agent.subscribe();

    agent.cancel().await.unwrap();

    assert_eq!(agent.status(), Some(ConversationStatus::Pending));
    assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
    assert_no_stop_signal(&agent).await;
}

#[tokio::test]
async fn runtime_can_emit_error_and_finish() {
    let agent = AionrsAgentManager::new("conv-err".into(), "/project".into(), make_test_config(), None)
        .await
        .unwrap();
    let mut rx = agent.subscribe();

    agent.runtime.emit_error("test error");
    // emit_error sets status to Finished, so emit_finish is a no-op here.
    // We emit directly for the Finish broadcast path test:
    agent
        .runtime
        .emit(AgentStreamEvent::Finish(FinishEventData { session_id: None }));

    match rx.try_recv().unwrap() {
        AgentStreamEvent::Error(data) => assert_eq!(data.message, "test error"),
        other => panic!("Expected Error, got {:?}", other),
    }
    match rx.try_recv().unwrap() {
        AgentStreamEvent::Finish(_) => {}
        other => panic!("Expected Finish, got {:?}", other),
    }
}

#[test]
fn context_window_scales_compaction_buffers_for_a_smaller_model() {
    let mut compact = aion_config::compact::CompactConfig::default();
    apply_engine_compact_window(&mut compact, Some(32_000));

    assert_eq!(compact.context_window, 32_000);
    assert_eq!(compact.output_reserve, 3_200);
    assert_eq!(compact.autocompact_buffer, 2_080);
    assert_eq!(compact.emergency_buffer, 480);
    assert!(!aion_agent::compact::auto::should_autocompact(8_000, &compact));
    assert!(aion_agent::compact::auto::should_autocompact(10_240, &compact));
}

#[test]
fn context_window_keeps_absolute_buffers_for_a_larger_model() {
    let defaults = aion_config::compact::CompactConfig::default();
    let mut compact = aion_config::compact::CompactConfig::default();
    apply_engine_compact_window(&mut compact, Some(1_000_000));

    assert_eq!(compact.context_window, 1_000_000);
    assert_eq!(compact.output_reserve, defaults.output_reserve);
    assert_eq!(compact.autocompact_buffer, defaults.autocompact_buffer);
    assert_eq!(compact.emergency_buffer, defaults.emergency_buffer);
}

/// An agent with a session folder of its own, so that its history can be saved.
async fn saving_agent(dir: &std::path::Path, mut config: AionrsResolvedConfig) -> AionrsAgentManager {
    config.session_directory = dir.to_path_buf();
    AionrsAgentManager::new("conv-saving".into(), "/project".into(), config, None)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_new_agent_saves_its_history_and_may_be_closed_when_idle() {
    let dir = tempfile::tempdir().unwrap();
    let agent = saving_agent(dir.path(), make_test_config()).await;

    assert_eq!(
        agent.engine.lock().await.current_session_id().as_deref(),
        Some("conv-saving")
    );
    assert!(dir.path().join("conv-saving").join("state.json").exists());
    assert!(!agent.holds_unsaved_state());
}

#[tokio::test]
async fn an_agent_that_cannot_save_its_history_stays_open() {
    let dir = tempfile::tempdir().unwrap();
    let blocked = dir.path().join("a-file");
    fs::write(&blocked, "").unwrap();
    let agent = saving_agent(&blocked, make_test_config()).await;

    assert!(agent.holds_unsaved_state());
}

#[tokio::test]
async fn a_mode_chosen_in_the_chat_keeps_the_agent_open_until_it_is_chosen_back() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = make_test_config();
    config.session_mode = Some("yolo".into());
    let agent = saving_agent(dir.path(), config).await;

    // A scheduled job confirms the mode it was built with: nothing changed.
    agent.set_mode("yolo").await.unwrap();
    assert!(!agent.holds_unsaved_state());

    agent.set_mode("default").await.unwrap();
    assert!(agent.holds_unsaved_state());

    agent.set_mode("yolo").await.unwrap();
    assert!(!agent.holds_unsaved_state());
}

#[tokio::test]
async fn an_effort_chosen_in_the_chat_keeps_the_agent_open() {
    let dir = tempfile::tempdir().unwrap();
    let agent = saving_agent(dir.path(), make_effort_test_config()).await;
    assert!(!agent.holds_unsaved_state());

    agent.set_config_option("reasoning_effort", "high").await.unwrap();

    assert!(agent.holds_unsaved_state());
}

#[tokio::test]
async fn always_allow_keeps_the_agent_open_and_allow_once_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let agent = saving_agent(dir.path(), make_test_config()).await;
    let allow = serde_json::json!({ "value": "proceed_once" });

    agent.confirm("msg", "call-1", allow.clone(), false).unwrap();
    assert!(!agent.holds_unsaved_state());

    agent.confirm("msg", "call-2", allow, true).unwrap();
    assert!(agent.holds_unsaved_state());
}
