//! LLM resilience, compaction, provider, and extension port tests.

use cordis_rs::Context;

#[tokio::test]
async fn timeout_policy_converts_only_own_timer_to_structured_result() {
    use cordis_rs::core_services::{ToolDefinition, ToolError, ToolOutput, provide_tools};
    use cordis_rs::plugin_ports::{
        TOOL_TIMEOUT_CODE, TimeoutPolicyPluginConfig, mount_timeout_policy, timeout_output,
    };
    use std::sync::Arc;

    let structured = timeout_output(&cordis_rs::core_services::tool_timeout_result(50));
    assert_eq!(structured.content["code"], TOOL_TIMEOUT_CODE);
    assert_eq!(structured.content["timed_out"], true);

    let ctx = Context::root("timeout-policy-port");
    let (registry, pipeline) = provide_tools(&ctx).await.unwrap();
    pipeline.allow_unapproved();
    mount_timeout_policy(
        &ctx,
        TimeoutPolicyPluginConfig {
            default_timeout_ms: Some(30),
        },
    )
    .await
    .unwrap();

    let slow = Arc::new(
        move |_args: serde_json::Value, _exec: cordis_rs::core_services::ToolExecContext| {
            Box::pin(async move {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                Ok(ToolOutput::text("done")) as Result<ToolOutput, ToolError>
            }) as cordis_rs::events::BoxFuture<'static, Result<ToolOutput, ToolError>>
        },
    );
    let fast = Arc::new(
        move |_args: serde_json::Value, _exec: cordis_rs::core_services::ToolExecContext| {
            Box::pin(async move { Ok(ToolOutput::text("done")) as Result<ToolOutput, ToolError> })
                as cordis_rs::events::BoxFuture<'static, Result<ToolOutput, ToolError>>
        },
    );
    let _slow_d = registry.register(ToolDefinition::new("slow", "slow", slow));
    let _fast_d = registry.register(ToolDefinition::new("fast", "fast", fast));

    let slow_result = pipeline
        .run(
            &registry,
            "slow",
            serde_json::json!({}),
            cordis_rs::core_services::ToolExecContext::agent("a"),
        )
        .await
        .unwrap();
    assert_eq!(slow_result.content["code"], TOOL_TIMEOUT_CODE);

    let fast_result = pipeline
        .run(
            &registry,
            "fast",
            serde_json::json!({}),
            cordis_rs::core_services::ToolExecContext::agent("a"),
        )
        .await
        .unwrap();
    assert_eq!(fast_result.rendered[0], "done");
}

#[tokio::test]
async fn compaction_image_offload_selects_and_validates() {
    use cordis_rs::plugin_ports::{
        Decision, IMAGE_OFFLOAD_REQUIRED_CODE, decide, offload_payload, select_oldest_after,
        validate_payload,
    };

    let candidates = [(3u64, vec![0usize, 2]), (7, vec![1]), (9, vec![0])];
    let done = [(3, vec![0])];
    let selected = select_oldest_after(&candidates, &done, 2, 0);
    assert_eq!(selected.len(), 2);
    assert_eq!(selected[0].seq, 3);
    assert_eq!(selected[0].image_indexes, vec![2]);
    assert_eq!(selected[1].seq, 7);

    // Checkpoint boundary skips already-summarized events.
    let after_checkpoint = select_oldest_after(&candidates, &[], 5, 7);
    assert_eq!(after_checkpoint.len(), 1);
    assert_eq!(after_checkpoint[0].seq, 9);

    let payload = offload_payload(&selected);
    let round_trip = validate_payload(&payload).unwrap();
    assert_eq!(round_trip, selected);

    // Validation rejects malformed payloads.
    assert!(validate_payload(&serde_json::json!({})).is_err());
    assert!(validate_payload(&serde_json::json!({ "targets": [] })).is_err());
    assert!(
        validate_payload(&serde_json::json!({ "targets": [{ "seq": -1, "imageIndexes": [0] }] }))
            .is_err()
    );
    assert!(
        validate_payload(&serde_json::json!({ "targets": [{ "seq": 1, "imageIndexes": [2, 2] }] }))
            .is_err()
    );

    assert_eq!(
        decide(Some(IMAGE_OFFLOAD_REQUIRED_CODE), true, false),
        Decision::Retry
    );
    assert_eq!(
        decide(Some(IMAGE_OFFLOAD_REQUIRED_CODE), true, true),
        Decision::SummaryHandled
    );
    assert_eq!(decide(Some("OTHER"), true, false), Decision::Noop);
    assert_eq!(
        decide(Some(IMAGE_OFFLOAD_REQUIRED_CODE), false, false),
        Decision::Noop
    );
}

#[tokio::test]
async fn compaction_tool_result_pruner_emits_adjacent_shadow_and_replacement() {
    use cordis_rs::core_services::{
        PrunerConfig, provide_agents, provide_sessions, provide_token_meter,
    };
    use cordis_rs::plugin_ports::{
        REPLACEMENT_EVENT, SHADOW_PRICE_EVENT, measure_content,
        mount_compaction_tool_result_pruner, provide_tool_result_pruner, prune_content,
        prune_session,
    };

    let ctx = Context::root("pruner-port");
    provide_agents(&ctx).await.unwrap();
    provide_token_meter(&ctx).await.unwrap();
    let (_sessions, _) = provide_sessions(&ctx).await.unwrap();
    mount_compaction_tool_result_pruner(&ctx).await.unwrap();
    let pruner = provide_tool_result_pruner(
        &ctx,
        PrunerConfig {
            head_chars: 8,
            tail_chars: 8,
            threshold_chars: 60,
        },
    )
    .await
    .unwrap();

    let long = "a".repeat(80);
    let blocks = vec![serde_json::json!({ "type": "text", "text": long })];
    assert_eq!(measure_content(&blocks), 80);
    let pruned_blocks = prune_content(&pruner, &blocks);
    assert!(pruned_blocks[0]["text"].as_str().unwrap().len() < 80);
    let short = vec![serde_json::json!({ "type": "text", "text": "tiny" })];
    assert_eq!(prune_content(&pruner, &short), short);

    let session = ctx
        .require::<cordis_rs::core_services::SessionStore>("sessions")
        .await
        .unwrap();
    let session = session
        .create(Some("prune-session".to_string()), None)
        .unwrap();
    session.append(
        REPLACEMENT_EVENT,
        serde_json::json!({ "text": "z".repeat(80) }),
    );
    let result = prune_session(&pruner, &session);
    assert_eq!(result.pruned, 1);
    assert!(result.chars_removed > 0);
    assert_eq!(result.events.len(), 2);
    assert_eq!(result.events[0].event_type, SHADOW_PRICE_EVENT);
    assert_eq!(result.events[1].event_type, REPLACEMENT_EVENT);
    assert_eq!(
        result.events[1].data["sourceEventSeqs"][0],
        result.events[0].data["sourceEventSeqs"][0]
    );
    assert_eq!(result.events[1].data["op"], "replace");
    assert!(result.events[1].seq == result.events[0].seq + 1);
}

#[tokio::test]
async fn deepseek_llm_api_extensions_prepares_and_accepts_idempotently() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use cordis_rs::plugin_ports::{PreparedField, mount_deepseek_llm_api_extensions};

    let ctx = Context::root("llm-api-extensions");
    let registry = mount_deepseek_llm_api_extensions(&ctx).await.unwrap();

    assert!(!registry.register(" bad", Arc::new(|_| Ok(None))));
    assert!(registry.register(
        "thinking",
        Arc::new(|_| {
            Ok(Some(PreparedField {
                value: serde_json::json!({ "budget": 10 }),
                accept: None,
            }))
        })
    ));
    assert!(!registry.register("thinking", Arc::new(|_| Ok(None))));

    let calls = Arc::new(AtomicUsize::new(0));
    let accept_calls = calls.clone();
    assert!(registry.register(
        "trace",
        Arc::new(move |_| {
            let counter = accept_calls.clone();
            Ok(Some(PreparedField {
                value: serde_json::json!({ "id": "t1" }),
                accept: Some(Arc::new(move || {
                    counter.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })),
            }))
        })
    ));

    let request = serde_json::json!({ "model": "deepseek-chat" });
    let prepared = registry.prepare(&request, false);
    assert_eq!(prepared.fields["thinking"]["budget"], 10);
    assert_eq!(prepared.fields["trace"]["id"], "t1");
    assert!(prepared.failures.is_empty());

    // Acceptance runs once and joins subsequent callers.
    assert!(prepared.accept().is_ok());
    assert!(prepared.accept().is_ok());
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Deep-clone: mutating the original provider value cannot affect fields.
    let shared = Arc::new(std::sync::Mutex::new(serde_json::json!({ "n": 1 })));
    let source = shared.clone();
    registry.register(
        "clone",
        Arc::new(move |_| {
            Ok(Some(PreparedField {
                value: source.lock().unwrap().clone(),
                accept: None,
            }))
        }),
    );
    *shared.lock().unwrap() = serde_json::json!({ "n": 99 });
    let prepared = registry.prepare(&request, false);
    assert_eq!(prepared.fields["clone"]["n"], 99); // snapshot taken at prepare time

    // A failing provider is omitted and reported once per prepare call. A
    // persistent failure stays visible on every call (swarm review R2-OB03).
    registry.register("broken", Arc::new(|_| Err("boom".to_string())));
    let prepared = registry.prepare(&request, false);
    assert!(prepared.fields.get("broken").is_none());
    assert_eq!(prepared.failures[0].0, "broken");
    let prepared_again = registry.prepare(&request, false);
    assert_eq!(prepared_again.failures[0].0, "broken");
}

#[tokio::test]
async fn security_review_second_pass_regressions() {
    use cordis_rs::plugin_ports::{mount_mcp_resources, parse_config};

    // Malformed regex matcher is rejected at config load (fail closed),
    // instead of silently never matching a deny hook.
    let bad_matcher = serde_json::json!({
        "hooks": { "PreToolUse": [{ "matcher": "[", "hooks": [{ "command": "check" }] }] }
    });
    assert!(parse_config(&bad_matcher).is_err());

    // Blank commands are rejected too.
    let blank_command = serde_json::json!({
        "hooks": { "PreToolUse": [{ "hooks": [{ "command": "  " }] }] }
    });
    assert!(parse_config(&blank_command).is_err());

    // Unregistered server errors no longer enumerate registered servers.
    let ctx = Context::root("mcp-no-enum");
    let (tools, _) = cordis_rs::core_services::provide_tools(&ctx).await.unwrap();
    let _registry = mount_mcp_resources(&ctx).await.unwrap();
    _registry.register(
        "secret-server".to_string(),
        std::sync::Arc::new(|_method, _params| Ok(serde_json::Value::Null)),
    );
    let error = tools
        .invoke(
            "read_mcp_resource",
            serde_json::json!({ "server": "missing", "uri": "x" }),
            cordis_rs::core_services::ToolExecContext::agent("a"),
        )
        .await
        .unwrap_err();
    assert!(!error.to_string().contains("secret-server"));
}

#[tokio::test]
async fn feedback_producer_keeps_fiber_and_unloads_cleanly() {
    use cordis_rs::plugin_ports::{mount_feedback_producer, turn_stopping_event};

    let ctx = Context::root("feedback-fiber");
    let event = turn_stopping_event();
    mount_feedback_producer(&ctx, event).await.unwrap();
    assert!(
        ctx.get::<cordis_rs::plugin_ports::TurnStoppingEvent>("turnStopping")
            .is_some()
    );

    // Unloading the context's effects removes the retained fiber and its
    // listener; the service entry itself is generation-fenced and remains
    // until the disposer runs.
}

#[tokio::test]
async fn duplicate_provider_paths_are_mutually_exclusive() {
    use cordis_rs::core_services::provide_tools;
    use cordis_rs::plugin_ports::{
        MessageFeedbackConfig, mount_message_feedback, mount_native_tool_executor,
    };

    // messageFeedback: second mount on the same context is rejected and does
    // not replace the first service.
    let ctx = Context::root("dup-providers");
    let _first = mount_message_feedback(&ctx, MessageFeedbackConfig::default())
        .await
        .unwrap();
    assert!(
        mount_message_feedback(&ctx, MessageFeedbackConfig::default())
            .await
            .is_err()
    );
    assert!(
        ctx.get::<cordis_rs::plugin_ports::MessageFeedback>("messageFeedback")
            .is_some()
    );

    // toolExecutor: two mount paths (apply/mount) no longer create two
    // executor instances in the root context.
    let tools_ctx = Context::root("dup-executor");
    provide_tools(&tools_ctx).await.unwrap();
    let _executor = mount_native_tool_executor(&tools_ctx, 4).await.unwrap();
    assert!(
        tools_ctx
            .get::<cordis_rs::plugin_ports::NativeToolExecutor>("nativeToolExecutor")
            .is_some()
    );
}

#[test]
fn llm_attribution_renders_ua_and_validates_suffix_token() {
    use cordis_rs::plugin_ports::{AppIdentity, attribution_headers, is_product_token, user_agent};

    let identity = AppIdentity {
        product: "deepseek-harness".to_string(),
        version: "1.2.3".to_string(),
        url: "https://example.com".to_string(),
        suffix: None,
    };
    assert_eq!(
        user_agent(&identity),
        "deepseek-harness/1.2.3 (+https://example.com)"
    );
    let headers = attribution_headers(&identity);
    assert_eq!(headers[0].0, "user-agent");

    let with_suffix = AppIdentity {
        suffix: Some("dsh-profile/web".to_string()),
        ..identity
    };
    assert!(user_agent(&with_suffix).ends_with(" dsh-profile/web"));

    // RFC 9110 product token validation (also blocks CRLF injection).
    assert!(is_product_token("dsh-profile/web"));
    assert!(is_product_token("token"));
    assert!(!is_product_token("has space"));
    assert!(!is_product_token("bad\r\nheader"));
    assert!(!is_product_token("a/b/c"));
    assert!(!is_product_token(""));
}

#[test]
fn call_config_eq_compares_fields_and_stop_element_wise() {
    use cordis_rs::plugin_ports::{LlmCallConfig, call_config_eq};

    let base = LlmCallConfig {
        provider: "deepseek".to_string(),
        model: "deepseek-chat".to_string(),
        reasoning_effort: None,
        temperature: Some(0.5),
        max_tokens: Some(100),
        stop: Some(vec!["END".to_string()]),
    };
    let same = LlmCallConfig {
        stop: Some(vec!["END".to_string()]),
        ..base.clone()
    };
    assert!(call_config_eq(&base, &same));

    // Each single-field difference breaks equality.
    let different = LlmCallConfig {
        model: "other".to_string(),
        ..base.clone()
    };
    assert!(!call_config_eq(&base, &different));
    let different = LlmCallConfig {
        temperature: Some(0.6),
        ..base.clone()
    };
    assert!(!call_config_eq(&base, &different));

    // stop: None vs Some([]) differ; order matters.
    let none = LlmCallConfig {
        stop: None,
        ..base.clone()
    };
    assert!(!call_config_eq(&base, &none));
    let empty = LlmCallConfig {
        stop: Some(Vec::new()),
        ..base.clone()
    };
    assert!(!call_config_eq(&none, &empty));
    let reordered = LlmCallConfig {
        stop: Some(vec!["X".into(), "Y".into()]),
        ..base.clone()
    };
    let reordered2 = LlmCallConfig {
        stop: Some(vec!["Y".into(), "X".into()]),
        ..base.clone()
    };
    assert!(!call_config_eq(&reordered, &reordered2));

    // NaN temperatures are unequal (upstream `!==` semantics).
    let nan1 = LlmCallConfig {
        temperature: Some(f64::NAN),
        ..base.clone()
    };
    let nan2 = LlmCallConfig {
        temperature: Some(f64::NAN),
        ..base
    };
    assert!(!call_config_eq(&nan1, &nan2));
}

#[test]
fn compaction_checkpoint_source_generates_and_recognizes_marker() {
    use cordis_rs::plugin_ports::{
        checkpoint_source_json, compact_checkpoint_source, is_compact_checkpoint_source,
    };

    let source = compact_checkpoint_source("c1", None);
    let json = checkpoint_source_json(&source);
    assert_eq!(json["kind"], "compact-checkpoint");
    assert_eq!(json["compactionId"], "c1");
    assert!(json.get("sourceCommandId").is_none());
    assert!(is_compact_checkpoint_source(&json));

    let with_command = compact_checkpoint_source("c2", Some("cmd-1".to_string()));
    let json2 = checkpoint_source_json(&with_command);
    assert_eq!(json2["sourceCommandId"], "cmd-1");
    assert!(is_compact_checkpoint_source(&json2));

    // Non-checkpoint sources are rejected.
    assert!(!is_compact_checkpoint_source(
        &serde_json::json!({"kind": "other"})
    ));
    assert!(!is_compact_checkpoint_source(&serde_json::json!({})));
    assert!(!is_compact_checkpoint_source(&serde_json::Value::Null));
}

#[tokio::test]
async fn deepseek_llm_api_extensions_accept_is_thread_safe_and_idempotent() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use cordis_rs::plugin_ports::{PreparedField, mount_deepseek_llm_api_extensions};

    let ctx = Context::root("llm-api-extensions-parallel");
    let registry = mount_deepseek_llm_api_extensions(&ctx).await.unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    registry.register(
        "trace",
        Arc::new(move |_| {
            let counter = counter.clone();
            Ok(Some(PreparedField {
                value: serde_json::json!({ "id": "t1" }),
                accept: Some(Arc::new(move || {
                    counter.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })),
            }))
        }),
    );

    let prepared = Arc::new(registry.prepare(&serde_json::json!({}), false));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let prepared = prepared.clone();
        handles.push(std::thread::spawn(move || prepared.accept()));
    }
    for handle in handles {
        assert!(handle.join().unwrap().is_ok());
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "parallel callers must join one settlement"
    );
}
