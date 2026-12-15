//! Integration tests for Phase 2 (Paperclip Governance: write guard, shared
//! write grants, FinOps guardrails) and Phase 3 (Gas Town Orchestration:
//! atomic `team_submit_handoff`, Convoy batch/requirement state machine,
//! hardware resource locks, onboarding barrier, and Deacon watchdog).

use std::sync::{Arc, Mutex};

use aionui_ai_agent::{ConversationToolGuard, ToolGuardDecision};
use aionui_api_types::{
    TeamGuardrailLevel, TeamGuardrailMetric, TeamGuardrails, TeamHandoffStatus, TeamMemberWritePolicy,
    TeamOnboardingBarrierState, TeamOnboardingBarrierStatus, TeamPolicyViolationReason, TeamProtectedRegion,
    TeamRequirementStage, TeamWatchdogAlertKind, WebSocketMessage,
};
use aionui_common::now_ms;
use aionui_db::models::{MailboxMessageRow, TeamRow};
use aionui_db::{ITeamRepository, SqliteTeamRepository, init_database_memory};
use aionui_realtime::EventBroadcaster;
use aionui_team::mcp::protocol::{read_frame, write_frame};
use aionui_team::orchestration::{load_team_batches, sync_team_batches};
use aionui_team::watchdog::{DeaconWatchdogState, detect_ping_pong_loops};
use aionui_team::{
    Mailbox, TaskBoard, TeamAgent, TeamEventEmitter, TeamGovernanceRegistry, TeamMcpServer, TeammateManager,
    TeammateRole,
};
use serde_json::{Value, json};
use tokio::net::TcpStream;

struct RecordingBroadcaster {
    events: Mutex<Vec<WebSocketMessage<Value>>>,
}

impl RecordingBroadcaster {
    fn new() -> Self {
        Self {
            events: Mutex::new(Vec::new()),
        }
    }

    fn events(&self) -> Vec<WebSocketMessage<Value>> {
        self.events.lock().unwrap().clone()
    }
}

impl EventBroadcaster for RecordingBroadcaster {
    fn broadcast(&self, event: WebSocketMessage<Value>) {
        self.events.lock().unwrap().push(event);
    }
}

fn make_agent(
    slot_id: &str,
    name: &str,
    role: TeammateRole,
    conv_id: &str,
    write_policy: Option<TeamMemberWritePolicy>,
) -> TeamAgent {
    TeamAgent {
        slot_id: slot_id.to_owned(),
        name: name.to_owned(),
        role,
        conversation_id: conv_id.to_owned(),
        backend: "aionrs".to_owned(),
        model: "claude".to_owned(),
        assistant_id: Some(format!("asst-{slot_id}")),
        status: None,
        conversation_type: None,
        cli_path: None,
        write_policy,
    }
}

async fn mcp_connect_and_init(port: u16, token: &str, slot_id: &str) -> TcpStream {
    let mut stream = TcpStream::connect(format!("127.0.0.1:{port}")).await.unwrap();
    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "auth_token": token, "slot_id": slot_id }
    });
    write_frame(&mut stream, &serde_json::to_vec(&init).unwrap())
        .await
        .unwrap();
    let resp_bytes = read_frame(&mut stream).await.unwrap();
    let resp: Value = serde_json::from_slice(&resp_bytes).unwrap();
    assert!(resp.get("error").is_none(), "initialize failed: {resp}");
    stream
}

async fn mcp_call_tool(stream: &mut TcpStream, id: u64, name: &str, arguments: Value) -> Value {
    let req = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": { "name": name, "arguments": arguments }
    });
    write_frame(stream, &serde_json::to_vec(&req).unwrap()).await.unwrap();
    let resp_bytes = read_frame(stream).await.unwrap();
    serde_json::from_slice(&resp_bytes).unwrap()
}

fn mcp_is_error(resp: &Value) -> bool {
    resp.get("error").is_some()
        || resp
            .pointer("/result/isError")
            .and_then(Value::as_bool)
            .unwrap_or(false)
}

#[tokio::test]
async fn team_submit_handoff_atomic_unblock_convoy_sync_and_rework_guardrail() {
    let db = init_database_memory().await.unwrap();
    let repo: Arc<dyn ITeamRepository> = Arc::new(SqliteTeamRepository::new(db.pool().clone()));
    let user_id = "user-meter";
    let team_id = "team-meter";
    let now = now_ms();

    let agents = vec![
        make_agent(
            "lead-1",
            "Leader",
            TeammateRole::Lead,
            "conv-lead",
            Some(TeamMemberWritePolicy::Readonly {
                auxiliary_writable_paths: vec![],
            }),
        ),
        make_agent(
            "worker-1",
            "Protocol Expert",
            TeammateRole::Teammate,
            "conv-proto",
            Some(TeamMemberWritePolicy::Scoped {
                writable_paths: vec!["src/protocol/".into()],
                auxiliary_writable_paths: vec![],
                protected_markers: vec![],
            }),
        ),
        make_agent(
            "verifier-1",
            "Verifier QA",
            TeammateRole::Teammate,
            "conv-verifier",
            Some(TeamMemberWritePolicy::Readonly {
                auxiliary_writable_paths: vec![],
            }),
        ),
    ];

    repo.create_team(&TeamRow {
        id: team_id.to_owned(),
        user_id: user_id.to_owned(),
        name: "Meter Team".to_owned(),
        workspace: "/ws/meter".to_owned(),
        workspace_mode: "shared".to_owned(),
        lead_agent_id: Some("lead-1".to_owned()),
        agents: serde_json::to_string(&agents).unwrap(),
        agents_version: "1".to_owned(),
        session_mode: None,
        project_id: None,
        folder_id: None,
        created_at: now,
        updated_at: now,
        guardrails_json: None,
        report_protocol: "message".into(),
    })
    .await
    .unwrap();

    let recorder = Arc::new(RecordingBroadcaster::new());
    let broadcaster: Arc<dyn EventBroadcaster> = recorder.clone();
    let mailbox = Arc::new(Mailbox::new_for_user(repo.clone(), user_id));
    let task_board = Arc::new(TaskBoard::new_for_user(repo.clone(), user_id));
    let scheduler = Arc::new(TeammateManager::new(
        team_id.to_owned(),
        user_id.to_owned(),
        &agents,
        mailbox.clone(),
        task_board.clone(),
        broadcaster.clone(),
    ));
    let governance = Arc::new(TeamGovernanceRegistry::new());
    governance.sync_team(
        team_id,
        user_id,
        "/ws/meter",
        Some(TeamGuardrails {
            max_concurrent_workers: Some(2),
            max_rework_cycles: Some(1),
            ..Default::default()
        }),
        &agents,
        Some(broadcaster.clone()),
    );

    let server = TeamMcpServer::start(
        "handoff-secret".to_owned(),
        scheduler.clone(),
        team_id.to_owned(),
        broadcaster.clone(),
        std::sync::Weak::new(),
    )
    .await
    .unwrap();

    let mut lead_stream = mcp_connect_and_init(server.port(), "handoff-secret", "lead-1").await;
    let mut worker_stream = mcp_connect_and_init(server.port(), "handoff-secret", "worker-1").await;
    let mut verifier_stream = mcp_connect_and_init(server.port(), "handoff-secret", "verifier-1").await;

    // 1. Lead creates implementation task with R1 + batch_id + resource_locks.
    let create_impl = mcp_call_tool(
        &mut lead_stream,
        2,
        "team_task_create",
        json!({
            "subject": "[R1] Implement DL/T645 frame parser",
            "description": "Add CRC check",
            "owner": "worker-1",
            "requirement_key": "R1",
            "batch_id": "batch-meter-1",
            "resource_locks": ["hardware:serial"]
        }),
    )
    .await;
    assert!(!mcp_is_error(&create_impl), "create_impl failed: {create_impl}");
    let impl_json: Value = serde_json::from_str(create_impl["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let impl_task_id = impl_json["task"]["task_id"].as_str().unwrap().to_owned();

    // 2. Lead creates downstream verifier task blocked by impl_task_id.
    let create_verify = mcp_call_tool(
        &mut lead_stream,
        3,
        "team_task_create",
        json!({
            "subject": "[R1] Verify DL/T645 frame parser",
            "owner": "verifier-1",
            "blocked_by": [&impl_task_id],
            "requirement_key": "R1",
            "batch_id": "batch-meter-1"
        }),
    )
    .await;
    assert!(!mcp_is_error(&create_verify), "create_verify failed: {create_verify}");
    let verify_json: Value =
        serde_json::from_str(create_verify["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let verify_task_id = verify_json["task"]["task_id"].as_str().unwrap().to_owned();

    // 3. Bad paths: non-owner non-lead cannot submit handoff; empty summary rejected.
    let unauthorized = mcp_call_tool(
        &mut verifier_stream,
        4,
        "team_submit_handoff",
        json!({
            "task_id": &impl_task_id,
            "summary": "trying to hijack",
            "status": "passed"
        }),
    )
    .await;
    assert!(mcp_is_error(&unauthorized), "non-owner handoff must be rejected");

    let empty_summary = mcp_call_tool(
        &mut worker_stream,
        5,
        "team_submit_handoff",
        json!({
            "task_id": &impl_task_id,
            "summary": "   ",
            "status": "passed"
        }),
    )
    .await;
    assert!(mcp_is_error(&empty_summary), "empty summary handoff must be rejected");

    // 4. Happy path: worker-1 submits structured handoff atomically.
    let handoff_resp = mcp_call_tool(
        &mut worker_stream,
        6,
        "team_submit_handoff",
        json!({
            "task_id": &impl_task_id,
            "summary": "Added CRC-16 validation to DL/T645 parser",
            "files_changed": ["src/protocol/dlt645.c"],
            "interfaces": ["dlt645_verify_crc(const uint8_t*, size_t)"],
            "evidence": ["Checked src/protocol/dlt645.c:42-68", "unit tests pass"],
            "card_updated": true,
            "status": "passed"
        }),
    )
    .await;
    assert!(!mcp_is_error(&handoff_resp), "worker handoff failed: {handoff_resp}");

    // Verify task completed with handoff metadata AND verifier task unblocked.
    let tasks = task_board.list_tasks(team_id).await.unwrap();
    let impl_task = tasks.iter().find(|t| t.id == impl_task_id).unwrap();
    assert_eq!(impl_task.status, aionui_team::TaskStatus::Completed);
    let handoff_meta = impl_task
        .metadata
        .as_ref()
        .and_then(|m| m.get("handoff"))
        .expect("handoff metadata must be persisted");
    assert_eq!(handoff_meta["status"], "passed");
    assert_eq!(handoff_meta["card_updated"], true);

    let verify_task = tasks.iter().find(|t| t.id == verify_task_id).unwrap();
    assert!(
        verify_task.blocked_by.is_empty(),
        "downstream verifier task must be unblocked atomically"
    );

    // Verify Lead received formatted handoff mailbox message.
    let lead_mail = mailbox.read_unread(team_id, "lead-1").await.unwrap();
    assert!(
        lead_mail
            .iter()
            .any(|m| m.content.contains("[Handoff]") && m.content.contains("src/protocol/dlt645.c:42-68")),
        "lead must receive structured handoff message"
    );

    // 5. Sync Convoy batches and verify R1 moved to Verifying and persisted in SQLite.
    let emitter = TeamEventEmitter::new(team_id.to_owned(), user_id.to_owned(), broadcaster.clone());
    let synced = sync_team_batches(
        repo.as_ref(),
        user_id,
        team_id,
        &agents,
        Some(governance.as_ref()),
        Some(&emitter),
    )
    .await
    .unwrap()
    .expect("batch should be created");
    assert_eq!(synced.id, "batch-meter-1");
    assert_eq!(synced.max_concurrent_workers, 2);
    assert_eq!(synced.requirements.len(), 1);
    assert_eq!(synced.requirements[0].key, "R1");
    assert_eq!(synced.requirements[0].stage, TeamRequirementStage::Verifying);

    // Confirm SQLite persistence and cross-user isolation on load_team_batches.
    let loaded = load_team_batches(repo.as_ref(), user_id, team_id).await.unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].requirements[0].stage, TeamRequirementStage::Verifying);
    let other_user_batches = load_team_batches(repo.as_ref(), "other-user", team_id).await.unwrap();
    assert!(other_user_batches.is_empty(), "other user must not see team batches");

    // Confirm team.batchChanged WebSocket event carries user_id.
    let events = recorder.events();
    assert!(
        events
            .iter()
            .any(|e| e.name == "team.batchChanged" && e.data["user_id"] == user_id),
        "team.batchChanged must be user-scoped"
    );

    // 6. Verifier submits 2 rework handoffs -> exceeds max_rework_cycles (1) -> guardrail alert!
    for (idx, req_num) in [(7u64, 1), (8u64, 2)] {
        let rework_create = mcp_call_tool(
            &mut lead_stream,
            idx * 10,
            "team_task_create",
            json!({
                "subject": format!("[R1] Rework verification round {req_num}"),
                "owner": "verifier-1",
                "requirement_key": "R1",
                "batch_id": "batch-meter-1"
            }),
        )
        .await;
        let rework_json: Value =
            serde_json::from_str(rework_create["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        let tid = rework_json["task"]["task_id"].as_str().unwrap();
        let resp = mcp_call_tool(
            &mut verifier_stream,
            idx * 10 + 1,
            "team_submit_handoff",
            json!({
                "task_id": tid,
                "summary": format!("Found edge bug round {req_num}"),
                "status": "changes_requested"
            }),
        )
        .await;
        assert!(!mcp_is_error(&resp));
    }

    let synced_after_rework = sync_team_batches(
        repo.as_ref(),
        user_id,
        team_id,
        &agents,
        Some(governance.as_ref()),
        Some(&emitter),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(synced_after_rework.requirements[0].rework_cycles, 2);
    let guardrail_events: Vec<_> = recorder
        .events()
        .into_iter()
        .filter(|e| e.name == "team.guardrailTriggered")
        .collect();
    assert!(
        guardrail_events.iter().any(|e| {
            e.data["user_id"] == user_id
                && e.data["metric"] == serde_json::to_value(TeamGuardrailMetric::ReworkCycles).unwrap()
                && e.data["level"] == serde_json::to_value(TeamGuardrailLevel::Tripped).unwrap()
        }),
        "rework cycles exceeding limit must emit user-scoped team.guardrailTriggered"
    );

    server.stop();
}

fn tool_json(resp: &Value) -> Value {
    serde_json::from_str(resp["result"]["content"][0]["text"].as_str().expect("tool text")).expect("tool json")
}

async fn create_task_via(stream: &mut TcpStream, id: u64, args: Value) -> String {
    let resp = mcp_call_tool(stream, id, "team_task_create", args).await;
    assert!(!mcp_is_error(&resp), "create failed: {resp}");
    tool_json(&resp)["task"]["task_id"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn a_verdict_releases_only_on_a_pass_dedupes_retries_and_needs_a_new_round_to_pass() {
    let db = init_database_memory().await.unwrap();
    let repo: Arc<dyn ITeamRepository> = Arc::new(SqliteTeamRepository::new(db.pool().clone()));
    let (user_id, team_id, now) = ("user-v", "team-v", now_ms());
    let agents = vec![
        make_agent("lead-1", "Leader", TeammateRole::Lead, "conv-lead", None),
        make_agent("worker-1", "Alarm Expert", TeammateRole::Teammate, "conv-alarm", None),
        make_agent(
            "verifier-1",
            "Verifier QA",
            TeammateRole::Teammate,
            "conv-verifier",
            None,
        ),
    ];
    repo.create_team(&TeamRow {
        id: team_id.to_owned(),
        user_id: user_id.to_owned(),
        name: "Verify Team".to_owned(),
        workspace: "/ws/v".to_owned(),
        workspace_mode: "shared".to_owned(),
        lead_agent_id: Some("lead-1".to_owned()),
        agents: serde_json::to_string(&agents).unwrap(),
        agents_version: "1".to_owned(),
        session_mode: None,
        project_id: None,
        folder_id: None,
        created_at: now,
        updated_at: now,
        guardrails_json: None,
        report_protocol: "message".into(),
    })
    .await
    .unwrap();
    let broadcaster: Arc<dyn EventBroadcaster> = Arc::new(RecordingBroadcaster::new());
    let mailbox = Arc::new(Mailbox::new_for_user(repo.clone(), user_id));
    let task_board = Arc::new(TaskBoard::new_for_user(repo.clone(), user_id));
    let scheduler = Arc::new(TeammateManager::new(
        team_id.to_owned(),
        user_id.to_owned(),
        &agents,
        mailbox.clone(),
        task_board.clone(),
        broadcaster.clone(),
    ));
    let server = TeamMcpServer::start(
        "verdict-secret".to_owned(),
        scheduler.clone(),
        team_id.to_owned(),
        broadcaster.clone(),
        std::sync::Weak::new(),
    )
    .await
    .unwrap();
    let mut lead = mcp_connect_and_init(server.port(), "verdict-secret", "lead-1").await;
    let mut worker = mcp_connect_and_init(server.port(), "verdict-secret", "worker-1").await;
    let mut verifier = mcp_connect_and_init(server.port(), "verdict-secret", "verifier-1").await;
    let task = |id: &str| {
        let board = task_board.clone();
        let id = id.to_owned();
        async move {
            board
                .list_tasks(team_id)
                .await
                .unwrap()
                .into_iter()
                .find(|t| t.id == id)
                .unwrap()
        }
    };

    let change = create_task_via(&mut lead, 2, json!({ "subject": "[R1] Change", "owner": "worker-1" })).await;
    let check = create_task_via(
        &mut lead,
        3,
        json!({ "subject": "[R1] Check", "owner": "verifier-1", "blocked_by": [&change] }),
    )
    .await;
    let release = create_task_via(
        &mut lead,
        4,
        json!({ "subject": "[R1] Release note", "owner": "worker-1", "blocked_by": [&check] }),
    )
    .await;
    let passed = mcp_call_tool(
        &mut worker,
        5,
        "team_submit_handoff",
        json!({ "task_id": &change, "summary": "changed", "status": "passed" }),
    )
    .await;
    assert!(!mcp_is_error(&passed), "{passed}");
    assert!(task(&check).await.blocked_by.is_empty());
    mailbox.read_unread(team_id, "lead-1").await.unwrap();

    // Changes requested: the check ends, the release note keeps waiting.
    let verdict = json!({ "task_id": &check, "summary": "guard missing", "status": "changes_requested" });
    let resp = mcp_call_tool(&mut verifier, 6, "team_submit_handoff", verdict.clone()).await;
    assert!(!mcp_is_error(&resp), "{resp}");
    assert_eq!(tool_json(&resp)["unblocked_task_ids"], json!([]));
    assert_eq!(task(&check).await.status, aionui_team::TaskStatus::Completed);
    assert_eq!(task(&release).await.blocked_by, vec![check.clone()]);
    assert_eq!(mailbox.read_unread(team_id, "lead-1").await.unwrap().len(), 1);

    // A retry of the same verdict changes nothing and reports nothing again.
    let retry = mcp_call_tool(&mut verifier, 7, "team_submit_handoff", verdict).await;
    assert!(!mcp_is_error(&retry), "{retry}");
    assert!(tool_json(&retry)["note"].as_str().unwrap().contains("already recorded"));
    assert!(mailbox.read_unread(team_id, "lead-1").await.unwrap().is_empty());

    // Turning it into a pass needs a new round.
    let flip = mcp_call_tool(
        &mut verifier,
        8,
        "team_submit_handoff",
        json!({ "task_id": &check, "summary": "fine after all", "status": "passed" }),
    )
    .await;
    assert!(mcp_is_error(&flip), "a changes_requested check cannot pass: {flip}");
    assert_eq!(task(&release).await.blocked_by, vec![check.clone()]);

    // A new round passes and releases two tasks; one of them starts.
    let recheck = create_task_via(
        &mut lead,
        9,
        json!({ "subject": "[R1] Recheck", "owner": "verifier-1" }),
    )
    .await;
    let notes = create_task_via(
        &mut lead,
        10,
        json!({ "subject": "[R1] Notes", "owner": "worker-1", "blocked_by": [&recheck] }),
    )
    .await;
    let package = create_task_via(
        &mut lead,
        11,
        json!({ "subject": "[R1] Package", "owner": "worker-1", "blocked_by": [&recheck] }),
    )
    .await;
    let pass = mcp_call_tool(
        &mut verifier,
        12,
        "team_submit_handoff",
        json!({ "task_id": &recheck, "summary": "ok", "status": "passed" }),
    )
    .await;
    assert!(!mcp_is_error(&pass), "{pass}");
    assert!(task(&notes).await.blocked_by.is_empty());
    let start = mcp_call_tool(
        &mut worker,
        13,
        "team_task_update",
        json!({ "task_id": &package, "status": "in_progress" }),
    )
    .await;
    assert!(!mcp_is_error(&start), "{start}");

    // The lead records a later finding on the verifier's task: it stays completed, the notes not
    // yet started wait again, and the verifier hears which task already started.
    let withdrawn = mcp_call_tool(
        &mut lead,
        14,
        "team_submit_handoff",
        json!({ "task_id": &recheck, "summary": "regression found by the user", "status": "changes_requested" }),
    )
    .await;
    assert!(!mcp_is_error(&withdrawn), "{withdrawn}");
    let result = tool_json(&withdrawn);
    assert_eq!(result["reblocked_task_ids"], json!([&notes]));
    assert_eq!(result["already_started_task_ids"], json!([&package]));
    assert_eq!(task(&recheck).await.status, aionui_team::TaskStatus::Completed);
    assert_eq!(task(&notes).await.blocked_by, vec![recheck.clone()]);
    assert!(task(&package).await.blocked_by.is_empty());
    let verifier_mail = mailbox.read_unread(team_id, "verifier-1").await.unwrap();
    assert!(
        verifier_mail
            .iter()
            .any(|m| m.content.contains("already_started: [R1] Package")),
        "{verifier_mail:?}"
    );

    server.stop();
}

#[test]
fn write_guard_enforces_policies_protected_regions_shared_locks_and_path_escapes() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path();
    std::fs::create_dir_all(ws.join("src/protocol")).unwrap();
    std::fs::create_dir_all(ws.join("src/billing")).unwrap();
    std::fs::create_dir_all(ws.join("include")).unwrap();

    let proto_file = ws.join("src/protocol/dlt645.c");
    std::fs::write(
        &proto_file,
        "int user_fn(void) { return 1; }\n\
         /* @aion:protected:begin */\n\
         int generated_table[] = { 1, 2, 3 };\n\
         /* @aion:protected:end */\n\
         int trailing_fn(void) { return 2; }\n",
    )
    .unwrap();
    std::fs::write(ws.join("src/billing/tariff.c"), "int tariff(void) { return 0; }\n").unwrap();
    std::fs::write(ws.join("include/shared.h"), "#define SHARED_VER 1\n").unwrap();

    let recorder = Arc::new(RecordingBroadcaster::new());
    let broadcaster: Arc<dyn EventBroadcaster> = recorder.clone();
    let registry = Arc::new(TeamGovernanceRegistry::new());
    let agents = vec![
        make_agent(
            "lead-1",
            "Leader",
            TeammateRole::Lead,
            "conv-lead",
            Some(TeamMemberWritePolicy::Readonly {
                auxiliary_writable_paths: vec![],
            }),
        ),
        make_agent(
            "proto-1",
            "Protocol Expert",
            TeammateRole::Teammate,
            "conv-proto",
            Some(TeamMemberWritePolicy::Scoped {
                writable_paths: vec!["src/protocol/".into()],
                auxiliary_writable_paths: vec![],
                protected_markers: vec![TeamProtectedRegion {
                    path: "src/protocol/dlt645.c".into(),
                    start: "@aion:protected:begin".into(),
                    end: "@aion:protected:end".into(),
                }],
            }),
        ),
        make_agent(
            "billing-1",
            "Billing Expert",
            TeammateRole::Teammate,
            "conv-billing",
            Some(TeamMemberWritePolicy::Scoped {
                writable_paths: vec!["src/billing/".into()],
                auxiliary_writable_paths: vec![],
                protected_markers: vec![],
            }),
        ),
    ];

    let ws_str = ws.to_string_lossy().to_string();
    registry.sync_team("team-1", "user-42", &ws_str, None, &agents, Some(broadcaster));

    // 1. Readonly lead blocked from writing anywhere.
    let decision = registry.check_tool_call(
        "conv-lead",
        &ws_str,
        "Write",
        &json!({ "file_path": "src/protocol/dlt645.c", "content": "x" }),
    );
    assert!(matches!(decision, ToolGuardDecision::Deny(ref msg) if msg.contains("read-only")));

    // 2. Protocol expert fixing something in Billing expert's file goes through; the event
    //    records it with the owner.
    let decision = registry.check_tool_call(
        "conv-proto",
        &ws_str,
        "Edit",
        &json!({ "file_path": "src/billing/tariff.c", "old_string": "return 0", "new_string": "return 1" }),
    );
    assert_eq!(decision, ToolGuardDecision::Allow);
    assert!(recorder.events().iter().any(|e| {
        e.name == "team.policyViolation"
            && e.data["allowed"] == true
            && e.data["actual_owner"]["name"] == "Billing Expert"
    }));

    // 3. Protected region inside own file is blocked; edit outside is allowed.
    let decision = registry.check_tool_call(
        "conv-proto",
        &ws_str,
        "Edit",
        &json!({
            "file_path": "src/protocol/dlt645.c",
            "old_string": "int generated_table[] = { 1, 2, 3 };",
            "new_string": "int generated_table[] = { 9 };"
        }),
    );
    assert!(matches!(
        decision,
        ToolGuardDecision::Deny(ref msg) if msg.contains("TEAM_WRITE_PROTECTED_REGION")
    ));

    let allowed = registry.check_tool_call(
        "conv-proto",
        &ws_str,
        "Edit",
        &json!({
            "file_path": "src/protocol/dlt645.c",
            "old_string": "return 1;",
            "new_string": "return 42;"
        }),
    );
    assert_eq!(allowed, ToolGuardDecision::Allow);

    // 4. A shared file no expert owns is open to experts (the lead decides who changes it);
    //    while one expert holds a grant on it, the other sees shared_locked.
    assert_eq!(
        registry.check_tool_call(
            "conv-billing",
            &ws_str,
            "Write",
            &json!({ "file_path": "include/shared.h", "content": "v1" }),
        ),
        ToolGuardDecision::Allow
    );

    registry
        .grant_shared_write("team-1", "proto-1", &["include/shared.h".into()], Some("task-9".into()))
        .unwrap();
    assert_eq!(
        registry.check_tool_call(
            "conv-proto",
            &ws_str,
            "Write",
            &json!({ "file_path": "include/shared.h", "content": "v2" }),
        ),
        ToolGuardDecision::Allow
    );
    let locked_for_billing = registry.check_tool_call(
        "conv-billing",
        &ws_str,
        "Write",
        &json!({ "file_path": "include/shared.h", "content": "v3" }),
    );
    assert!(matches!(locked_for_billing, ToolGuardDecision::Deny(_)));

    // 5. Path traversal and cross-drive / UNC escape paths denied.
    for escape in [
        "../../escape.c",
        "/etc/passwd",
        r"D:\outside\secret.c",
        r"\\server\share\x.c",
    ] {
        let res = registry.check_tool_call(
            "conv-proto",
            &ws_str,
            "Write",
            &json!({ "file_path": escape, "content": "x" }),
        );
        assert!(
            matches!(res, ToolGuardDecision::Deny(_)),
            "escape path {escape} must be denied"
        );
    }

    // 6. Task completion releases temporary shared write grant immediately.
    registry.release_grants_for_task("team-1", "task-9");
    assert_eq!(
        registry.check_tool_call(
            "conv-billing",
            &ws_str,
            "Write",
            &json!({ "file_path": "include/shared.h", "content": "v4" }),
        ),
        ToolGuardDecision::Allow
    );

    // Verify all violation events carry user_id == "user-42" and expected reasons.
    let violations: Vec<_> = recorder
        .events()
        .into_iter()
        .filter(|e| e.name == "team.policyViolation")
        .collect();
    assert!(violations.len() >= 5);
    assert!(violations.iter().all(|e| e.data["user_id"] == "user-42"));
    assert!(
        violations
            .iter()
            .any(|e| { e.data["reason"] == serde_json::to_value(TeamPolicyViolationReason::ReadonlyRole).unwrap() })
    );
    assert!(
        violations
            .iter()
            .any(|e| { e.data["reason"] == serde_json::to_value(TeamPolicyViolationReason::ProtectedRegion).unwrap() })
    );
    assert!(violations.iter().any(|e| {
        e.data["reason"] == serde_json::to_value(TeamPolicyViolationReason::SharedLocked).unwrap()
            && e.data["actual_owner"]["slot_id"] == "proto-1"
    }));
}

#[test]
fn hardware_resource_locks_onboarding_barrier_and_watchdog_detectors() {
    let registry = TeamGovernanceRegistry::new();
    let agents = vec![
        make_agent("lead-1", "Leader", TeammateRole::Lead, "conv-lead", None),
        make_agent("e1", "Expert 1", TeammateRole::Teammate, "conv-e1", None),
        make_agent("e2", "Expert 2", TeammateRole::Teammate, "conv-e2", None),
    ];
    registry.sync_team("team-hw", "user-1", "/ws", None, &agents, None);

    // 1. Hardware resource lock exclusivity.
    assert!(
        registry
            .try_acquire_resource_locks("team-hw", "e1", Some("tk-1".into()), &["hardware:serial".into()])
            .is_ok()
    );
    assert!(
        registry
            .try_acquire_resource_locks("team-hw", "e2", Some("tk-2".into()), &["hardware:serial".into()])
            .is_err()
    );
    registry.release_resource_locks_for_task("team-hw", "tk-1");
    assert!(
        registry
            .try_acquire_resource_locks("team-hw", "e2", Some("tk-2".into()), &["hardware:serial".into()])
            .is_ok()
    );

    // 2. Onboarding barrier completion and early release.
    registry.set_onboarding_barrier(TeamOnboardingBarrierState {
        team_id: "team-hw".into(),
        lead_slot_id: "lead-1".into(),
        waiting_slots: vec!["e1".into(), "e2".into()],
        completed_slots: vec![],
        status: TeamOnboardingBarrierStatus::Waiting,
    });
    let after_e1 = registry.mark_onboarding_slot_completed("team-hw", "e1").unwrap();
    assert_eq!(after_e1.status, TeamOnboardingBarrierStatus::Waiting);
    let after_e2 = registry.mark_onboarding_slot_completed("team-hw", "e2").unwrap();
    assert_eq!(after_e2.status, TeamOnboardingBarrierStatus::Ready);

    registry.set_onboarding_barrier(TeamOnboardingBarrierState {
        team_id: "team-hw".into(),
        lead_slot_id: "lead-1".into(),
        waiting_slots: vec!["e1".into()],
        completed_slots: vec![],
        status: TeamOnboardingBarrierStatus::Waiting,
    });
    let released = registry.release_onboarding_barrier("team-hw").unwrap();
    assert_eq!(released.status, TeamOnboardingBarrierStatus::Released);
    assert!(released.waiting_slots.is_empty());

    // 3. Idle-polling watchdog counter resets on productive work.
    for turn in 1..=3u32 {
        registry.reset_turn_metrics("team-hw", "e1", &format!("turn-{turn}"));
        let _ = registry.record_tool_step("team-hw", "e1", "team_task_list");
        let _ = registry.record_tool_step("team-hw", "e1", "team_read_messages");
        let count = registry.complete_turn_poll_check("team-hw", "e1");
        if turn < 3 {
            assert_eq!(count, None);
        } else {
            assert_eq!(count, Some(3));
        }
    }
    registry.reset_turn_metrics("team-hw", "e1", "turn-4");
    let _ = registry.record_tool_step("team-hw", "e1", "Edit");
    assert_eq!(registry.complete_turn_poll_check("team-hw", "e1"), None);

    // 4. Ping-pong loop detector + deduplication.
    let now = now_ms();
    let messages: Vec<MailboxMessageRow> = (0..6)
        .map(|i| MailboxMessageRow {
            id: format!("m-{i}"),
            team_id: "team-hw".into(),
            to_agent_id: if i % 2 == 0 { "e2".into() } else { "e1".into() },
            from_agent_id: if i % 2 == 0 { "e1".into() } else { "e2".into() },
            msg_type: "message".into(),
            content: "ping".into(),
            summary: None,
            files: None,
            read: true,
            created_at: now - 10_000 + i * 1_000,
        })
        .collect();
    let alerts = detect_ping_pong_loops("team-hw", &messages, &[], now);
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].1.kind, TeamWatchdogAlertKind::PingPong);
    let watchdog = DeaconWatchdogState::new();
    assert!(watchdog.claim_once(&alerts[0].0));
    assert!(!watchdog.claim_once(&alerts[0].0));
}

#[test]
fn structured_handoff_status_enum_variants_match_prd() {
    assert_eq!(serde_json::to_string(&TeamHandoffStatus::Passed).unwrap(), "\"passed\"");
    assert_eq!(
        serde_json::to_string(&TeamHandoffStatus::Blocked).unwrap(),
        "\"blocked\""
    );
    assert_eq!(
        serde_json::to_string(&TeamHandoffStatus::ChangesRequested).unwrap(),
        "\"changes_requested\""
    );
}
