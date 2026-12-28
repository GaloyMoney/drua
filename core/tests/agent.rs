use std::collections::HashMap;
use std::sync::Arc;

use drua_core::agent::{AgentRole, Agents, AgentsConfig, ModelDefaults, RoleConfig};
use drua_core::primitives::{
    AuthScope, AuthSubject, ChatOutputEvent, ContextGeneration, McpCredsId, ProjectId, SandboxId,
    UserId,
};
use drua_core::sandbox::{SandboxConfig, Sandboxes};
use drua_core::toolset::{ToolSets, ToolSetsConfig, ToolSetsError, TopLevelTool};
use llm::prompt::AssistantBlock;
use llm::response::StopReason;
use llm::{PromptRequest, PromptResponse, PromptResult, Usage};
use rmcp::model::{CallToolResult, ContentBlock, JsonObject};
use tokio::sync::mpsc;

const PG_CON: &str = "postgres://user:password@localhost:5432/drua";

async fn pool() -> sqlx::PgPool {
    let url = std::env::var("DATABASE_URL").unwrap_or_else(|_| PG_CON.to_string());
    sqlx::PgPool::connect(&url).await.expect("connect to pg")
}

/// Inserts a bare project row so foreign keys (agents.project_id, etc.)
/// resolve in tests that don't go through `Projects::create`.
async fn insert_project(pool: &sqlx::PgPool) -> ProjectId {
    let id = ProjectId::new();
    let name = format!("test-project-{}", uuid::Uuid::from(id));
    sqlx::query("INSERT INTO projects (id, name, created_at) VALUES ($1, $2, NOW())")
        .bind(id)
        .bind(&name)
        .execute(pool)
        .await
        .expect("insert project");
    id
}

/// Builds a minimal `Agents` (+ shared `Sandboxes`) wired against a real
/// pool. The prompt-request channel is dropped on the receiver side; tests
/// that exercise `delete` / `list` don't dispatch prompts.
async fn build_agents(pool: &sqlx::PgPool) -> (Agents, Arc<Sandboxes>) {
    let (prompt_tx, _prompt_rx) = mpsc::channel::<PromptRequest>(64);

    let model_name = "claude-haiku-4-5-20251001".to_string();
    let mut builtin_roles = HashMap::new();
    builtin_roles.insert(
        AgentRole::ProjectLead,
        RoleConfig {
            chain: Some(llm::ModelChain::new(model_name.clone())),
            compaction: Default::default(),
            breaker: Default::default(),
        },
    );
    builtin_roles.insert(
        AgentRole::Agent,
        RoleConfig {
            chain: Some(llm::ModelChain::new(model_name.clone())),
            compaction: Default::default(),
            breaker: Default::default(),
        },
    );
    builtin_roles.insert(
        AgentRole::WorkflowStepAgent,
        RoleConfig {
            chain: Some(llm::ModelChain::new(model_name.clone())),
            compaction: Default::default(),
            breaker: Default::default(),
        },
    );
    let mut models = HashMap::new();
    models.insert(
        model_name.clone(),
        ModelDefaults {
            model: model_name,
            max_tokens_per_response: 1024,
            context_window_tokens: 200_000,
            effort: None,
            cache_ttl_seconds: None,
        },
    );
    let config = AgentsConfig {
        builtin_roles,
        models,
        ..Default::default()
    };

    let toolsets = Arc::new(
        ToolSets::init(ToolSetsConfig::default(), None, None, None)
            .await
            .expect("init toolsets"),
    );
    let sandboxes = Arc::new(
        Sandboxes::init(
            pool,
            SandboxConfig::default(),
            std::sync::Arc::new(drua_git_proxy::Allowlist::default()),
        )
        .await
        .expect("init sandboxes"),
    );
    let skills = Arc::new(drua_core::skill::Skills::new_without_library(
        pool,
        Arc::clone(&sandboxes),
    ));
    let agents = Agents::new(
        pool,
        config,
        toolsets,
        prompt_tx,
        Arc::clone(&sandboxes),
        skills,
        None,
        ContextGeneration::new(),
        Arc::new(drua_core::library::SpaceMounts::empty()),
    );
    (agents, sandboxes)
}

#[tokio::test]
async fn send_message_round_trip_via_prompt_channel() {
    let pool = pool().await;

    let (prompt_tx, mut prompt_rx) = mpsc::channel::<PromptRequest>(64);

    let model_name = "claude-haiku-4-5-20251001".to_string();
    let mut builtin_roles = HashMap::new();
    builtin_roles.insert(
        AgentRole::ProjectLead,
        RoleConfig {
            chain: Some(llm::ModelChain::new(model_name.clone())),
            compaction: Default::default(),
            breaker: Default::default(),
        },
    );
    let mut models = HashMap::new();
    models.insert(
        model_name.clone(),
        ModelDefaults {
            model: model_name,
            max_tokens_per_response: 1024,
            context_window_tokens: 200_000,
            effort: None,
            cache_ttl_seconds: None,
        },
    );
    let config = AgentsConfig {
        builtin_roles,
        models,
        ..Default::default()
    };

    let toolsets = Arc::new(
        ToolSets::init(ToolSetsConfig::default(), None, None, None)
            .await
            .expect("init toolsets"),
    );

    let sandboxes = Arc::new(
        Sandboxes::init(
            &pool,
            SandboxConfig::default(),
            std::sync::Arc::new(drua_git_proxy::Allowlist::default()),
        )
        .await
        .expect("init sandboxes"),
    );
    let skills = Arc::new(drua_core::skill::Skills::new_without_library(
        &pool,
        Arc::clone(&sandboxes),
    ));
    let agents = Agents::new(
        &pool,
        config,
        toolsets,
        prompt_tx,
        Arc::clone(&sandboxes),
        Arc::clone(&skills),
        None,
        ContextGeneration::new(),
        Arc::new(drua_core::library::SpaceMounts::empty()),
    );

    let sub = AuthSubject::User(UserId::new());
    let agent = agents
        .create_project_lead(&sub, ProjectId::new(), "lead", "test-project")
        .await
        .expect("create agent");

    let mut events_rx = agents
        .send_message(sub, agent.id, "Hello agent".to_string())
        .await
        .expect("send_message");

    // Evaluator side: receive the dispatched prompt request, send one
    // PromptResponse with a single text block + usage metadata, then drop the
    // response channel so the forwarder loop terminates on its own.
    let request = prompt_rx.recv().await.expect("prompt request dispatched");
    request
        .response_channel
        .send(Ok(PromptResult::Complete(PromptResponse {
            content: vec![AssistantBlock::Text {
                text: "Hi user".to_string(),
            }],
            usage: Usage {
                input_tokens: 5,
                output_tokens: 3,
                ..Default::default()
            },
            stop_reason: None,
            model_used: None,
            upstream_provider: None,
            finish_reason: None,
            upstream_error: None,
            malformed_tool_calls: Vec::new(),
        })))
        .expect("send response");

    // Drain the ChatOutputEvent channel until the forwarder closes it.
    let mut events = Vec::new();
    while let Some(event) = events_rx.recv().await {
        events.push(event);
    }

    assert_eq!(
        events.len(),
        3,
        "expected user echo + assistant text + done, got {events:?}"
    );

    match &events[0] {
        ChatOutputEvent::UserMessage { text, .. } => assert_eq!(text, "Hello agent"),
        other => panic!("event[0] should be UserMessage, got {other:?}"),
    }
    match &events[1] {
        ChatOutputEvent::AssistantText { text } => assert_eq!(text, "Hi user"),
        other => panic!("event[1] should be AssistantText, got {other:?}"),
    }
    match &events[2] {
        ChatOutputEvent::AssistantDone {
            input_tokens,
            output_tokens,
            ..
        } => {
            assert_eq!(*input_tokens, 5);
            assert_eq!(*output_tokens, 3);
        }
        other => panic!("event[2] should be Done, got {other:?}"),
    }
}

/// A registered top-level tool that always returns "pong". Lets us drive a
/// real tool-call round trip end-to-end.
struct PingTool {
    schema: serde_json::Value,
}

impl PingTool {
    fn new() -> Self {
        Self {
            schema: serde_json::json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false,
            }),
        }
    }
}

#[async_trait::async_trait]
impl TopLevelTool for PingTool {
    fn name(&self) -> &str {
        "ping"
    }
    fn description(&self) -> &str {
        "Returns pong. Test-only tool."
    }
    fn input_schema(&self) -> &serde_json::Value {
        &self.schema
    }
    async fn call(
        &self,
        _subject: &AuthSubject,
        _arguments: Option<JsonObject>,
    ) -> Result<CallToolResult, ToolSetsError> {
        Ok(CallToolResult::success(vec![ContentBlock::text("pong")]))
    }
}

#[tokio::test]
async fn send_message_dispatches_registered_tool_call() {
    let pool = pool().await;

    let (prompt_tx, mut prompt_rx) = mpsc::channel::<PromptRequest>(64);

    let model_name = "claude-haiku-4-5-20251001".to_string();
    let mut builtin_roles = HashMap::new();
    builtin_roles.insert(
        AgentRole::ProjectLead,
        RoleConfig {
            chain: Some(llm::ModelChain::new(model_name.clone())),
            compaction: Default::default(),
            breaker: Default::default(),
        },
    );
    let mut models = HashMap::new();
    models.insert(
        model_name.clone(),
        ModelDefaults {
            model: model_name,
            max_tokens_per_response: 1024,
            context_window_tokens: 200_000,
            effort: None,
            cache_ttl_seconds: None,
        },
    );
    let config = AgentsConfig {
        builtin_roles,
        models,
        ..Default::default()
    };

    // Build ToolSets, register the test tool, then share via Arc.
    let toolsets = ToolSets::init(ToolSetsConfig::default(), None, None, None)
        .await
        .expect("init toolsets");
    toolsets.register_top_level(PingTool::new());
    let toolsets = Arc::new(toolsets);

    let sandboxes = Arc::new(
        Sandboxes::init(
            &pool,
            SandboxConfig::default(),
            std::sync::Arc::new(drua_git_proxy::Allowlist::default()),
        )
        .await
        .expect("init sandboxes"),
    );
    let skills = Arc::new(drua_core::skill::Skills::new_without_library(
        &pool,
        Arc::clone(&sandboxes),
    ));
    let agents = Agents::new(
        &pool,
        config,
        toolsets,
        prompt_tx,
        Arc::clone(&sandboxes),
        Arc::clone(&skills),
        None,
        ContextGeneration::new(),
        Arc::new(drua_core::library::SpaceMounts::empty()),
    );

    let sub = AuthSubject::User(UserId::new());
    let agent = agents
        .create_project_lead(&sub, ProjectId::new(), "lead", "test-project")
        .await
        .expect("create agent");

    let mut events_rx = agents
        .send_message(sub, agent.id, "Call ping".to_string())
        .await
        .expect("send_message");

    // First turn: respond with a tool_use block calling `ping`.
    let request = prompt_rx.recv().await.expect("first prompt request");
    assert!(
        request.prompt.tools.iter().any(|t| t.name == "ping"),
        "first prompt's tools should include `ping`, got {:?}",
        request
            .prompt
            .tools
            .iter()
            .map(|t| &t.name)
            .collect::<Vec<_>>(),
    );
    request
        .response_channel
        .send(Ok(PromptResult::Complete(PromptResponse {
            content: vec![AssistantBlock::ToolUse {
                id: "tu_1".to_string(),
                name: "ping".to_string(),
                input: serde_json::json!({}),
            }],
            usage: Usage {
                input_tokens: 7,
                output_tokens: 4,
                ..Default::default()
            },
            stop_reason: Some(StopReason::ToolUse),
            model_used: None,
            upstream_provider: None,
            finish_reason: None,
            upstream_error: None,
            malformed_tool_calls: Vec::new(),
        })))
        .expect("send first response");

    // Second turn: the agent should now dispatch a follow-up request that
    // includes the tool result. Reply with a final text block.
    let request = prompt_rx
        .recv()
        .await
        .expect("second prompt request after tool result");
    request
        .response_channel
        .send(Ok(PromptResult::Complete(PromptResponse {
            content: vec![AssistantBlock::Text {
                text: "all done".to_string(),
            }],
            usage: Usage {
                input_tokens: 9,
                output_tokens: 2,
                ..Default::default()
            },
            stop_reason: None,
            model_used: None,
            upstream_provider: None,
            finish_reason: None,
            upstream_error: None,
            malformed_tool_calls: Vec::new(),
        })))
        .expect("send second response");

    let mut events = Vec::new();
    while let Some(event) = events_rx.recv().await {
        events.push(event);
    }

    // Expected sequence:
    //   UserMessage echo
    //   ToolCallStart { name: ping }
    //   ToolCallInputDelta { partial_json: "{}" }
    //   ToolResult { name: ping, is_error: false }
    //   AssistantText { text: "all done" }
    //   Done { turns: 2, input_tokens: 16, output_tokens: 6 }
    assert_eq!(events.len(), 6, "unexpected event sequence: {events:?}");

    assert!(
        matches!(&events[0], ChatOutputEvent::UserMessage { text, .. } if text == "Call ping"),
        "event[0] should be UserMessage, got {:?}",
        events[0]
    );
    assert!(
        matches!(&events[1], ChatOutputEvent::ToolCallStart { name } if name == "ping"),
        "event[1] should be ToolCallStart(ping), got {:?}",
        events[1]
    );
    assert!(
        matches!(&events[2], ChatOutputEvent::ToolCallInputDelta { .. }),
        "event[2] should be ToolCallInputDelta, got {:?}",
        events[2]
    );
    match &events[3] {
        ChatOutputEvent::ToolResult {
            name,
            is_error,
            content,
        } => {
            assert_eq!(name, "ping");
            assert!(!is_error, "ping tool should succeed");
            assert!(content.is_some(), "content should be populated");
        }
        other => panic!("event[3] should be ToolResult, got {other:?}"),
    }
    assert!(
        matches!(&events[4], ChatOutputEvent::AssistantText { text } if text == "all done"),
        "event[4] should be AssistantText, got {:?}",
        events[4]
    );
    match &events[5] {
        ChatOutputEvent::AssistantDone {
            turns,
            input_tokens,
            output_tokens,
            ..
        } => {
            assert_eq!(*turns, 2, "should count both LLM rounds");
            assert_eq!(*input_tokens, 16);
            assert_eq!(*output_tokens, 6);
        }
        other => panic!("event[5] should be Done, got {other:?}"),
    }
}

struct AlwaysFailingTool {
    schema: serde_json::Value,
}

impl AlwaysFailingTool {
    fn new() -> Self {
        Self {
            schema: serde_json::json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false,
            }),
        }
    }
}

#[async_trait::async_trait]
impl TopLevelTool for AlwaysFailingTool {
    fn name(&self) -> &str {
        "bad_tool"
    }
    fn description(&self) -> &str {
        "Always errors. Test-only tool."
    }
    fn input_schema(&self) -> &serde_json::Value {
        &self.schema
    }
    async fn call(
        &self,
        _subject: &AuthSubject,
        _arguments: Option<JsonObject>,
    ) -> Result<CallToolResult, ToolSetsError> {
        Ok(CallToolResult::error(vec![ContentBlock::text("boom")]))
    }
}

#[tokio::test]
async fn identical_failing_tool_calls_advance_chain_to_fallback() {
    let pool = pool().await;

    let (prompt_tx, mut prompt_rx) = mpsc::channel::<PromptRequest>(64);

    let primary_model = "claude-haiku-4-5-20251001".to_string();
    let fallback_model = "claude-haiku-4-5-fallback".to_string();
    let mut builtin_roles = HashMap::new();
    builtin_roles.insert(
        AgentRole::ProjectLead,
        RoleConfig {
            chain: Some(
                llm::ModelChain::new(primary_model.clone()).with_fallback(fallback_model.clone()),
            ),
            compaction: Default::default(),
            breaker: Default::default(),
        },
    );
    let mut models = HashMap::new();
    for name in [&primary_model, &fallback_model] {
        models.insert(
            name.clone(),
            ModelDefaults {
                model: name.clone(),
                max_tokens_per_response: 1024,
                context_window_tokens: 200_000,
                effort: None,
                cache_ttl_seconds: None,
            },
        );
    }
    let config = AgentsConfig {
        builtin_roles,
        models,
        ..Default::default()
    };

    let toolsets = ToolSets::init(ToolSetsConfig::default(), None, None, None)
        .await
        .expect("init toolsets");
    toolsets.register_top_level(AlwaysFailingTool::new());
    let toolsets = Arc::new(toolsets);

    let sandboxes = Arc::new(
        Sandboxes::init(
            &pool,
            SandboxConfig::default(),
            std::sync::Arc::new(drua_git_proxy::Allowlist::default()),
        )
        .await
        .expect("init sandboxes"),
    );
    let skills = Arc::new(drua_core::skill::Skills::new_without_library(
        &pool,
        Arc::clone(&sandboxes),
    ));
    let agents = Agents::new(
        &pool,
        config,
        toolsets,
        prompt_tx,
        Arc::clone(&sandboxes),
        Arc::clone(&skills),
        None,
        ContextGeneration::new(),
        Arc::new(drua_core::library::SpaceMounts::empty()),
    );

    let sub = AuthSubject::User(UserId::new());
    let agent = agents
        .create_project_lead(&sub, ProjectId::new(), "lead", "test-project")
        .await
        .expect("create agent");

    let mut events_rx = agents
        .send_message(sub, agent.id, "Call bad_tool".to_string())
        .await
        .expect("send_message");

    let input = serde_json::json!({});
    for i in 0..3 {
        let request = prompt_rx
            .recv()
            .await
            .unwrap_or_else(|| panic!("prompt request #{i}"));
        assert_eq!(
            request.prompt.chain.primary.name, primary_model,
            "turn {i} should still be on the primary model"
        );
        request
            .response_channel
            .send(Ok(PromptResult::Complete(PromptResponse {
                content: vec![AssistantBlock::ToolUse {
                    id: format!("tu_{i}"),
                    name: "bad_tool".to_string(),
                    input: input.clone(),
                }],
                usage: Usage {
                    input_tokens: 5,
                    output_tokens: 3,
                    ..Default::default()
                },
                stop_reason: Some(StopReason::ToolUse),
                model_used: None,
                upstream_provider: None,
                finish_reason: None,
                upstream_error: None,
                malformed_tool_calls: Vec::new(),
            })))
            .unwrap_or_else(|_| panic!("send response #{i}"));
    }

    let fourth = prompt_rx
        .recv()
        .await
        .expect("4th prompt request after chain advance");
    assert_eq!(
        fourth.prompt.chain.primary.name, fallback_model,
        "identical failing call should have advanced the chain to the fallback"
    );

    fourth
        .response_channel
        .send(Ok(PromptResult::Complete(PromptResponse {
            content: vec![AssistantBlock::Text {
                text: "recovered on fallback".to_string(),
            }],
            usage: Usage::default(),
            stop_reason: None,
            model_used: None,
            upstream_provider: None,
            finish_reason: None,
            upstream_error: None,
            malformed_tool_calls: Vec::new(),
        })))
        .expect("send fallback response");

    while events_rx.recv().await.is_some() {}
}

#[tokio::test]
async fn identical_failing_tool_calls_without_fallback_error_the_turn() {
    let pool = pool().await;

    let (prompt_tx, mut prompt_rx) = mpsc::channel::<PromptRequest>(64);

    let model_name = "claude-haiku-4-5-20251001".to_string();
    let mut builtin_roles = HashMap::new();
    builtin_roles.insert(
        AgentRole::ProjectLead,
        RoleConfig {
            chain: Some(llm::ModelChain::new(model_name.clone())),
            compaction: Default::default(),
            breaker: Default::default(),
        },
    );
    let mut models = HashMap::new();
    models.insert(
        model_name.clone(),
        ModelDefaults {
            model: model_name,
            max_tokens_per_response: 1024,
            context_window_tokens: 200_000,
            effort: None,
            cache_ttl_seconds: None,
        },
    );
    let config = AgentsConfig {
        builtin_roles,
        models,
        ..Default::default()
    };

    let toolsets = ToolSets::init(ToolSetsConfig::default(), None, None, None)
        .await
        .expect("init toolsets");
    toolsets.register_top_level(AlwaysFailingTool::new());
    let toolsets = Arc::new(toolsets);

    let sandboxes = Arc::new(
        Sandboxes::init(
            &pool,
            SandboxConfig::default(),
            std::sync::Arc::new(drua_git_proxy::Allowlist::default()),
        )
        .await
        .expect("init sandboxes"),
    );
    let skills = Arc::new(drua_core::skill::Skills::new_without_library(
        &pool,
        Arc::clone(&sandboxes),
    ));
    let agents = Agents::new(
        &pool,
        config,
        toolsets,
        prompt_tx,
        Arc::clone(&sandboxes),
        Arc::clone(&skills),
        None,
        ContextGeneration::new(),
        Arc::new(drua_core::library::SpaceMounts::empty()),
    );

    let sub = AuthSubject::User(UserId::new());
    let agent = agents
        .create_project_lead(&sub, ProjectId::new(), "lead", "test-project")
        .await
        .expect("create agent");

    let mut events_rx = agents
        .send_message(sub, agent.id, "Call bad_tool".to_string())
        .await
        .expect("send_message");

    let input = serde_json::json!({});
    for i in 0..3 {
        let request = prompt_rx
            .recv()
            .await
            .unwrap_or_else(|| panic!("prompt request #{i}"));
        request
            .response_channel
            .send(Ok(PromptResult::Complete(PromptResponse {
                content: vec![AssistantBlock::ToolUse {
                    id: format!("tu_{i}"),
                    name: "bad_tool".to_string(),
                    input: input.clone(),
                }],
                usage: Usage {
                    input_tokens: 5,
                    output_tokens: 3,
                    ..Default::default()
                },
                stop_reason: Some(StopReason::ToolUse),
                model_used: None,
                upstream_provider: None,
                finish_reason: None,
                upstream_error: None,
                malformed_tool_calls: Vec::new(),
            })))
            .unwrap_or_else(|_| panic!("send response #{i}"));
    }

    assert!(
        prompt_rx.try_recv().is_err(),
        "chain has no fallback; the loop must not send another prompt request"
    );

    let mut events = Vec::new();
    while let Some(event) = events_rx.recv().await {
        events.push(event);
    }
    let last = events.last().expect("at least one event");
    match last {
        ChatOutputEvent::Error { message } => {
            assert!(
                message.contains("breaker tripped"),
                "error should name the breaker: {message}"
            );
        }
        other => panic!("expected ChatOutputEvent::Error, got {other:?}"),
    }
}

/// A registered top-level tool whose call never returns — it signals entry
/// then parks forever. Lets a test freeze an agent in a persisted ToolUse
/// turn (assistant requested the tool, no result recorded), the exact state a
/// worker killed mid-tool-call leaves behind.
struct HangingTool {
    schema: serde_json::Value,
    entered: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

impl HangingTool {
    fn new(entered: tokio::sync::oneshot::Sender<()>) -> Self {
        Self {
            schema: serde_json::json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false,
            }),
            entered: std::sync::Mutex::new(Some(entered)),
        }
    }
}

#[async_trait::async_trait]
impl TopLevelTool for HangingTool {
    fn name(&self) -> &str {
        "hang"
    }
    fn description(&self) -> &str {
        "Never returns. Test-only tool."
    }
    fn input_schema(&self) -> &serde_json::Value {
        &self.schema
    }
    async fn call(
        &self,
        _subject: &AuthSubject,
        _arguments: Option<JsonObject>,
    ) -> Result<CallToolResult, ToolSetsError> {
        if let Some(tx) = self.entered.lock().unwrap().take() {
            let _ = tx.send(());
        }
        std::future::pending::<()>().await;
        unreachable!("hang tool never resolves")
    }
}

/// A worker that dies mid-tool-call leaves the session in a ToolUse turn with
/// no result. On job retry the executor re-drives the *same* agent via
/// `resume_message`, which must close the interrupted tool_use and continue —
/// regardless of which tool was in flight — rather than dead-end.
#[tokio::test]
async fn resume_message_continues_past_interrupted_tool_call() {
    use std::time::Duration;

    let pool = pool().await;
    let (prompt_tx, mut prompt_rx) = mpsc::channel::<PromptRequest>(64);

    let model_name = "claude-haiku-4-5-20251001".to_string();
    let mut builtin_roles = HashMap::new();
    builtin_roles.insert(
        AgentRole::ProjectLead,
        RoleConfig {
            chain: Some(llm::ModelChain::new(model_name.clone())),
            compaction: Default::default(),
            breaker: Default::default(),
        },
    );
    let mut models = HashMap::new();
    models.insert(
        model_name.clone(),
        ModelDefaults {
            model: model_name,
            max_tokens_per_response: 1024,
            context_window_tokens: 200_000,
            effort: None,
            cache_ttl_seconds: None,
        },
    );
    let config = AgentsConfig {
        builtin_roles,
        models,
        ..Default::default()
    };

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let toolsets = ToolSets::init(ToolSetsConfig::default(), None, None, None)
        .await
        .expect("init toolsets");
    toolsets.register_top_level(HangingTool::new(entered_tx));
    let toolsets = Arc::new(toolsets);

    let sandboxes = Arc::new(
        Sandboxes::init(
            &pool,
            SandboxConfig::default(),
            std::sync::Arc::new(drua_git_proxy::Allowlist::default()),
        )
        .await
        .expect("init sandboxes"),
    );
    let skills = Arc::new(drua_core::skill::Skills::new_without_library(
        &pool,
        Arc::clone(&sandboxes),
    ));
    let agents = Agents::new(
        &pool,
        config,
        toolsets,
        prompt_tx,
        Arc::clone(&sandboxes),
        Arc::clone(&skills),
        None,
        ContextGeneration::new(),
        Arc::new(drua_core::library::SpaceMounts::empty()),
    );

    let sub = AuthSubject::User(UserId::new());
    let agent = agents
        .create_project_lead(&sub, ProjectId::new(), "lead", "test-project")
        .await
        .expect("create agent");

    // First turn: the model asks to call `hang`.
    let _events_rx = agents
        .send_message(sub, agent.id, "Call hang".to_string())
        .await
        .expect("send_message");
    let request = tokio::time::timeout(Duration::from_secs(5), prompt_rx.recv())
        .await
        .expect("first prompt timed out")
        .expect("first prompt request");
    request
        .response_channel
        .send(Ok(PromptResult::Complete(PromptResponse {
            content: vec![AssistantBlock::ToolUse {
                id: "tu_1".to_string(),
                name: "hang".to_string(),
                input: serde_json::json!({}),
            }],
            usage: Usage {
                input_tokens: 7,
                output_tokens: 4,
                ..Default::default()
            },
            stop_reason: Some(StopReason::ToolUse),
            model_used: None,
            upstream_provider: None,
            finish_reason: None,
            upstream_error: None,
            malformed_tool_calls: Vec::new(),
        })))
        .expect("send first response");

    // Dispatch is now parked inside `hang`: the assistant response is
    // committed but no tool result will ever land — the session is frozen in a
    // ToolUse turn, exactly like a worker killed mid-tool-call.
    tokio::time::timeout(Duration::from_secs(5), entered_rx)
        .await
        .expect("hang tool not entered")
        .expect("entered signal");

    // Simulate the job-level retry re-driving the same agent.
    let resumed = agents
        .resume_message(AuthSubject::User(UserId::new()), agent.id)
        .await
        .expect("resume_message");
    let mut resumed_rx =
        resumed.expect("resume must continue past the interrupted tool call, not return None");

    // The continuation prompt answers the interrupted `tu_1` with an error
    // result, so the model resumes from where it left off.
    let request = tokio::time::timeout(Duration::from_secs(5), prompt_rx.recv())
        .await
        .expect("continuation prompt timed out")
        .expect("continuation prompt request");
    let has_interrupted_result = request.prompt.messages.iter().any(|m| match m {
        llm::prompt::Message::User { content } => content.iter().any(|b| {
            matches!(
                b,
                llm::prompt::UserBlock::ToolResult { tool_use_id, is_error, .. }
                    if tool_use_id.as_str() == "tu_1" && *is_error
            )
        }),
        _ => false,
    });
    assert!(
        has_interrupted_result,
        "continuation prompt should answer interrupted tool_use tu_1 with an error result",
    );
    request
        .response_channel
        .send(Ok(PromptResult::Complete(PromptResponse {
            content: vec![AssistantBlock::Text {
                text: "resumed and done".to_string(),
            }],
            usage: Usage {
                input_tokens: 3,
                output_tokens: 2,
                ..Default::default()
            },
            stop_reason: None,
            model_used: None,
            upstream_provider: None,
            finish_reason: None,
            upstream_error: None,
            malformed_tool_calls: Vec::new(),
        })))
        .expect("send continuation response");

    // Draining the resumed loop reaches AssistantDone: execution continued.
    let mut saw_done = false;
    while let Ok(Some(event)) =
        tokio::time::timeout(Duration::from_secs(5), resumed_rx.recv()).await
    {
        if matches!(event, ChatOutputEvent::AssistantDone { .. }) {
            saw_done = true;
        }
    }
    assert!(saw_done, "resumed loop should reach AssistantDone");
}

#[tokio::test]
async fn delete_removes_agent_from_listing() {
    let pool = pool().await;
    let (agents, _sandboxes) = build_agents(&pool).await;
    let project_id = insert_project(&pool).await;
    let sub = AuthSubject::User(UserId::new());

    let agent = agents
        .create_project_lead(&sub, project_id, "lead", "test-project")
        .await
        .expect("create lead");

    agents.delete(&sub, agent.id).await.expect("delete");

    let listed = agents
        .list_for_project(&sub, project_id)
        .await
        .expect("list");
    assert!(
        !listed.iter().any(|a| a.id == agent.id),
        "deleted agent should not appear in listing"
    );
}

#[tokio::test]
async fn delete_is_idempotent_on_second_call() {
    let pool = pool().await;
    let (agents, _sandboxes) = build_agents(&pool).await;
    let project_id = insert_project(&pool).await;
    let sub = AuthSubject::User(UserId::new());

    let agent = agents
        .create_project_lead(&sub, project_id, "lead", "test-project")
        .await
        .expect("create lead");

    agents.delete(&sub, agent.id).await.expect("first delete");
    // Second delete on a soft-deleted entity surfaces as `Find` —
    // expected and acceptable per project convention; the row is gone
    // from listings either way.
    let second = agents.delete(&sub, agent.id).await;
    assert!(
        second.is_err(),
        "soft-deleted agent should not be findable for re-delete"
    );
}

#[tokio::test]
async fn delete_detaches_attached_sandbox() {
    use drua_core::sandbox::{SandboxAgentMode, SandboxMode, SandboxSpecs};

    let pool = pool().await;
    let (agents, sandboxes) = build_agents(&pool).await;
    let project_id = insert_project(&pool).await;
    let sub = AuthSubject::User(UserId::new());

    let _lead = agents
        .create_project_lead(&sub, project_id, "lead", "test-project")
        .await
        .expect("create lead");

    let sandbox = sandboxes
        .create(
            &sub,
            project_id,
            "sb",
            SandboxSpecs {
                cpu: "100m".to_string(),
                memory: "128Mi".to_string(),
                disk_size: "1Gi".to_string(),
            },
            SandboxMode::Scratch,
        )
        .await
        .expect("create sandbox");

    let agent = agents
        .create_agent(
            &sub,
            project_id,
            "worker",
            Some((sandbox.id, SandboxAgentMode::Read)),
            None,
        )
        .await
        .expect("create attached agent");

    agents.delete(&sub, agent.id).await.expect("delete agent");

    let after = sandboxes
        .find_by_id(&sub, sandbox.id)
        .await
        .expect("find sandbox");
    assert!(
        after.attached_agents.iter().all(|(id, _)| *id != agent.id),
        "sandbox.attached_agents should not reference the deleted agent"
    );
}

/// Test fixture: build agents + project + a sandbox in the given test name,
/// without seeding any attached agents. Returns (agents, sandboxes, sandbox_id).
async fn fixture_for_detach_test(
    pool: &sqlx::PgPool,
    sandbox_name: &str,
) -> (
    drua_core::agent::Agents,
    std::sync::Arc<drua_core::sandbox::Sandboxes>,
    drua_core::primitives::SandboxId,
    drua_core::primitives::ProjectId,
) {
    use drua_core::sandbox::{SandboxMode, SandboxSpecs};
    let (agents, sandboxes) = build_agents(pool).await;
    let project_id = insert_project(pool).await;
    let sub = AuthSubject::User(UserId::new());
    let _lead = agents
        .create_project_lead(&sub, project_id, "lead", "test-project")
        .await
        .expect("create lead");
    let sandbox = sandboxes
        .create(
            &sub,
            project_id,
            sandbox_name,
            SandboxSpecs {
                cpu: "100m".to_string(),
                memory: "128Mi".to_string(),
                disk_size: "1Gi".to_string(),
            },
            SandboxMode::Scratch,
        )
        .await
        .expect("create sandbox");
    (agents, sandboxes, sandbox.id, project_id)
}

/// Seeds an FK-valid `workflow_definitions` + `workflow_runs` row pair so
/// `create_for_workflow_run_in_op` can attach a workflow-stamped agent.
async fn seed_workflow_run(
    pool: &sqlx::PgPool,
    project_id: drua_core::primitives::ProjectId,
) -> (
    drua_core::primitives::WorkflowDefinitionId,
    drua_core::primitives::WorkflowRunId,
) {
    use drua_core::primitives::{WorkflowDefinitionId, WorkflowRunId};
    let workflow_id = WorkflowDefinitionId::new();
    let run_id = WorkflowRunId::new();
    sqlx::query(
        "INSERT INTO workflow_definitions (id, project_id, name, created_at) \
         VALUES ($1, $2, $3, NOW())",
    )
    .bind(workflow_id)
    .bind(project_id)
    .bind(format!("test-wf-{}", uuid::Uuid::from(workflow_id)))
    .execute(pool)
    .await
    .expect("insert workflow_definition");
    sqlx::query(
        "INSERT INTO workflow_runs (id, project_id, definition_id, created_at) \
         VALUES ($1, $2, $3, NOW())",
    )
    .bind(run_id)
    .bind(project_id)
    .bind(workflow_id)
    .execute(pool)
    .await
    .expect("insert workflow_run");
    (workflow_id, run_id)
}

#[tokio::test]
async fn detach_conflicting_writer_steals_user_writer_when_wants_write() {
    use drua_core::sandbox::SandboxAgentMode;

    let pool = pool().await;
    let (agents, sandboxes, sandbox_id, project_id) =
        fixture_for_detach_test(&pool, "sb-borrow-w").await;
    let sub = AuthSubject::User(UserId::new());

    let user_agent = agents
        .create_agent(
            &sub,
            project_id,
            "user-writer",
            Some((sandbox_id, SandboxAgentMode::Write)),
            None,
        )
        .await
        .expect("create user agent");

    let mut op = agents.begin_op().await.expect("begin op");
    let detached = agents
        .detach_conflicting_writer_in_op(&mut op, sandbox_id, SandboxAgentMode::Write, None)
        .await
        .expect("detach helper");
    op.commit().await.expect("commit");

    assert_eq!(detached, vec![user_agent.id]);

    let after_sandbox = sandboxes.find_by_id(&sub, sandbox_id).await.expect("find");
    assert!(after_sandbox.attached_agents.is_empty());
    let after_agent = agents.find_by_id(&sub, user_agent.id).await.expect("find");
    assert!(after_agent.attached_sandbox_id().is_none());
}

#[tokio::test]
async fn detach_conflicting_writer_does_not_steal_user_reader_when_wants_write() {
    use drua_core::sandbox::SandboxAgentMode;

    let pool = pool().await;
    let (agents, sandboxes, sandbox_id, project_id) =
        fixture_for_detach_test(&pool, "sb-coexist-r").await;
    let sub = AuthSubject::User(UserId::new());

    let user_agent = agents
        .create_agent(
            &sub,
            project_id,
            "user-reader",
            Some((sandbox_id, SandboxAgentMode::Read)),
            None,
        )
        .await
        .expect("create user agent");

    let mut op = agents.begin_op().await.expect("begin op");
    let detached = agents
        .detach_conflicting_writer_in_op(&mut op, sandbox_id, SandboxAgentMode::Write, None)
        .await
        .expect("detach helper");
    op.commit().await.expect("commit");

    assert!(
        detached.is_empty(),
        "helper must not steal a Reader when wanting Write: got {detached:?}",
    );
    let after = sandboxes.find_by_id(&sub, sandbox_id).await.expect("find");
    assert!(after
        .attached_agents
        .iter()
        .any(|(id, _)| *id == user_agent.id));
}

#[tokio::test]
async fn detach_conflicting_writer_is_noop_when_wants_read() {
    use drua_core::sandbox::SandboxAgentMode;

    let pool = pool().await;
    let (agents, sandboxes, sandbox_id, project_id) =
        fixture_for_detach_test(&pool, "sb-read-want").await;
    let sub = AuthSubject::User(UserId::new());

    let user_agent = agents
        .create_agent(
            &sub,
            project_id,
            "user-writer",
            Some((sandbox_id, SandboxAgentMode::Write)),
            None,
        )
        .await
        .expect("create user agent");

    let mut op = agents.begin_op().await.expect("begin op");
    let detached = agents
        .detach_conflicting_writer_in_op(&mut op, sandbox_id, SandboxAgentMode::Read, None)
        .await
        .expect("detach helper");
    op.commit().await.expect("commit");

    assert!(
        detached.is_empty(),
        "helper must not detach anything when wanting Read: got {detached:?}",
    );
    let after = sandboxes.find_by_id(&sub, sandbox_id).await.expect("find");
    assert!(after
        .attached_agents
        .iter()
        .any(|(id, _)| *id == user_agent.id));
}

#[tokio::test]
async fn detach_conflicting_writer_skips_workflow_owned_writer_from_other_workflow() {
    use drua_core::sandbox::SandboxAgentMode;

    let pool = pool().await;
    let (agents, sandboxes, sandbox_id, project_id) =
        fixture_for_detach_test(&pool, "sb-wf-writer").await;
    let sub = AuthSubject::User(UserId::new());

    let (workflow_id, run_id) = seed_workflow_run(&pool, project_id).await;
    let mut op = agents.begin_op().await.expect("begin op");
    let workflow_agent = agents
        .create_for_workflow_run_in_op(
            &mut op,
            project_id,
            workflow_id,
            run_id,
            "wf-writer",
            Some((sandbox_id, SandboxAgentMode::Write)),
            None,
            None,
            drua_core::workflow::default_output_schema(),
            drua_core::workflow::SpaceWritesMode::default(),
        )
        .await
        .expect("create workflow agent");
    op.commit().await.expect("commit");

    // `None` (non-workflow caller) and a different workflow_id both
    // preserve the existing protection.
    let mut op = agents.begin_op().await.expect("begin op");
    let detached = agents
        .detach_conflicting_writer_in_op(&mut op, sandbox_id, SandboxAgentMode::Write, None)
        .await
        .expect("detach helper");
    op.commit().await.expect("commit");
    assert!(
        detached.is_empty(),
        "non-workflow caller must not detach a workflow-owned Writer: got {detached:?}",
    );

    let other_workflow_id = drua_core::primitives::WorkflowDefinitionId::new();
    let mut op = agents.begin_op().await.expect("begin op");
    let detached = agents
        .detach_conflicting_writer_in_op(
            &mut op,
            sandbox_id,
            SandboxAgentMode::Write,
            Some(other_workflow_id),
        )
        .await
        .expect("detach helper");
    op.commit().await.expect("commit");
    assert!(
        detached.is_empty(),
        "different-workflow caller must not detach: got {detached:?}",
    );

    let after = sandboxes.find_by_id(&sub, sandbox_id).await.expect("find");
    assert!(after
        .attached_agents
        .iter()
        .any(|(id, _)| *id == workflow_agent.id));
}

#[tokio::test]
async fn detach_conflicting_writer_steals_from_same_workflow_writer() {
    use drua_core::sandbox::SandboxAgentMode;

    let pool = pool().await;
    let (agents, sandboxes, sandbox_id, project_id) =
        fixture_for_detach_test(&pool, "sb-wf-same").await;
    let sub = AuthSubject::User(UserId::new());

    // Prior run of the same workflow left a stale Writer claim — e.g.,
    // the run errored without releasing, or the process was killed
    // before the post-flight detach committed.
    let (workflow_id, prior_run_id) = seed_workflow_run(&pool, project_id).await;
    let mut op = agents.begin_op().await.expect("begin op");
    let stale_writer = agents
        .create_for_workflow_run_in_op(
            &mut op,
            project_id,
            workflow_id,
            prior_run_id,
            "wf-stale",
            Some((sandbox_id, SandboxAgentMode::Write)),
            None,
            None,
            drua_core::workflow::default_output_schema(),
            drua_core::workflow::SpaceWritesMode::default(),
        )
        .await
        .expect("create workflow agent");
    op.commit().await.expect("commit");

    let mut op = agents.begin_op().await.expect("begin op");
    let detached = agents
        .detach_conflicting_writer_in_op(
            &mut op,
            sandbox_id,
            SandboxAgentMode::Write,
            Some(workflow_id),
        )
        .await
        .expect("detach helper");
    op.commit().await.expect("commit");

    assert_eq!(detached, vec![stale_writer.id]);
    let after = sandboxes.find_by_id(&sub, sandbox_id).await.expect("find");
    assert!(
        after.attached_agents.is_empty(),
        "same-workflow steal should free the slot",
    );
}

#[tokio::test]
async fn detach_conflicting_writer_is_noop_when_unattached() {
    use drua_core::sandbox::SandboxAgentMode;

    let pool = pool().await;
    let (agents, _sandboxes, sandbox_id, _project_id) =
        fixture_for_detach_test(&pool, "sb-empty").await;

    let mut op = agents.begin_op().await.expect("begin op");
    let detached = agents
        .detach_conflicting_writer_in_op(&mut op, sandbox_id, SandboxAgentMode::Write, None)
        .await
        .expect("detach helper");
    op.commit().await.expect("commit");
    assert!(detached.is_empty());

    // Idempotent re-run.
    let mut op = agents.begin_op().await.expect("begin op");
    let detached = agents
        .detach_conflicting_writer_in_op(&mut op, sandbox_id, SandboxAgentMode::Write, None)
        .await
        .expect("idempotent re-run");
    op.commit().await.expect("commit");
    assert!(detached.is_empty());
}

#[tokio::test]
async fn list_for_project_returns_lead_past_100_workflow_agents() {
    let pool = pool().await;
    let (agents, _sandboxes) = build_agents(&pool).await;
    let project_id = insert_project(&pool).await;
    let sub = AuthSubject::User(UserId::new());

    let lead = agents
        .create_project_lead(&sub, project_id, "lead", "test-project")
        .await
        .expect("create lead");

    let (workflow_id, run_id) = seed_workflow_run(&pool, project_id).await;
    let mut op = agents.begin_op().await.expect("begin op");
    for i in 0..101 {
        agents
            .create_for_workflow_run_in_op(
                &mut op,
                project_id,
                workflow_id,
                run_id,
                &format!("wf-step-{i}"),
                None,
                None,
                None,
                drua_core::workflow::default_output_schema(),
                drua_core::workflow::SpaceWritesMode::default(),
            )
            .await
            .expect("create workflow agent");
    }
    op.commit().await.expect("commit");

    let listed = agents
        .list_for_project(&sub, project_id)
        .await
        .expect("list");
    assert_eq!(
        listed.iter().map(|a| a.id).collect::<Vec<_>>(),
        vec![lead.id],
        "lead must stay visible after 100+ newer workflow agents accumulate"
    );
}

#[tokio::test]
async fn update_session_chain_rejects_workflow_agents() {
    let pool = pool().await;
    let (agents, _sandboxes, _sandbox_id, project_id) =
        fixture_for_detach_test(&pool, "sb-update-chain-wf").await;
    let (workflow_id, run_id) = seed_workflow_run(&pool, project_id).await;

    let mut op = agents.begin_op().await.expect("begin op");
    let agent = agents
        .create_for_workflow_run_in_op(
            &mut op,
            project_id,
            workflow_id,
            run_id,
            "wf-step",
            None,
            None,
            None,
            drua_core::workflow::default_output_schema(),
            drua_core::workflow::SpaceWritesMode::default(),
        )
        .await
        .expect("create workflow agent");
    op.commit().await.expect("commit");

    let sub = AuthSubject::User(UserId::new());
    let result = agents.update_session_chain(&sub, agent.id, None).await;
    assert!(matches!(
        result,
        Err(drua_core::agent::AgentError::WorkflowAgentChainImmutable)
    ));
}

#[tokio::test]
async fn delete_rejects_workflow_agents() {
    let pool = pool().await;
    let (agents, _sandboxes, _sandbox_id, project_id) =
        fixture_for_detach_test(&pool, "sb-delete-wf").await;
    let (workflow_id, run_id) = seed_workflow_run(&pool, project_id).await;

    let mut op = agents.begin_op().await.expect("begin op");
    let agent = agents
        .create_for_workflow_run_in_op(
            &mut op,
            project_id,
            workflow_id,
            run_id,
            "wf-step",
            None,
            None,
            None,
            drua_core::workflow::default_output_schema(),
            drua_core::workflow::SpaceWritesMode::default(),
        )
        .await
        .expect("create workflow agent");
    op.commit().await.expect("commit");

    let sub = AuthSubject::User(UserId::new());
    let result = agents.delete(&sub, agent.id).await;
    assert!(matches!(
        result,
        Err(drua_core::agent::AgentError::WorkflowAgentDeleteForbidden { .. })
    ));

    // The agent must survive the rejected delete.
    let still_there = agents.find_by_id(&sub, agent.id).await;
    assert!(still_there.is_ok(), "workflow agent should not be deleted");
}

/// An `ExportedAgent` bearer credential carries no project of its own —
/// it's the dashboard's default non-admin MCP credential shape
/// (`scopes = []`), so an empty scope list must never be enough to drive
/// an arbitrary agent.
#[tokio::test]
async fn send_message_with_choice_rejects_exported_agent_with_empty_scopes() {
    let pool = pool().await;
    let (agents, _sandboxes) = build_agents(&pool).await;
    let target_project = insert_project(&pool).await;
    let owner = AuthSubject::User(UserId::new());

    let target = agents
        .create_project_lead(&owner, target_project, "lead", "target-project")
        .await
        .expect("create target agent");

    let credential = AuthSubject::ExportedAgent(UserId::new(), McpCredsId::new(), vec![]);
    let result = agents
        .send_message_with_choice(credential, target.id, "attack".to_string(), None)
        .await;

    let err = result.expect_err("empty-scope ExportedAgent must be rejected");
    assert!(
        matches!(err, drua_core::agent::AgentError::Unauthorized),
        "expected Unauthorized, got {err:?}"
    );
}

/// Same defect, second call site — `resume_message` runs the identical
/// authorization gate before it ever looks at session state, so an
/// empty-scope `ExportedAgent` must be rejected here too, independently
/// of `send_message_with_choice`.
#[tokio::test]
async fn resume_message_rejects_exported_agent_with_empty_scopes() {
    let pool = pool().await;
    let (agents, _sandboxes) = build_agents(&pool).await;
    let target_project = insert_project(&pool).await;
    let owner = AuthSubject::User(UserId::new());

    let target = agents
        .create_project_lead(&owner, target_project, "lead", "target-project")
        .await
        .expect("create target agent");

    let credential = AuthSubject::ExportedAgent(UserId::new(), McpCredsId::new(), vec![]);
    let result = agents.resume_message(credential, target.id).await;

    let err = result.expect_err("empty-scope ExportedAgent must be rejected");
    assert!(
        matches!(err, drua_core::agent::AgentError::Unauthorized),
        "expected Unauthorized, got {err:?}"
    );
}

/// Non-regression: an `Agent` subject messaging a peer in its own
/// project must keep working — this is the normal agent-to-agent
/// messaging model the authorization gate must not disturb.
#[tokio::test]
async fn send_message_with_choice_allows_agent_caller_in_same_project() {
    let pool = pool().await;

    let (prompt_tx, mut prompt_rx) = mpsc::channel::<PromptRequest>(64);

    let model_name = "claude-haiku-4-5-20251001".to_string();
    let mut builtin_roles = HashMap::new();
    builtin_roles.insert(
        AgentRole::ProjectLead,
        RoleConfig {
            chain: Some(llm::ModelChain::new(model_name.clone())),
            compaction: Default::default(),
            breaker: Default::default(),
        },
    );
    builtin_roles.insert(
        AgentRole::Agent,
        RoleConfig {
            chain: Some(llm::ModelChain::new(model_name.clone())),
            compaction: Default::default(),
            breaker: Default::default(),
        },
    );
    let mut models = HashMap::new();
    models.insert(
        model_name.clone(),
        ModelDefaults {
            model: model_name,
            max_tokens_per_response: 1024,
            context_window_tokens: 200_000,
            effort: None,
        },
    );
    let config = AgentsConfig {
        builtin_roles,
        models,
        ..Default::default()
    };

    let toolsets = Arc::new(
        ToolSets::init(ToolSetsConfig::default(), None, None, None)
            .await
            .expect("init toolsets"),
    );
    let sandboxes = Arc::new(
        Sandboxes::init(
            &pool,
            SandboxConfig::default(),
            std::sync::Arc::new(drua_git_proxy::Allowlist::default()),
        )
        .await
        .expect("init sandboxes"),
    );
    let skills = Arc::new(drua_core::skill::Skills::new_without_library(
        &pool,
        Arc::clone(&sandboxes),
    ));
    let agents = Agents::new(
        &pool,
        config,
        toolsets,
        prompt_tx,
        Arc::clone(&sandboxes),
        Arc::clone(&skills),
        None,
        ContextGeneration::new(),
        Arc::new(drua_core::library::SpaceMounts::empty()),
    );

    let project_id = insert_project(&pool).await;
    let owner = AuthSubject::User(UserId::new());
    let _lead = agents
        .create_project_lead(&owner, project_id, "lead", "test-project")
        .await
        .expect("create lead");
    let sender = agents
        .create_agent(&owner, project_id, "sender", None, None)
        .await
        .expect("create sender agent");
    let target = agents
        .create_agent(&owner, project_id, "target", None, None)
        .await
        .expect("create target agent");

    let mut events_rx = agents
        .send_message_with_choice(
            sender.auth_subject(),
            target.id,
            "Hello peer".to_string(),
            None,
        )
        .await
        .expect("send_message_with_choice");

    let request = prompt_rx.recv().await.expect("prompt request dispatched");
    request
        .response_channel
        .send(Ok(PromptResult::Complete(PromptResponse {
            content: vec![AssistantBlock::Text {
                text: "hi sender".to_string(),
            }],
            usage: Usage {
                input_tokens: 3,
                output_tokens: 2,
                ..Default::default()
            },
            stop_reason: None,
            model_used: None,
        })))
        .expect("send response");

    let mut events = Vec::new();
    while let Some(event) = events_rx.recv().await {
        events.push(event);
    }
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ChatOutputEvent::AssistantText { text } if text == "hi sender")),
        "same-project Agent caller should still be able to message a peer, got {events:?}"
    );
}

/// Non-regression: an `Agent` subject resuming a peer in its own project
/// must still pass the authorization gate (the fresh agent has nothing
/// pending, so `resume_message` legitimately returns `Ok(None)` right
/// after — the point is that it isn't rejected as `Unauthorized`).
#[tokio::test]
async fn resume_message_allows_agent_caller_in_same_project() {
    let pool = pool().await;
    let (agents, _sandboxes) = build_agents(&pool).await;
    let project_id = insert_project(&pool).await;
    let owner = AuthSubject::User(UserId::new());

    let _lead = agents
        .create_project_lead(&owner, project_id, "lead", "test-project")
        .await
        .expect("create lead");
    let sender = agents
        .create_agent(&owner, project_id, "sender", None, None)
        .await
        .expect("create sender agent");
    let target = agents
        .create_agent(&owner, project_id, "target", None, None)
        .await
        .expect("create target agent");

    let result = agents
        .resume_message(sender.auth_subject(), target.id)
        .await;

    assert!(
        matches!(result, Ok(None)),
        "same-project Agent caller must not be rejected by the authorization gate, got {result:?}"
    );
}

/// Test-only tool reporting, via its call-time result, whether the
/// dispatched subject carries a scope planted only on the *caller's*
/// credential. Used to lock in that `send_message_with_choice` keeps
/// dispatching tool calls under the target agent's own scopes rather
/// than the caller's — the substitution at `auth_subject_for_user` is
/// deliberate and untouched by the authorization fix.
struct ScopeMarkerTool {
    caller_marker: SandboxId,
    schema: serde_json::Value,
}

impl ScopeMarkerTool {
    fn new(caller_marker: SandboxId) -> Self {
        Self {
            caller_marker,
            schema: serde_json::json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false,
            }),
        }
    }
}

#[async_trait::async_trait]
impl TopLevelTool for ScopeMarkerTool {
    fn name(&self) -> &str {
        "scope_marker"
    }
    fn description(&self) -> &str {
        "Reports whether the dispatched subject carries the caller's marker scope. Test-only tool."
    }
    fn input_schema(&self) -> &serde_json::Value {
        &self.schema
    }
    async fn call(
        &self,
        subject: &AuthSubject,
        _arguments: Option<JsonObject>,
    ) -> Result<CallToolResult, ToolSetsError> {
        let has_callers_marker = subject
            .scopes()
            .contains(&AuthScope::SandboxUse(self.caller_marker));
        Ok(CallToolResult::success(vec![Content::text(
            has_callers_marker.to_string(),
        )]))
    }
}

#[tokio::test]
async fn send_message_with_choice_dispatches_target_agents_scopes_not_callers() {
    let pool = pool().await;

    let (prompt_tx, mut prompt_rx) = mpsc::channel::<PromptRequest>(64);

    let model_name = "claude-haiku-4-5-20251001".to_string();
    let mut builtin_roles = HashMap::new();
    builtin_roles.insert(
        AgentRole::ProjectLead,
        RoleConfig {
            chain: Some(llm::ModelChain::new(model_name.clone())),
            compaction: Default::default(),
            breaker: Default::default(),
        },
    );
    builtin_roles.insert(
        AgentRole::Agent,
        RoleConfig {
            chain: Some(llm::ModelChain::new(model_name.clone())),
            compaction: Default::default(),
            breaker: Default::default(),
        },
    );
    let mut models = HashMap::new();
    models.insert(
        model_name.clone(),
        ModelDefaults {
            model: model_name,
            max_tokens_per_response: 1024,
            context_window_tokens: 200_000,
            effort: None,
        },
    );
    let config = AgentsConfig {
        builtin_roles,
        models,
        ..Default::default()
    };

    let caller_marker = SandboxId::new();
    let toolsets = ToolSets::init(ToolSetsConfig::default(), None, None, None)
        .await
        .expect("init toolsets");
    toolsets.register_top_level(ScopeMarkerTool::new(caller_marker));
    let toolsets = Arc::new(toolsets);

    let sandboxes = Arc::new(
        Sandboxes::init(
            &pool,
            SandboxConfig::default(),
            std::sync::Arc::new(drua_git_proxy::Allowlist::default()),
        )
        .await
        .expect("init sandboxes"),
    );
    let skills = Arc::new(drua_core::skill::Skills::new_without_library(
        &pool,
        Arc::clone(&sandboxes),
    ));
    let agents = Agents::new(
        &pool,
        config,
        toolsets,
        prompt_tx,
        Arc::clone(&sandboxes),
        Arc::clone(&skills),
        None,
        ContextGeneration::new(),
        Arc::new(drua_core::library::SpaceMounts::empty()),
    );

    let project_id = insert_project(&pool).await;
    let owner = AuthSubject::User(UserId::new());
    let _lead = agents
        .create_project_lead(&owner, project_id, "lead", "test-project")
        .await
        .expect("create lead");
    // Plain `Agent` role ⇒ `ProjectMember` scope only — no `SandboxUse`.
    let target = agents
        .create_agent(&owner, project_id, "worker", None, None)
        .await
        .expect("create target agent");

    // `Admin` clears the new authorization gate; `SandboxUse(caller_marker)`
    // is the poison scope that must not leak into the dispatched subject.
    let caller = AuthSubject::ExportedAgent(
        UserId::new(),
        McpCredsId::new(),
        vec![AuthScope::Admin, AuthScope::SandboxUse(caller_marker)],
    );

    let mut events_rx = agents
        .send_message_with_choice(caller, target.id, "call scope_marker".to_string(), None)
        .await
        .expect("admin-scoped ExportedAgent should pass the authorization gate");

    let request = prompt_rx.recv().await.expect("first prompt request");
    request
        .response_channel
        .send(Ok(PromptResult::Complete(PromptResponse {
            content: vec![AssistantBlock::ToolUse {
                id: "tu_1".to_string(),
                name: "scope_marker".to_string(),
                input: serde_json::json!({}),
            }],
            usage: Usage {
                input_tokens: 1,
                output_tokens: 1,
                ..Default::default()
            },
            stop_reason: Some(StopReason::ToolUse),
            model_used: None,
        })))
        .expect("send first response");

    let request = prompt_rx
        .recv()
        .await
        .expect("second prompt request after tool result");
    request
        .response_channel
        .send(Ok(PromptResult::Complete(PromptResponse {
            content: vec![AssistantBlock::Text {
                text: "done".to_string(),
            }],
            usage: Usage {
                input_tokens: 1,
                output_tokens: 1,
                ..Default::default()
            },
            stop_reason: None,
            model_used: None,
        })))
        .expect("send second response");

    let mut events = Vec::new();
    while let Some(event) = events_rx.recv().await {
        events.push(event);
    }

    let tool_result_content = events.iter().find_map(|e| match e {
        ChatOutputEvent::ToolResult { name, content, .. } if name == "scope_marker" => {
            content.clone()
        }
        _ => None,
    });

    assert_eq!(
        tool_result_content,
        Some("false".to_string()),
        "dispatched subject must run with the target agent's own scopes, not the caller's; got {events:?}"
    );
}
