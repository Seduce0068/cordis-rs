//! Agent loop, LLM registry, prompt, retry, subagent, and compaction integration tests.

use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering as AtomicOrdering;

use cordis_rs::Context;

#[tokio::test]
async fn llm_registry_streams_and_agent_loop_uses_tools() {
    use std::sync::Arc as StdArc;

    use cordis_rs::core_services::{
        AgentLoop, LlmProvider, StreamChunk, ToolCall, ToolDefinition, ToolOutput, echo_provider,
        provide_llm, provide_tools,
    };

    let ctx = Context::root("agent-loop");
    let (registry, pipeline) = provide_tools(&ctx).await.unwrap();
    pipeline.allow_unapproved();
    let llm = provide_llm(&ctx).await.unwrap();

    let _tool = registry.register(ToolDefinition::new(
        "echo",
        "echo input",
        StdArc::new(|args, _exec| {
            Box::pin(async move {
                let text = args
                    .get("text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                Ok(ToolOutput::text(format!("echo:{text}")))
            })
        }),
    ));

    // Provider that returns a tool call on the first turn and a final answer
    // after seeing the tool result.
    let first = StdArc::new(std::sync::atomic::AtomicBool::new(true));
    let flag = first.clone();
    let provider = LlmProvider::new(
        "scripted",
        "scripted-1",
        StdArc::new(move |request| {
            let has_tool_result = request
                .messages
                .iter()
                .any(|m| m.content.starts_with("echo:"));
            let flag = flag.clone();
            let text = if !has_tool_result && flag.swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                "call echo".to_string()
            } else {
                "done".to_string()
            };
            Box::pin(futures::stream::iter(vec![
                StreamChunk::Text(text),
                StreamChunk::Done,
            ]))
        }),
    );
    let _provider = llm.register(provider);
    assert!(llm.set_default("scripted"));
    assert_eq!(llm.names(), ["scripted"]);

    // Verify streaming with a separate keyless provider so the scripted flag
    // remains intact for the agent loop below.
    let _echo_registration = llm.register(echo_provider("echo"));
    let response = llm
        .stream(
            Some("echo"),
            cordis_rs::core_services::LlmRequest {
                model: String::new(),
                messages: vec![cordis_rs::core_services::ChatMessage::user("hi")],
            },
        )
        .await
        .unwrap();
    assert_eq!(response.text, "hi");

    let step_count = std::sync::atomic::AtomicUsize::new(0);
    let parser = StdArc::new(move |text: &str| {
        step_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if text == "call echo" {
            vec![ToolCall::new(
                "echo",
                serde_json::json!({ "text": "hello" }),
            )]
        } else {
            Vec::new()
        }
    });
    let loop_ = AgentLoop::new(llm.clone(), registry.clone())
        .with_max_steps(4)
        .with_pipeline(pipeline)
        .with_call_parser(parser);
    let run = loop_.run("start").await.unwrap();
    assert_eq!(run.steps.len(), 2);
    assert_eq!(run.final_text, "done");
    assert_eq!(run.steps[0].tool_results.len(), 1);
    assert!(run.steps[0].tool_results[0].as_ref().unwrap().rendered[0].starts_with("echo:hello"));

    assert!(llm.names().contains(&"echo".to_string()));
}

#[tokio::test]
async fn agent_loop_records_session_events_and_checkpoints() {
    use std::sync::Arc as StdArc;

    use cordis_rs::core_services::{
        AgentLoop, ChatMessage, LlmProvider, LlmRequest, Session, StreamChunk, ToolCall,
        provide_llm, provide_tools,
    };

    let ctx = Context::root("agent-checkpoint");
    let (tools, _) = provide_tools(&ctx).await.unwrap();
    let llm = provide_llm(&ctx).await.unwrap();
    let session = Session::new("agent-session", Some("/tmp".to_string()));

    let provider = LlmProvider::new(
        "one-step",
        "one-step-1",
        StdArc::new(|_request: LlmRequest| {
            Box::pin(futures::stream::iter(vec![
                StreamChunk::Text("done".to_string()),
                StreamChunk::Done,
            ]))
        }),
    );
    let _p = llm.register(provider);
    llm.set_default("one-step");
    let _echo = llm.register(cordis_rs::core_services::echo_provider("echo"));

    let checkpoints = StdArc::new(AtomicUsize::new(0));
    let counter = checkpoints.clone();
    let hook: cordis_rs::core_services::CheckpointHook = StdArc::new(move |s: &Session| {
        counter.fetch_add(1, AtomicOrdering::SeqCst);
        assert!(!s.events().is_empty());
        Ok(())
    });

    let loop_ = AgentLoop::new(llm, tools)
        .with_session(session.clone())
        .with_checkpoint(hook)
        .with_call_parser(StdArc::new(|_text: &str| Vec::<ToolCall>::new()));
    let run = loop_.run("hi").await.unwrap();
    assert_eq!(run.final_text, "done");

    let types: Vec<String> = session.events().into_iter().map(|e| e.event_type).collect();
    assert!(types.contains(&"turn/start".to_string()));
    assert!(types.contains(&"user/message".to_string()));
    assert!(types.contains(&"assistant/message".to_string()));
    assert!(types.contains(&"step/start".to_string()));
    assert!(types.contains(&"step/end".to_string()));
    assert!(types.contains(&"turn/end".to_string()));
    // one step-end + one turn-end checkpoint
    assert_eq!(checkpoints.load(AtomicOrdering::SeqCst), 2);

    let _ = ChatMessage::user("unused");
}

#[tokio::test]
async fn async_text_provider_wraps_external_backend() {
    use cordis_rs::core_services::{ChatMessage, LlmRequest, from_async_text, provide_llm};

    let ctx = Context::root("async-llm");
    let llm = provide_llm(&ctx).await.unwrap();
    let provider = from_async_text("external", "external-1", |request: LlmRequest| async move {
        let last = request
            .messages
            .last()
            .map(|m| m.content.clone())
            .unwrap_or_default();
        Ok::<_, String>(format!("echo:{last}"))
    });
    let _p = llm.register(provider);
    llm.set_default("external");

    let response = llm
        .stream(
            None,
            LlmRequest {
                model: String::new(),
                messages: vec![ChatMessage::user("payload")],
            },
        )
        .await
        .unwrap();
    assert_eq!(response.text, "echo:payload");
    assert_eq!(response.model, "external-1");
}

#[tokio::test]
async fn deepseek_provider_requires_api_key() {
    use std::collections::BTreeMap;

    use cordis_rs::core_services::{ChatMessage, LlmRequest, provide_llm};
    use cordis_rs::plugin_ports::{DeepSeekConfig, mount_llm_deepseek, resolve_api_key};

    let config = DeepSeekConfig {
        api_key_env: "CORDIS_TEST_KEY".to_string(),
        model: "deepseek-chat".to_string(),
        ..Default::default()
    };

    // Missing key fails the credential gate.
    let mut env = BTreeMap::new();
    assert!(resolve_api_key(&config, &env).is_err());

    let ctx = Context::root("deepseek-no-key");
    let _ = provide_llm(&ctx).await.unwrap();
    assert!(
        mount_llm_deepseek(&ctx, config.clone(), env.clone())
            .await
            .is_err()
    );

    // With a key the provider mounts and streams an authenticated response.
    env.insert("CORDIS_TEST_KEY".to_string(), "sk-test".to_string());
    assert_eq!(resolve_api_key(&config, &env).unwrap(), "sk-test");
    let ctx2 = Context::root("deepseek-key");
    let llm = mount_llm_deepseek(&ctx2, config, env).await.unwrap();
    let response = llm
        .stream(
            Some("deepseek-official"),
            LlmRequest {
                model: String::new(),
                messages: vec![ChatMessage::user("hello")],
            },
        )
        .await
        .unwrap();
    assert!(response.text.contains("authenticated"));
    assert_eq!(response.model, "deepseek-chat");
}

#[tokio::test]
async fn tool_subagent_delegates_with_depth_cap() {
    use std::sync::Arc as StdArc;

    use cordis_rs::core_services::{provide_subagents, provide_tools};
    use cordis_rs::plugin_ports::{ToolSubagentConfig, mount_tool_subagent};

    let ctx = Context::root("subagent-tool");
    let (tools, _) = provide_tools(&ctx).await.unwrap();
    let subagents = provide_subagents(&ctx).await.unwrap();

    let _provider = subagents.register(
        "spawn",
        StdArc::new(|request| Box::pin(async move { format!("child says: {}", request.prompt) })),
    );

    let config = ToolSubagentConfig {
        provider: "spawn".to_string(),
        tool_name: "subagent".to_string(),
        max_depth: 1,
    };
    let _tools = mount_tool_subagent(&ctx, config).await.unwrap();
    assert!(tools.names().contains(&"subagent".to_string()));

    let output = tools
        .invoke(
            "subagent",
            serde_json::json!({ "prompt": "hello", "depth": 1 }),
            cordis_rs::core_services::ToolExecContext::agent("parent"),
        )
        .await
        .unwrap();
    assert_eq!(output.rendered, ["child says: hello"]);

    // depth 2 exceeds the cap of 1.
    let error = tools
        .invoke(
            "subagent",
            serde_json::json!({ "prompt": "deep", "depth": 2 }),
            cordis_rs::core_services::ToolExecContext::agent("parent"),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("depth"));
}

#[tokio::test]
async fn system_prompt_sections_sort_interpolate_and_reject_duplicates() {
    use cordis_rs::core_services::{
        AssembleContext, PromptError, PromptSection, provide_system_prompt,
    };
    use std::collections::BTreeMap;

    let ctx = Context::root("system-prompt");
    let prompt = provide_system_prompt(&ctx).await.unwrap();

    let _d1 = prompt
        .section(PromptSection::new("z-last", 900, "last"))
        .unwrap();
    let _d2 = prompt
        .section(PromptSection::new("a-first", 100, "You are {{role}}."))
        .unwrap();
    assert!(matches!(
        prompt.section(PromptSection::new("a-first", 100, "dup")),
        Err(PromptError::DuplicateSection(_))
    ));

    let mut variables = BTreeMap::new();
    variables.insert("role".to_string(), "a helper".to_string());
    let assembly = prompt.assemble(&AssembleContext { variables }).unwrap();
    assert_eq!(assembly.sections, ["a-first", "z-last"]);
    assert_eq!(assembly.text, "You are a helper.\n\nlast");

    // A complete section replaces all others.
    let _d3 = prompt
        .section(PromptSection {
            name: "override".to_string(),
            order: 500,
            text: "ONLY THIS".to_string(),
            interpolate: false,
            complete: true,
        })
        .unwrap();
    let assembly = prompt.assemble(&AssembleContext::default()).unwrap();
    assert_eq!(assembly.text, "ONLY THIS");
    assert_eq!(assembly.sections, ["override"]);
}

#[tokio::test]
async fn agent_loop_injects_system_prompt_and_goal() {
    use std::sync::Arc as StdArc;

    use cordis_rs::core_services::{
        AgentLoop, LlmRequest, PromptSection, provide_goals, provide_llm, provide_system_prompt,
        provide_tools,
    };
    use cordis_rs::plugin_ports::mount_command_goal;

    let ctx = Context::root("agent-prompt-goal");
    let (tools, _) = provide_tools(&ctx).await.unwrap();
    let llm = provide_llm(&ctx).await.unwrap();
    let prompt = provide_system_prompt(&ctx).await.unwrap();
    let goals = provide_goals(&ctx).await.unwrap();
    let _ = mount_command_goal(&ctx).await.unwrap();
    goals.set("ship the Rust port", 50).unwrap();

    let _section = prompt
        .section(PromptSection::new(
            "task",
            100,
            "Goal: {{goal}} ({{goal_status}})",
        ))
        .unwrap();

    // Capture the request messages from the provider.
    let seen = StdArc::new(std::sync::Mutex::new(Vec::<LlmRequest>::new()));
    let capture = seen.clone();
    let provider = cordis_rs::core_services::from_async_text(
        "capture",
        "capture-1",
        move |request: LlmRequest| {
            let capture = capture.clone();
            async move {
                capture.lock().unwrap().push(request);
                Ok::<_, String>("done".to_string())
            }
        },
    );
    let _p = llm.register(provider);
    llm.set_default("capture");

    let loop_ = AgentLoop::new(llm, tools)
        .with_system_prompt(prompt)
        .with_goals(goals)
        .with_call_parser(StdArc::new(|_text: &str| Vec::new()));
    loop_.run("start").await.unwrap();

    let requests = seen.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].messages[0].role, "system");
    assert!(
        requests[0].messages[0]
            .content
            .contains("ship the Rust port")
    );
    assert!(requests[0].messages[0].content.contains("active"));
    assert_eq!(requests[0].messages[1].role, "user");
}

#[tokio::test]
async fn tool_result_pruner_keeps_head_and_tail() {
    use cordis_rs::core_services::{PrunerConfig, ToolResultPruner};

    let pruner = ToolResultPruner::new(PrunerConfig {
        head_chars: 8,
        tail_chars: 8,
        threshold_chars: 60,
    })
    .unwrap();

    // Within budget: untouched.
    assert!(pruner.prune_text("short").is_none());

    // Over budget: head and tail preserved, middle replaced by a marker.
    let pruned = pruner
        .prune_text("abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ")
        .unwrap();
    assert!(pruned.text.starts_with("abcdefgh"));
    assert!(pruned.text.contains("STUVWXYZ"));
    assert!(pruned.text.contains("[... tool result middle pruned ...]"));
    assert!(pruned.removed_chars > 0);
    assert!(pruned.text.chars().count() < 60);

    // Recursive over a JSON tool result.
    let value = serde_json::json!({
        "stdout": "abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ",
        "meta": { "count": 1 },
    });
    let result = pruner.prune_json(&value);
    assert!(
        result["stdout"]
            .as_str()
            .unwrap()
            .contains("[... tool result middle pruned ...]")
    );
    assert_eq!(result["meta"]["count"], 1);

    // Invalid config is rejected at construction.
    assert!(
        ToolResultPruner::new(PrunerConfig {
            head_chars: 100,
            tail_chars: 100,
            threshold_chars: 20,
        })
        .is_err()
    );
}

#[tokio::test]
async fn token_meter_estimates_session_pressure() {
    use cordis_rs::core_services::{
        Session, TokenMeter, estimate_message, estimate_text, provide_token_meter,
    };

    let ctx = Context::root("token-meter");
    let meter: TokenMeter = provide_token_meter(&ctx).await.unwrap();
    assert_eq!(estimate_text("abcd"), 1);
    assert_eq!(estimate_message("user", "abcd"), 1 + 1 + 4);

    let session = Session::new("meter-session", None);
    session.append("user/message", serde_json::json!({ "text": "hello world" }));
    session.append(
        "assistant/message",
        serde_json::json!({ "text": "hi there" }),
    );
    session.append("step/start", serde_json::json!({})); // ignored

    let measurement = meter.measure(&session);
    assert_eq!(measurement.message_count, 2);
    assert!(measurement.total_tokens > 0);
    assert!(measurement.pressure > 0.0 && measurement.pressure < 1.0);

    let small = TokenMeter::new(1);
    let high = small.measure(&session);
    assert!(high.pressure > 1.0);
}

#[tokio::test]
async fn agent_loop_compacts_at_step_boundary_under_pressure() {
    use std::sync::Arc as StdArc;

    use cordis_rs::core_services::{
        AgentLoop, CompactionConfig, CompactionEngine, LlmRequest, Session, StreamChunk,
        TokenMeter, provide_llm, provide_tools,
    };

    let ctx = Context::root("agent-compaction");
    let (tools, _) = provide_tools(&ctx).await.unwrap();
    let llm = provide_llm(&ctx).await.unwrap();
    let session = Session::new("auto-compact", None);

    let provider = cordis_rs::core_services::LlmProvider::new(
        "one",
        "one-1",
        StdArc::new(|_request: LlmRequest| {
            Box::pin(futures::stream::iter(vec![
                StreamChunk::Text("done".to_string()),
                StreamChunk::Done,
            ]))
        }),
    );
    let _p = llm.register(provider);
    llm.set_default("one");

    // A tiny budget guarantees pressure > threshold after the first user msg.
    let meter = TokenMeter::new(1);
    let engine = CompactionEngine::new(
        CompactionConfig {
            pressure_threshold: 0.5,
            head_chars: 2,
            tail_chars: 2,
        },
        meter,
    )
    .unwrap();

    let loop_ = AgentLoop::new(llm, tools)
        .with_session(session.clone())
        .with_compaction(engine)
        .with_call_parser(StdArc::new(|_text: &str| Vec::new()));
    loop_
        .run("a long prompt that exceeds the tiny budget")
        .await
        .unwrap();

    let checkpoints: Vec<_> = session
        .events()
        .into_iter()
        .filter(|event| event.event_type == "compaction/checkpoint")
        .collect();
    assert!(!checkpoints.is_empty(), "expected an automatic checkpoint");
    assert_eq!(checkpoints[0].data["trigger"], "pressure");
}

#[tokio::test]
async fn retry_policy_decides_and_computes_backoff() {
    use cordis_rs::core_services::{RetryDecision, provide_retry};

    let ctx = Context::root("retry");
    let policy = provide_retry(&ctx).await.unwrap();

    assert_eq!(policy.should_retry(429, 0), RetryDecision::Retry);
    assert_eq!(policy.should_retry(500, 2), RetryDecision::Retry);
    assert_eq!(policy.should_retry(400, 0), RetryDecision::Stop);
    assert_eq!(policy.should_retry(429, 3), RetryDecision::Stop); // budget used

    let first = policy.backoff_ms(1, 0.0);
    let mid = policy.backoff_ms(1, 0.5);
    let last = policy.backoff_ms(1, 1.0);
    assert!(first <= mid && mid <= last);
    assert!(policy.backoff_ms(9, 0.5) <= policy.max_delay_ms);
}

#[tokio::test]
async fn agent_loop_retries_retryable_llm_errors() {
    use std::sync::Arc as StdArc;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    use cordis_rs::core_services::{
        AgentLoop, LlmRequest, RetryPolicy, StreamChunk, provide_llm, provide_tools,
    };

    let ctx = Context::root("agent-llm-retry");
    let (tools, _) = provide_tools(&ctx).await.unwrap();
    let llm = provide_llm(&ctx).await.unwrap();

    let attempts = StdArc::new(AtomicUsize::new(0));
    let counter = attempts.clone();
    let provider = cordis_rs::core_services::from_async_text(
        "flaky",
        "flaky-1",
        move |_request: LlmRequest| {
            let counter = counter.clone();
            async move {
                if counter.fetch_add(1, AtomicOrdering::SeqCst) == 0 {
                    Err("HTTP 429 rate limited".to_string())
                } else {
                    Ok::<_, String>("done".to_string())
                }
            }
        },
    );
    let _p = llm.register(provider);
    llm.set_default("flaky");

    let policy = RetryPolicy {
        max_retries: 2,
        initial_delay_ms: 1,
        max_delay_ms: 1,
        ..Default::default()
    };
    let loop_ = AgentLoop::new(llm, tools)
        .with_retry(policy)
        .with_call_parser(StdArc::new(|_text: &str| Vec::new()));
    let run = loop_.run("go").await.unwrap();
    assert_eq!(run.final_text, "done");
    assert_eq!(attempts.load(AtomicOrdering::SeqCst), 2);

    let _ = StreamChunk::Done;
}

#[tokio::test]
async fn timeout_policy_resolves_budgets_and_detects_expiry() {
    use cordis_rs::core_services::{TimeoutPolicy, provide_timeout_policy};

    let ctx = Context::root("timeout-policy");
    let policy: TimeoutPolicy = provide_timeout_policy(&ctx).await.unwrap();

    // No declaration and no fallback -> no timeout.
    assert_eq!(policy.timeout_of(None), None);
    assert!(!policy.is_expired(None, 100_000));

    let policy = TimeoutPolicy {
        default_timeout_ms: Some(1000),
    };
    assert_eq!(policy.timeout_of(None), Some(1000));
    assert_eq!(policy.timeout_of(Some(250)), Some(250)); // declaration wins
    assert_eq!(policy.timeout_of(Some(0)), None); // zero is not a budget

    assert!(!policy.is_expired(None, 999));
    assert!(policy.is_expired(None, 1000));
    let result = policy.check(Some(250), 300).unwrap();
    assert!(result.timed_out);
    assert_eq!(result.message, "tool call timed out after 250ms");
    assert!(policy.check(None, 500).is_none());
}

#[tokio::test]
async fn agent_loop_closes_turn_on_llm_failure() {
    use cordis_rs::core_services::{
        AgentLoop, CheckpointHook, LlmRequest, Session, provide_llm, provide_tools,
    };
    use std::sync::Arc as StdArc;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    let ctx = Context::root("turn-end-failure");
    let (tools, _) = provide_tools(&ctx).await.unwrap();
    let llm = provide_llm(&ctx).await.unwrap();
    let session = Session::new("failure-session", None);

    let provider = cordis_rs::core_services::from_async_text(
        "always-fails",
        "fails-1",
        |_request: LlmRequest| async { Err::<String, String>("HTTP 500 error".to_string()) },
    );
    let _p = llm.register(provider);
    llm.set_default("always-fails");

    let cleanup = StdArc::new(AtomicUsize::new(0));
    let counter = cleanup.clone();
    let hook: CheckpointHook = StdArc::new(move |_session| {
        counter.fetch_add(1, AtomicOrdering::SeqCst);
        Ok(())
    });

    let run = AgentLoop::new(llm, tools)
        .with_session(session.clone())
        .with_checkpoint(hook)
        .with_call_parser(StdArc::new(|_text: &str| Vec::new()));
    assert!(run.run("go").await.is_err());

    let ends: Vec<_> = session
        .events()
        .into_iter()
        .filter(|event| event.event_type == "turn/end")
        .collect();
    assert_eq!(ends.len(), 1);
    assert_eq!(ends[0].data["reason"]["kind"], "llm_error");
    assert_eq!(cleanup.load(AtomicOrdering::SeqCst), 1);
}

#[tokio::test]
async fn agent_loop_retry_budget_resets_between_steps() {
    use cordis_rs::core_services::{
        AgentLoop, LlmRequest, RetryPolicy, provide_llm, provide_tools,
    };
    use std::sync::Arc as StdArc;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    let ctx = Context::root("retry-per-step");
    let (tools, _) = provide_tools(&ctx).await.unwrap();
    let llm = provide_llm(&ctx).await.unwrap();

    let calls = StdArc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let provider = cordis_rs::core_services::from_async_text(
        "flaky-per-step",
        "flaky-1",
        move |_request: LlmRequest| {
            let counter = counter.clone();
            async move {
                let n = counter.fetch_add(1, AtomicOrdering::SeqCst);
                // Fail once at the start of each step (calls 0 and 2).
                if n.is_multiple_of(2) {
                    Err("HTTP 429 rate limited".to_string())
                } else {
                    Ok("ok".to_string())
                }
            }
        },
    );
    let _p = llm.register(provider);
    llm.set_default("flaky-per-step");

    // Step 1 emits a tool call so the loop advances to step 2.
    let mut step = StdArc::new(AtomicUsize::new(0));
    let parser_step = step.clone();
    let loop_ = AgentLoop::new(llm, tools)
        .with_retry(RetryPolicy {
            max_retries: 1,
            initial_delay_ms: 1,
            max_delay_ms: 1,
            ..Default::default()
        })
        .with_call_parser(StdArc::new(move |_text: &str| {
            if parser_step.fetch_add(1, AtomicOrdering::SeqCst) == 0 {
                vec![cordis_rs::core_services::ToolCall {
                    name: "noop".to_string(),
                    args: serde_json::json!({}),
                }]
            } else {
                Vec::new()
            }
        }));
    let _ = std::mem::replace(&mut step, StdArc::new(AtomicUsize::new(0)));
    let run = loop_.run("go").await.unwrap();
    assert_eq!(run.steps.len(), 2);
    // Two steps, each with one failure + one success = 4 provider calls.
    assert_eq!(calls.load(AtomicOrdering::SeqCst), 4);
}

#[tokio::test]
async fn agent_loop_with_pipeline_applies_tool_middleware() {
    use std::sync::Arc as StdArc;

    use cordis_rs::core_services::{
        AgentLoop, LlmProvider, StreamChunk, ToolDefinition, ToolError, ToolExecContext,
        ToolOutput, provide_llm, provide_tools,
    };
    use cordis_rs::events::BoxFuture;

    let ctx = Context::root("agent-loop-pipeline");
    let (registry, pipeline) = provide_tools(&ctx).await.unwrap();
    pipeline.allow_unapproved();
    let llm = provide_llm(&ctx).await.unwrap();

    let _guard = pipeline.use_middleware(StdArc::new(
        |_args: serde_json::Value,
         _exec: ToolExecContext,
         _next: cordis_rs::core_services::ToolNext| {
            Box::pin(async { Err(ToolError::Execution("blocked by middleware".to_string())) })
                as BoxFuture<'static, Result<ToolOutput, ToolError>>
        },
    ));

    let _tool = registry.register(ToolDefinition::new(
        "echo",
        "echo input",
        StdArc::new(|_args, _exec| Box::pin(async { Ok(ToolOutput::text("direct")) })),
    ));

    let flag = StdArc::new(std::sync::atomic::AtomicBool::new(true));
    let provider_flag = flag.clone();
    let provider = LlmProvider::new(
        "scripted",
        "scripted-1",
        StdArc::new(move |_request| {
            let has_result = _request
                .messages
                .iter()
                .any(|message| message.content.contains("blocked by middleware"));
            let flag = provider_flag.clone();
            let text = if !has_result && flag.swap(false, std::sync::atomic::Ordering::SeqCst) {
                "call echo".to_string()
            } else {
                "done".to_string()
            };
            Box::pin(futures::stream::iter(vec![
                StreamChunk::Text(text),
                StreamChunk::Done,
            ]))
        }),
    );
    llm.register(provider);

    let parser: cordis_rs::core_services::CallParser = StdArc::new(|text: &str| {
        if text == "call echo" {
            vec![cordis_rs::core_services::ToolCall::new(
                "echo",
                serde_json::json!({}),
            )]
        } else {
            Vec::new()
        }
    });

    let loop_ = AgentLoop::new(llm, registry.clone())
        .with_pipeline(pipeline)
        .with_call_parser(parser);
    loop_.run("go").await.unwrap();
    assert!(!flag.load(std::sync::atomic::Ordering::SeqCst));
}

#[tokio::test]
async fn agent_loop_propagates_caller_and_session_to_tool_exec() {
    use std::sync::Arc as StdArc;
    use std::sync::Mutex as StdMutex;

    use cordis_rs::core_services::{
        AgentLoop, LlmProvider, StreamChunk, ToolDefinition, ToolError, ToolExecContext,
        ToolOutput, provide_llm, provide_tools,
    };
    use cordis_rs::events::BoxFuture;

    let ctx = Context::root("agent-loop-caller");
    let (registry, pipeline) = provide_tools(&ctx).await.unwrap();
    pipeline.allow_unapproved();
    let llm = provide_llm(&ctx).await.unwrap();

    type ExecLog = StdArc<StdMutex<Vec<(Option<String>, Option<String>)>>>;
    let seen: ExecLog = StdArc::new(StdMutex::new(Vec::new()));
    let captured = seen.clone();
    let _guard = pipeline.use_middleware(StdArc::new(
        move |_args: serde_json::Value,
              exec: ToolExecContext,
              next: cordis_rs::core_services::ToolNext| {
            let captured = captured.clone();
            Box::pin(async move {
                captured
                    .lock()
                    .unwrap()
                    .push((exec.agent.clone(), exec.session.clone()));
                next(_args, exec).await
            }) as BoxFuture<'static, Result<ToolOutput, ToolError>>
        },
    ));

    let _tool = registry.register(ToolDefinition::new(
        "echo",
        "echo",
        StdArc::new(|_args, _exec| Box::pin(async { Ok(ToolOutput::text("ok")) })),
    ));

    let first = StdArc::new(std::sync::atomic::AtomicBool::new(true));
    let flag = first.clone();
    let provider = LlmProvider::new(
        "scripted",
        "scripted-1",
        StdArc::new(move |_request| {
            let flag = flag.clone();
            let text = if flag.swap(false, std::sync::atomic::Ordering::SeqCst) {
                "call echo".to_string()
            } else {
                "done".to_string()
            };
            Box::pin(futures::stream::iter(vec![
                StreamChunk::Text(text),
                StreamChunk::Done,
            ]))
        }),
    );
    llm.register(provider);

    let parser: cordis_rs::core_services::CallParser = StdArc::new(|text: &str| {
        if text == "call echo" {
            vec![cordis_rs::core_services::ToolCall::new(
                "echo",
                serde_json::json!({}),
            )]
        } else {
            Vec::new()
        }
    });

    AgentLoop::new(llm, registry)
        .with_pipeline(pipeline)
        .with_call_parser(parser)
        .with_caller("agent-42")
        .with_tool_session("session-7")
        .run("go")
        .await
        .unwrap();

    let captured = seen.lock().unwrap();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].0.as_deref(), Some("agent-42"));
    assert_eq!(captured[0].1.as_deref(), Some("session-7"));
}

#[test]
fn retry_backoff_stays_positive_with_invalid_jitter_ratio() {
    use cordis_rs::core_services::RetryPolicy;

    for ratio in [-1.0, 2.0, f64::NAN] {
        let policy = RetryPolicy {
            jitter_ratio: ratio,
            ..RetryPolicy::default()
        };
        let delay = policy.backoff_ms(1, 0.0);
        assert!(
            delay > 0,
            "invalid jitter_ratio {ratio} produced zero delay"
        );
    }

    // A zero max_delay_ms must not collapse the delay to a busy loop
    // (swarm review R8-CF01).
    let zero_cap = RetryPolicy {
        max_delay_ms: 0,
        ..RetryPolicy::default()
    };
    assert_eq!(zero_cap.backoff_ms(1, 0.5), 1);
}

#[test]
fn retry_error_code_requires_a_label() {
    use cordis_rs::Error;
    use cordis_rs::core_services::RetryPolicy;

    for (message, expected) in [
        ("HTTP 429 rate limited", Some(429)),
        ("status 503", Some(503)),
        ("TIMEOUT 504: no done", Some(504)),
        ("retry in 500ms", None),
        ("timed out after 1000ms", None),
        ("error 499", None),
    ] {
        assert_eq!(
            RetryPolicy::error_code(&Error::Other(message.to_string())),
            expected,
            "message: {message}"
        );
    }
}

#[test]
fn timeout_policy_inject_matches_apply_dependency() {
    use cordis_rs::Plugin;
    use cordis_rs::plugin_ports::{TimeoutPolicyPlugin, TimeoutPolicyPluginConfig};

    let plugin = TimeoutPolicyPlugin {
        config: TimeoutPolicyPluginConfig {
            default_timeout_ms: None,
        },
    };
    // apply() requires "toolPipeline", so inject() must declare it (swarm
    // review R5-ST03).
    assert_eq!(plugin.inject(), &["toolPipeline"]);
}

#[test]
fn timeout_cleanup_failure_display_keeps_timeout_fact_without_ms_digits() {
    use cordis_rs::core_services::ShellError;

    let error = ShellError::TimedOutCleanupFailed {
        timeout_ms: 500,
        cleanup: "kill: no such process".to_string(),
    };
    let rendered = error.to_string();
    assert!(rendered.contains("cleanup failed: kill: no such process"));
    // The 3-digit ms value must not appear (retry misdetection, R3-IV03).
    assert!(!rendered.contains("500"), "rendered: {rendered}");

    match error {
        ShellError::TimedOutCleanupFailed { timeout_ms, .. } => assert_eq!(timeout_ms, 500),
        other => panic!("unexpected variant: {other}"),
    }
}

#[test]
fn pruner_config_boundary_is_inclusive() {
    use cordis_rs::core_services::{PruneError, PrunerConfig, ToolResultPruner};

    let base = PrunerConfig {
        head_chars: 8,
        tail_chars: 8,
        threshold_chars: 40,
    };
    let marker_len = "\n\n[... tool result middle pruned ...]\n\n"
        .chars()
        .count();
    // head + tail + marker == threshold is accepted.
    let exact = PrunerConfig {
        threshold_chars: base.head_chars + base.tail_chars + marker_len,
        ..base
    };
    assert!(ToolResultPruner::new(exact).is_ok());

    // One below is rejected with the corrected message.
    let too_small = PrunerConfig {
        threshold_chars: base.head_chars + base.tail_chars + marker_len - 1,
        ..base
    };
    let error = ToolResultPruner::new(too_small).unwrap_err();
    assert!(error.to_string().contains("must not exceed the threshold"));
    assert_eq!(error, PruneError::InvalidConfig);
}

#[test]
fn pruner_and_compaction_reject_overflowing_config() {
    use cordis_rs::core_services::{PruneError, PrunerConfig, ToolResultPruner};
    use cordis_rs::services::compaction::{CompactionConfig, CompactionEngine};
    use cordis_rs::services::token_meter::TokenMeter;

    let huge = PrunerConfig {
        head_chars: usize::MAX,
        tail_chars: 0,
        threshold_chars: usize::MAX,
    };
    assert_eq!(
        ToolResultPruner::new(huge).unwrap_err(),
        PruneError::InvalidConfig
    );

    let huge_compaction = CompactionConfig {
        head_chars: usize::MAX / 2,
        tail_chars: usize::MAX / 2,
        ..Default::default()
    };
    assert!(CompactionEngine::new(huge_compaction, TokenMeter::new(1000)).is_err());

    // Default config still works.
    assert!(CompactionEngine::new(CompactionConfig::default(), TokenMeter::new(1000)).is_ok());
}

#[test]
fn deepseek_extension_register_rejects_blank_trimmed_and_duplicate() {
    use cordis_rs::plugin_ports::{DeepSeekLlmApiExtensionRegistry, ExtensionProvider};
    use std::sync::Arc;

    let registry = DeepSeekLlmApiExtensionRegistry::new();
    let provider: ExtensionProvider = Arc::new(|_value| Ok(None));

    assert!(!registry.register("", provider.clone()));
    assert!(!registry.register(" padded ", provider.clone()));
    assert!(registry.register("valid", provider.clone()));
    assert!(!registry.register("valid", provider));
    assert!(registry.unregister("valid"));
    assert!(!registry.unregister("valid"));
}

#[tokio::test]
async fn agent_loop_zero_max_steps_is_clamped() {
    use cordis_rs::core_services::{
        AgentLoop, LlmProvider, LlmService, StreamChunk, ToolRegistry, provide_tools,
    };
    use std::sync::Arc as StdArc;

    let ctx = Context::root("agent-max-steps");
    let _ = provide_tools(&ctx).await.unwrap();
    let registry = (*ctx.get::<ToolRegistry>("tools").unwrap()).clone();
    let llm = LlmService::default();
    let provider = LlmProvider::new(
        "scripted",
        "scripted-1",
        StdArc::new(move |_request| {
            Box::pin(futures::stream::iter(vec![
                StreamChunk::Text("done".to_string()),
                StreamChunk::Done,
            ]))
        }),
    );
    let _ = llm.register(provider);
    assert!(llm.set_default("scripted"));

    // max_steps(0) is clamped to 1: the loop must terminate after one step.
    let loop_ = AgentLoop::new(llm, registry).with_max_steps(0);
    let run = loop_.run("start").await.unwrap();
    assert_eq!(run.steps.len(), 1);
}

#[test]
fn pruner_rejects_near_max_config_without_overflow() {
    use cordis_rs::core_services::{PruneError, PrunerConfig, ToolResultPruner};

    // head_tail is below usize::MAX but adding the marker would overflow
    // (swarm review R16-RA02).
    let near_max = PrunerConfig {
        head_chars: usize::MAX - 10,
        tail_chars: 5,
        threshold_chars: usize::MAX,
    };
    assert_eq!(
        ToolResultPruner::new(near_max).unwrap_err(),
        PruneError::InvalidConfig
    );
}

#[test]
fn retry_backoff_treats_nan_random_as_midpoint() {
    use cordis_rs::core_services::RetryPolicy;

    let policy = RetryPolicy::default();
    // f64::clamp passes NaN through; the explicit finite guard maps it to the
    // midpoint instead of distorting jitter (swarm review R16-RA06).
    assert_eq!(policy.backoff_ms(1, f64::NAN), policy.backoff_ms(1, 0.5));
    // Non-finite values (including infinities) also fall back to the midpoint.
    assert_eq!(
        policy.backoff_ms(1, f64::INFINITY),
        policy.backoff_ms(1, 0.5)
    );
    assert_eq!(
        policy.backoff_ms(1, f64::NEG_INFINITY),
        policy.backoff_ms(1, 0.5)
    );
}

#[test]
fn retry_should_retry_message_goes_through_error_code() {
    use cordis_rs::core_services::{RetryDecision, RetryPolicy};

    let policy = RetryPolicy::default();
    // A labelled HTTP code reaches error_code and is retryable.
    assert_eq!(
        policy.should_retry_message("HTTP 503 unavailable", 0),
        RetryDecision::Retry
    );
    // A bare 3-digit run is ignored by error_code, so no retry is triggered
    // (swarm review R3-IV03, R18-DUAL3-06).
    assert_eq!(
        policy.should_retry_message("retry in 500ms", 0),
        RetryDecision::Stop
    );
}

#[test]
fn token_meter_zero_budget_is_finite() {
    use cordis_rs::core_services::{Session, TokenMeter};

    // budget=0 is raised to 1 so pressure stays finite instead of dividing by
    // zero (swarm review R18-BD04).
    let meter = TokenMeter::new(0);
    let session = Session::new("zero-budget", None);
    session.append("user/message", serde_json::json!({ "text": "hello" }));
    let measured = meter.measure(&session);
    assert!(measured.pressure.is_finite());
    assert!(measured.pressure > 1.0);
}

#[tokio::test]
async fn system_prompt_delayed_disposer_does_not_remove_newer_section() {
    use cordis_rs::core_services::{AssembleContext, PromptSection, SystemPrompt};
    use std::sync::Arc;

    let prompt = SystemPrompt::default();
    let old = prompt.section(PromptSection::new("x", 1, "old")).unwrap();
    // Run the old disposer, re-register the same name, then run the stale
    // disposer a second time: it must not remove the newer section
    // (swarm review R20-ID04).
    old.dispose().await.unwrap();
    let _new = prompt.section(PromptSection::new("x", 1, "new")).unwrap();
    old.dispose().await.unwrap();

    let assembled = prompt
        .assemble(&AssembleContext {
            variables: Default::default(),
        })
        .unwrap();
    assert!(assembled.text.contains("new"));
    assert!(!assembled.text.contains("old"));
    let _ = Arc::new(());
}

#[tokio::test]
async fn subagent_try_register_rejects_duplicate_name() {
    use cordis_rs::core_services::{SubagentError, SubagentRegistry};
    use std::sync::Arc;

    let subagents = SubagentRegistry::default();
    let handler: cordis_rs::services::subagents::SubagentHandler =
        Arc::new(|_| Box::pin(async { "ok".to_string() }));
    let first = subagents.try_register("worker", handler.clone()).unwrap();
    let error = match subagents.try_register("worker", handler) {
        Err(error) => error,
        Ok(_) => panic!("duplicate subagent registration must be rejected"),
    };
    assert!(matches!(error, SubagentError::DuplicateProvider(ref name) if name == "worker"));
    // The first registration stays active (swarm review R20-ID08).
    assert!(subagents.names().iter().any(|name| name == "worker"));
    first.dispose().await.unwrap();
}
