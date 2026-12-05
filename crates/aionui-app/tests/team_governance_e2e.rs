//! End-to-end HTTP + AppServices + TeamGovernanceRegistry integration tests for
//! Phase 2 (Governance & Guardrails) and Phase 3 (Convoy Orchestration & Onboarding Barrier).

mod common;

use aionui_ai_agent::{ConversationToolGuard, ToolGuardDecision};
use aionui_api_types::{TeamOnboardingBarrierState, TeamOnboardingBarrierStatus};
use aionui_common::now_ms;
use aionui_db::models::{TeamBatchRow, TeamRequirementRow};
use aionui_db::{ITeamRepository, SqliteTeamRepository};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

use common::{body_json, build_app, get_with_token, json_with_token, setup_and_login};

const TEST_ASSISTANT_ID: &str = "team-gov-e2e-assistant";
const TEST_AGENT_ID: &str = "2d23ff1c";

async fn seed_test_assistant(app: &mut axum::Router, services: &aionui_app::AppServices, token: &str, csrf: &str) {
    let command = std::env::current_exe()
        .expect("test executable path")
        .to_string_lossy()
        .to_string();
    let source_info = json!({ "binary_name": command }).to_string();

    sqlx::query(
        "UPDATE agent_metadata \
         SET agent_source = 'custom', agent_source_info = ?, command = ?, args = '[]', env = '[]', \
             updated_at = unixepoch('now','subsec') * 1000 \
         WHERE agent_id = ?",
    )
    .bind(&source_info)
    .bind(&command)
    .bind(TEST_AGENT_ID)
    .execute(services.database.pool())
    .await
    .expect("seed agent metadata");

    services
        .agent_registry
        .reload_one(TEST_AGENT_ID)
        .await
        .expect("reload agent registry");

    let req = json_with_token(
        "POST",
        "/api/assistants",
        json!({
            "id": TEST_ASSISTANT_ID,
            "name": "Governance E2E Assistant",
            "agent_id": TEST_AGENT_ID
        }),
        token,
        csrf,
    );
    let resp = app.clone().oneshot(req).await.unwrap();
    assert!(
        resp.status() == StatusCode::CREATED || resp.status() == StatusCode::CONFLICT,
        "unexpected assistant seed status: {}",
        resp.status()
    );
}

fn raw_post_with_token(uri: &str, body: Vec<u8>, content_type: Option<&str>, token: &str, csrf: &str) -> Request<Body> {
    let mut builder = Request::builder()
        .method("POST")
        .uri(uri)
        .header("authorization", format!("Bearer {token}"))
        .header("x-csrf-token", csrf)
        .header("cookie", format!("aionui-csrf-token={csrf}"));
    if let Some(ct) = content_type {
        builder = builder.header("content-type", ct);
    }
    builder.body(Body::from(body)).unwrap()
}

#[tokio::test]
async fn team_governance_and_orchestration_http_routes_e2e_and_cross_user_isolation() {
    let (mut app, services) = build_app().await;
    let (token_a, csrf_a) = setup_and_login(&mut app, &services, "admin", "password123").await;
    let (token_b, csrf_b) = setup_and_login(&mut app, &services, "alice", "password456").await;
    seed_test_assistant(&mut app, &services, &token_a, &csrf_a).await;

    let workspace_dir = tempfile::tempdir().unwrap();
    let workspace = workspace_dir.path().to_string_lossy().to_string();

    // 1. Create team with member write_policy and team guardrails.
    let create_req = json_with_token(
        "POST",
        "/api/teams",
        json!({
            "name": "Meter Governance Team",
            "workspace": workspace,
            "guardrails": {
                "max_steps_per_turn": 20,
                "max_concurrent_workers": 2,
                "token_budget": 100000
            },
            "agents": [
                {
                    "name": "Leader",
                    "role": "lead",
                    "model": "claude",
                    "assistant_id": TEST_ASSISTANT_ID,
                    "write_policy": { "mode": "readonly" }
                },
                {
                    "name": "Protocol Expert",
                    "role": "teammate",
                    "model": "claude",
                    "assistant_id": TEST_ASSISTANT_ID,
                    "write_policy": {
                        "mode": "scoped",
                        "writable_paths": ["src/protocol/"]
                    }
                }
            ]
        }),
        &token_a,
        &csrf_a,
    );
    let resp = app.clone().oneshot(create_req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let created: Value = body_json(resp).await;
    let team_id = created["data"]["id"].as_str().unwrap().to_owned();
    let agents = created["data"]["assistants"].as_array().unwrap();
    let lead = agents.iter().find(|a| a["role"] == "lead").unwrap();
    let worker = agents.iter().find(|a| a["role"] == "teammate").unwrap();
    let lead_slot_id = lead["slot_id"].as_str().unwrap().to_owned();
    let lead_conv_id = lead["conversation_id"].as_str().unwrap().to_owned();
    let worker_slot_id = worker["slot_id"].as_str().unwrap().to_owned();
    let worker_conv_id = worker["conversation_id"].as_str().unwrap().to_owned();

    // Confirm create response persisted write_policy + guardrails.
    assert_eq!(created["data"]["guardrails"]["max_steps_per_turn"], 20);
    assert_eq!(created["data"]["guardrails"]["max_concurrent_workers"], 2);
    assert_eq!(lead["write_policy"]["mode"], "readonly");
    assert_eq!(worker["write_policy"]["mode"], "scoped");

    // Confirm live AppServices.team_governance immediately enforces policies!
    assert!(matches!(
        services.team_governance.check_tool_call(
            &lead_conv_id,
            &workspace,
            "Write",
            &json!({ "file_path": "src/protocol/a.c", "content": "x" }),
        ),
        ToolGuardDecision::Deny(_)
    ));
    assert_eq!(
        services.team_governance.check_tool_call(
            &worker_conv_id,
            &workspace,
            "Write",
            &json!({ "file_path": "src/protocol/a.c", "content": "x" }),
        ),
        ToolGuardDecision::Allow
    );
    // A file no expert owns stays open to experts and closed to the read-only lead.
    assert_eq!(
        services.team_governance.check_tool_call(
            &worker_conv_id,
            &workspace,
            "Write",
            &json!({ "file_path": "include/shared.h", "content": "x" }),
        ),
        ToolGuardDecision::Allow
    );
    assert!(matches!(
        services.team_governance.check_tool_call(
            &lead_conv_id,
            &workspace,
            "Write",
            &json!({ "file_path": "include/shared.h", "content": "x" }),
        ),
        ToolGuardDecision::Deny(_)
    ));

    // 2. PATCH /api/teams/:id/guardrails updates DB and live registry.
    let patch_resp = app
        .clone()
        .oneshot(json_with_token(
            "PATCH",
            &format!("/api/teams/{team_id}/guardrails"),
            json!({
                "max_steps_per_turn": 35,
                "max_rework_cycles": 3,
                "max_concurrent_workers": 3,
                "token_budget": 250000
            }),
            &token_a,
            &csrf_a,
        ))
        .await
        .unwrap();
    assert_eq!(patch_resp.status(), StatusCode::OK);
    let patched: Value = body_json(patch_resp).await;
    assert_eq!(patched["data"]["max_steps_per_turn"], 35);
    assert_eq!(patched["data"]["max_rework_cycles"], 3);
    assert_eq!(
        services.team_governance.guardrails_for(&team_id).max_steps_per_turn,
        Some(35)
    );

    // Verify GET /api/teams/:id returns updated guardrails from SQLite.
    let get_resp = app
        .clone()
        .oneshot(get_with_token(&format!("/api/teams/{team_id}"), &token_a))
        .await
        .unwrap();
    assert_eq!(get_resp.status(), StatusCode::OK);
    let fetched: Value = body_json(get_resp).await;
    assert_eq!(fetched["data"]["guardrails"]["max_steps_per_turn"], 35);
    assert_eq!(fetched["data"]["guardrails"]["token_budget"], 250000);

    // 3. POST /api/teams/:id/agents/:slot_id/write-grants (bad paths + happy path + conflict).
    let empty_paths = app
        .clone()
        .oneshot(json_with_token(
            "POST",
            &format!("/api/teams/{team_id}/agents/{worker_slot_id}/write-grants"),
            json!({ "paths": [] }),
            &token_a,
            &csrf_a,
        ))
        .await
        .unwrap();
    assert_eq!(empty_paths.status(), StatusCode::BAD_REQUEST);

    let unknown_slot = app
        .clone()
        .oneshot(json_with_token(
            "POST",
            &format!("/api/teams/{team_id}/agents/no-such-slot/write-grants"),
            json!({ "paths": ["include/shared.h"] }),
            &token_a,
            &csrf_a,
        ))
        .await
        .unwrap();
    assert_eq!(unknown_slot.status(), StatusCode::NOT_FOUND);

    let grant_ok = app
        .clone()
        .oneshot(json_with_token(
            "POST",
            &format!("/api/teams/{team_id}/agents/{worker_slot_id}/write-grants"),
            json!({ "paths": ["include/shared.h"], "task_id": "tk-shared" }),
            &token_a,
            &csrf_a,
        ))
        .await
        .unwrap();
    assert_eq!(grant_ok.status(), StatusCode::OK);
    assert_eq!(
        services.team_governance.check_tool_call(
            &worker_conv_id,
            &workspace,
            "Write",
            &json!({ "file_path": "include/shared.h", "content": "ok" }),
        ),
        ToolGuardDecision::Allow
    );

    // Conflicting grant to another slot while held returns 400.
    let grant_conflict = app
        .clone()
        .oneshot(json_with_token(
            "POST",
            &format!("/api/teams/{team_id}/agents/{lead_slot_id}/write-grants"),
            json!({ "paths": ["include/shared.h"] }),
            &token_a,
            &csrf_a,
        ))
        .await
        .unwrap();
    assert_eq!(grant_conflict.status(), StatusCode::BAD_REQUEST);

    // 4. GET /api/teams/:id/batches returns persisted Convoy batches.
    let repo = SqliteTeamRepository::new(services.database.pool().clone());
    let now = now_ms();
    repo.upsert_batch(
        "system_default_user",
        &TeamBatchRow {
            id: "batch-e2e".into(),
            team_id: team_id.clone(),
            status: "running".into(),
            max_concurrent_workers: 3,
            created_at: now,
            updated_at: now,
        },
    )
    .await
    .unwrap();
    repo.upsert_requirement(
        "system_default_user",
        &TeamRequirementRow {
            id: "req-e2e-1".into(),
            batch_id: "batch-e2e".into(),
            team_id: team_id.clone(),
            req_key: "R1".into(),
            title: "Add tariff parser".into(),
            stage: "verifying".into(),
            owner_slots: format!(r#"["{worker_slot_id}"]"#),
            rework_cycles: 1,
            task_ids: r#"["tk-1","tk-2"]"#.into(),
            handoffs_json: "[]".into(),
            resource_locks_json: r#"["hardware:serial"]"#.into(),
            created_at: now,
            updated_at: now,
        },
    )
    .await
    .unwrap();

    let batches_resp = app
        .clone()
        .oneshot(get_with_token(&format!("/api/teams/{team_id}/batches"), &token_a))
        .await
        .unwrap();
    assert_eq!(batches_resp.status(), StatusCode::OK);
    let batches_json: Value = body_json(batches_resp).await;
    let batches = batches_json["data"].as_array().unwrap();
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0]["id"], "batch-e2e");
    assert_eq!(batches[0]["requirements"][0]["key"], "R1");
    assert_eq!(batches[0]["requirements"][0]["stage"], "verifying");

    // 5. POST /api/teams/:id/onboarding/release handles empty body, JSON body, and rejects malformed JSON.
    services
        .team_governance
        .set_onboarding_barrier(TeamOnboardingBarrierState {
            team_id: team_id.clone(),
            lead_slot_id: lead_slot_id.clone(),
            waiting_slots: vec![worker_slot_id.clone()],
            completed_slots: vec![],
            status: TeamOnboardingBarrierStatus::Waiting,
        });
    let empty_release = app
        .clone()
        .oneshot(raw_post_with_token(
            &format!("/api/teams/{team_id}/onboarding/release"),
            Vec::new(),
            None,
            &token_a,
            &csrf_a,
        ))
        .await
        .unwrap();
    assert_eq!(empty_release.status(), StatusCode::OK);
    assert_eq!(
        services.team_governance.onboarding_barrier(&team_id).unwrap().status,
        TeamOnboardingBarrierStatus::Released
    );

    let bad_json_release = app
        .clone()
        .oneshot(raw_post_with_token(
            &format!("/api/teams/{team_id}/onboarding/release"),
            b"{not-json".to_vec(),
            Some("application/json"),
            &token_a,
            &csrf_a,
        ))
        .await
        .unwrap();
    assert_eq!(bad_json_release.status(), StatusCode::BAD_REQUEST);

    // 6. Cross-user isolation: User B gets 404 on every new route and cannot mutate User A's team.
    let b_patch = app
        .clone()
        .oneshot(json_with_token(
            "PATCH",
            &format!("/api/teams/{team_id}/guardrails"),
            json!({ "max_steps_per_turn": 999 }),
            &token_b,
            &csrf_b,
        ))
        .await
        .unwrap();
    assert_eq!(b_patch.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        services.team_governance.guardrails_for(&team_id).max_steps_per_turn,
        Some(35)
    );

    let b_grant = app
        .clone()
        .oneshot(json_with_token(
            "POST",
            &format!("/api/teams/{team_id}/agents/{worker_slot_id}/write-grants"),
            json!({ "paths": ["src/other.c"] }),
            &token_b,
            &csrf_b,
        ))
        .await
        .unwrap();
    assert_eq!(b_grant.status(), StatusCode::NOT_FOUND);

    let b_batches = app
        .clone()
        .oneshot(get_with_token(&format!("/api/teams/{team_id}/batches"), &token_b))
        .await
        .unwrap();
    assert_eq!(b_batches.status(), StatusCode::NOT_FOUND);

    let b_release = app
        .clone()
        .oneshot(raw_post_with_token(
            &format!("/api/teams/{team_id}/onboarding/release"),
            b"{}".to_vec(),
            Some("application/json"),
            &token_b,
            &csrf_b,
        ))
        .await
        .unwrap();
    assert_eq!(b_release.status(), StatusCode::NOT_FOUND);
}
