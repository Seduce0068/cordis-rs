//! Tool registry, pipeline middleware, cancellation, and execution contract tests.

use crate::support::{d_alpha_handler, echo_tool, registry_register};
use cordis_rs::Context;
use cordis_rs::core_services::{
    ToolDefinition, ToolError, ToolExecContext, ToolRegistry, provide_tools,
};
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

#[tokio::test]
async fn tool_registry_registers_invokes_and_disposes() {
    let ctx = Context::root("tools-service");
    let (registry, _pipeline) = provide_tools(&ctx).await.unwrap();
    let disposer = registry.register(echo_tool());
    assert_eq!(registry.names(), ["echo"]);

    let output = registry
        .invoke(
            "echo",
            serde_json::json!({ "text": "hello" }),
            ToolExecContext::agent("agent-1"),
        )
        .await
        .unwrap();
    assert_eq!(output.content, serde_json::json!({ "echo": "hello" }));
    assert_eq!(output.rendered, ["hello"]);

    let err = registry
        .invoke(
            "missing",
            serde_json::json!({}),
            ToolExecContext::anonymous(),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::UnknownTool(name) if name == "missing"));

    disposer.dispose().await.unwrap();
    assert!(registry.names().is_empty());
}

#[tokio::test]
async fn pipeline_middleware_and_post_execute_are_reversible() {
    let ctx = Context::root("tools-pipeline");
    let (registry, pipeline) = provide_tools(&ctx).await.unwrap();
    pipeline.allow_unapproved();
    let _tool = registry.register(echo_tool());

    let calls = Arc::new(AtomicUsize::new(0));
    let wrapped = calls.clone();
    let middleware = pipeline.use_middleware(Arc::new(move |args, exec, next| {
        let calls = wrapped.clone();
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            next(args, exec).await
        })
    }));
    let seen = Arc::new(AtomicUsize::new(0));
    let post_seen = seen.clone();
    let post = pipeline.on_post_execute(Arc::new(move |output| {
        let seen = post_seen.clone();
        Box::pin(async move {
            seen.fetch_add(output.rendered.len(), Ordering::SeqCst);
            Ok(output)
        })
    }));

    let output = pipeline
        .run(
            &registry,
            "echo",
            serde_json::json!({ "text": "world" }),
            ToolExecContext::agent("agent-1"),
        )
        .await
        .unwrap();
    assert_eq!(output.rendered, ["world"]);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(seen.load(Ordering::SeqCst), 1);

    middleware.dispose().await.unwrap();
    post.dispose().await.unwrap();
    pipeline
        .run(
            &registry,
            "echo",
            serde_json::json!({ "text": "again" }),
            ToolExecContext::agent("agent-1"),
        )
        .await
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(seen.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn services_are_observable_on_context() {
    let ctx = Context::root("tools-context");
    let _ = provide_tools(&ctx).await.unwrap();
    assert!(ctx.get::<ToolRegistry>("tools").is_some());
    assert!(
        ctx.get::<cordis_rs::core_services::ToolPipeline>("toolPipeline")
            .is_some()
    );
    assert!(ctx.get::<String>("tools").is_none());
    assert!(ctx.require::<ToolRegistry>("tools").await.is_ok());
}

#[tokio::test]
async fn tool_pipeline_approval_gate_is_fail_closed() {
    use std::sync::Arc as StdArc;

    use cordis_rs::core_services::{
        ApprovalDecision, ApprovalService, ToolDefinition, ToolExecContext, ToolOutput,
        provide_approval, provide_tools,
    };

    let ctx = Context::root("approval-gate");
    let (registry, pipeline) = provide_tools(&ctx).await.unwrap();
    let approval: ApprovalService = provide_approval(&ctx).await.unwrap();
    pipeline.with_approval(approval.clone());

    let _tool = registry.register(ToolDefinition::new(
        "echo",
        "echo",
        StdArc::new(|_args, _exec| {
            Box::pin(async { Ok(ToolOutput::text("ok")) })
                as cordis_rs::events::BoxFuture<
                    'static,
                    std::result::Result<ToolOutput, cordis_rs::core_services::ToolError>,
                >
        }),
    ));

    // No answerer -> fail closed.
    let error = pipeline
        .run(
            &registry,
            "echo",
            serde_json::json!({}),
            ToolExecContext::agent("a"),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("blocked"));

    // An answerer that allows enables execution.
    let _d = approval.add_answerer(
        "allow-all",
        StdArc::new(|_request| Some(ApprovalDecision::Allow)),
    );
    let output = pipeline
        .run(
            &registry,
            "echo",
            serde_json::json!({}),
            ToolExecContext::agent("a"),
        )
        .await
        .unwrap();
    assert_eq!(output.rendered, ["ok"]);

    // An answerer that denies blocks execution.
    let _d2 = approval.add_answerer(
        "deny-all",
        StdArc::new(|_request| Some(ApprovalDecision::Deny)),
    );
    let error = pipeline
        .run(
            &registry,
            "echo",
            serde_json::json!({}),
            ToolExecContext::agent("a"),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("denied"));
}

#[tokio::test]
async fn tool_pipeline_retries_retryable_errors() {
    use std::sync::Arc as StdArc;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    use cordis_rs::core_services::{
        RetryPolicy, ToolDefinition, ToolError, ToolExecContext, ToolOutput, provide_tools,
    };

    let ctx = Context::root("tool-retry");
    let (registry, pipeline) = provide_tools(&ctx).await.unwrap();
    pipeline.allow_unapproved();
    let calls = StdArc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let _tool = registry.register(ToolDefinition::new(
        "flaky",
        "flaky",
        StdArc::new(move |_args, _exec| {
            let counter = counter.clone();
            Box::pin(async move {
                if counter.fetch_add(1, AtomicOrdering::SeqCst) == 0 {
                    Err(ToolError::Execution("HTTP 429 rate limited".to_string()))
                } else {
                    Ok(ToolOutput::text("ok"))
                }
            })
        }),
    ));

    pipeline.with_retry(RetryPolicy {
        max_retries: 2,
        initial_delay_ms: 1,
        max_delay_ms: 1,
        ..Default::default()
    });

    let output = pipeline
        .run(
            &registry,
            "flaky",
            serde_json::json!({}),
            ToolExecContext::agent("a"),
        )
        .await
        .unwrap();
    assert_eq!(output.rendered, ["ok"]);
    assert_eq!(calls.load(AtomicOrdering::SeqCst), 2);
}

#[tokio::test]
async fn cancelled_exec_context_skips_tool_body() {
    use cordis_rs::core_services::{ToolError, ToolExecContext, ToolOutput, provide_tools};
    use std::sync::Arc as StdArc;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    let ctx = Context::root("tool-cancel");
    let (tools, pipeline) = provide_tools(&ctx).await.unwrap();
    let calls = StdArc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let _tool = registry_register(&tools, "tracked", move || {
        let counter = counter.clone();
        Box::pin(async move {
            counter.fetch_add(1, AtomicOrdering::SeqCst);
            Ok(ToolOutput::text("should not run"))
        })
            as cordis_rs::events::BoxFuture<'static, std::result::Result<ToolOutput, ToolError>>
    });

    let exec = ToolExecContext {
        signal_cancelled: true,
        cancel_flag: None,
        ..ToolExecContext::anonymous()
    };
    let error = pipeline
        .run(&tools, "tracked", serde_json::json!({}), exec)
        .await
        .unwrap_err();
    assert!(matches!(error, ToolError::Cancelled(_)));
    assert_eq!(calls.load(AtomicOrdering::SeqCst), 0);
}

#[tokio::test]
async fn tool_pipeline_post_execute_observes_failed_tools() {
    use std::sync::Arc as StdArc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use cordis_rs::core_services::{
        ToolDefinition, ToolError, ToolExecContext, ToolOutput, provide_tools,
    };
    use cordis_rs::events::BoxFuture;

    let (registry, pipeline) = provide_tools(&Context::root("post-on-failure"))
        .await
        .unwrap();
    let _tool = registry.register(ToolDefinition::new(
        "fails",
        "always fails",
        StdArc::new(|_args, _exec| {
            Box::pin(async { Err(ToolError::Execution("boom".to_string())) })
        }),
    ));

    let observed = StdArc::new(AtomicUsize::new(0));
    let counter = observed.clone();
    let _observer = pipeline.on_post_execute(StdArc::new(move |output: ToolOutput| {
        let counter = counter.clone();
        Box::pin(async move {
            if output.is_error() {
                counter.fetch_add(1, Ordering::SeqCst);
            }
            Ok(output)
        }) as BoxFuture<'static, Result<ToolOutput, ToolError>>
    }));

    let result = pipeline
        .run(
            &registry,
            "fails",
            serde_json::json!({}),
            ToolExecContext::agent("a"),
        )
        .await;
    assert!(matches!(result, Err(ToolError::Execution(_))));
    assert_eq!(observed.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn tool_pipeline_is_fail_closed_by_default_with_explicit_opt_out() {
    use cordis_rs::core_services::{ToolDefinition, ToolError, provide_tools};
    use std::sync::Arc;

    let (registry, pipeline) = provide_tools(&Context::root("fail-closed")).await.unwrap();
    registry.register(ToolDefinition::new(
        "guarded",
        "guarded tool",
        Arc::new(|_args, _exec| {
            Box::pin(async {
                Ok(cordis_rs::core_services::ToolOutput {
                    content: serde_json::json!({"ok": true}),
                    rendered: vec!["ok".to_string()],
                })
            })
        }),
    ));
    let context = cordis_rs::core_services::ToolExecContext::agent("a");

    // Default is fail-closed: no ApprovalService means no execution.
    let error = pipeline
        .run(&registry, "guarded", serde_json::json!({}), context.clone())
        .await
        .unwrap_err();
    assert!(matches!(error, ToolError::Execution(_)));
    assert!(error.to_string().contains("blocked"));
    assert!(error.to_string().contains("approval unavailable"));

    // Explicit opt-out restores the old fail-open behavior.
    pipeline.allow_unapproved();
    assert!(
        pipeline
            .run(&registry, "guarded", serde_json::json!({}), context.clone())
            .await
            .is_ok()
    );

    // The gate can be re-enabled after opting out.
    pipeline.require_approval();
    assert!(
        pipeline
            .run(&registry, "guarded", serde_json::json!({}), context)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn effect_setup_during_teardown_does_not_revive_disposer() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let ctx = Context::root("effect-teardown");
    let cleaned = Arc::new(AtomicUsize::new(0));
    let counter = cleaned.clone();
    let ctx_clone = ctx.clone();
    let result = ctx
        .effect(move |scope| {
            let ctx = ctx_clone.clone();
            let counter = counter.clone();
            async move {
                scope.on_dispose(move || {
                    let counter = counter.clone();
                    async move {
                        counter.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    }
                });
                // Reentrant teardown while setup is still running.
                ctx.dispose_effects().await?;
                Ok(())
            }
        })
        .await;
    assert!(result.is_ok());
    // The child disposer ran exactly once and the effect list stays empty.
    assert_eq!(cleaned.load(Ordering::SeqCst), 1);
    ctx.dispose_effects().await.unwrap();
    assert_eq!(cleaned.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn invoke_blocking_rejects_calls_from_tokio_runtime() {
    let ctx = Context::root("blocking-guard");
    let (registry, pipeline) = cordis_rs::core_services::provide_tools(&ctx).await.unwrap();
    let result = cordis_rs::core_services::invoke_blocking(
        &registry,
        &pipeline,
        "nonexistent",
        serde_json::json!({}),
        cordis_rs::core_services::ToolExecContext::agent("a"),
    );
    // The guard runs before any async work, so an Err is returned promptly
    // instead of block_on stalling the current-thread runtime.
    let error = result.unwrap_err();
    assert!(error.to_string().contains("must not be called"));
}

#[tokio::test]
async fn cancellation_during_tool_body_reclassifies_success() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let ctx = Context::root("cancel-during");
    let (registry, pipeline) = cordis_rs::core_services::provide_tools(&ctx).await.unwrap();
    pipeline.allow_unapproved();
    let flag = Arc::new(AtomicBool::new(false));
    let flag_for_tool = flag.clone();
    registry.register(ToolDefinition::new(
        "slow",
        "slow tool",
        Arc::new(move |_args, _exec| {
            let flag = flag_for_tool.clone();
            Box::pin(async move {
                flag.store(true, Ordering::Release);
                Ok(cordis_rs::core_services::ToolOutput {
                    content: serde_json::json!({"ok": true}),
                    rendered: vec!["ok".to_string()],
                })
            })
        }),
    ));
    let exec = cordis_rs::core_services::ToolExecContext {
        agent: Some("a".to_string()),
        session: None,
        signal_cancelled: false,
        cancel_flag: Some(flag.clone()),
    };
    let error = pipeline
        .run(&registry, "slow", serde_json::json!({}), exec)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        cordis_rs::core_services::ToolError::Cancelled(_)
    ));
}

#[test]
fn compiled_matcher_caches_regex_and_fails_closed() {
    use cordis_rs::core_services::{CompiledMatcher, is_match_all, matcher_diagnostic, matches};

    // Existing adapter still works for all sentinels and literal mode.
    assert!(matches(None, "anything", false));
    assert!(matches(Some(""), "anything", false));
    assert!(matches(Some("*"), "anything", false));
    assert!(matches(Some("a|b"), "b", true));
    assert!(!matches(Some("a|b"), "c", true));
    assert!(is_match_all(Some("*")));

    // Compiled once, reused across dispatches with identical results.
    let compiled = CompiledMatcher::compile(Some("^tool_[0-9]+$"), false);
    for index in 0..100 {
        assert!(compiled.matches(&format!("tool_{index}")));
        assert!(!compiled.matches("other"));
    }

    // Invalid pattern is a fail-closed non-match and is diagnosed at config load.
    let invalid = CompiledMatcher::compile(Some("["), false);
    assert!(!invalid.matches("anything"));
    assert!(matcher_diagnostic(Some("["), false).is_some());
}

#[tokio::test]
async fn provide_if_absent_guard_detects_type_mismatch() {
    use cordis_rs::Context;

    let ctx = Context::root("type-mismatch-guard");
    // Register a service under "shell" with a type the port does not expect.
    ctx.provide("shell", 42u32).await.unwrap();

    // A typed get would downcast to None and look "absent"; the untyped
    // guard must see the entry and skip re-registration (R1-AR02).
    assert!(ctx.get_untyped("shell").is_some());
    assert!(ctx.get::<String>("shell").is_none());
}

#[test]
#[should_panic(expected = "max_counters must be positive")]
fn with_max_counters_rejects_zero() {
    use cordis_rs::core_services::{EventLogOptions, EventLogReporter};
    let _ = EventLogReporter::new("zero-cap", EventLogOptions::default()).with_max_counters(0);
}

#[tokio::test]
async fn tool_registry_names_sorted_and_disposer_generation_guarded() {
    use cordis_rs::core_services::{ToolDefinition, ToolHandler, ToolRegistry};
    use std::sync::Arc;

    let registry = ToolRegistry::default();
    let handler: ToolHandler = Arc::new(|_args, _exec| {
        Box::pin(async { Ok(cordis_rs::core_services::ToolOutput::text("ok")) })
    });

    // Register in reverse order; names() must return sorted order.
    let d_zeta = registry.register(ToolDefinition::new("zeta", "z", handler.clone()));
    let d_alpha = registry.register(ToolDefinition::new("alpha", "a", handler.clone()));
    let d_mid = registry.register(ToolDefinition::new("mid", "m", handler));
    assert_eq!(registry.names(), vec!["alpha", "mid", "zeta"]);

    // A stale disposer must not remove a newer registration with the same name
    // (generation guard), and disposing twice is a no-op.
    let old = registry.register(ToolDefinition::new("dup", "old", d_alpha_handler()));
    let new = registry.register(ToolDefinition::new("dup", "new", d_alpha_handler()));
    old.dispose().await.unwrap();
    assert!(
        registry.get("dup").is_some(),
        "stale disposer removed newer entry"
    );
    old.dispose().await.unwrap();
    assert!(
        registry.get("dup").is_some(),
        "second dispose was not a no-op"
    );
    new.dispose().await.unwrap();
    assert!(registry.get("dup").is_none());

    // Cleanup of unrelated tools.
    d_zeta.dispose().await.unwrap();
    d_alpha.dispose().await.unwrap();
    d_mid.dispose().await.unwrap();
}

#[tokio::test]
async fn native_executor_zero_max_parallel_is_clamped() {
    use cordis_rs::core_services::{ToolExecContext, ToolPipeline, ToolRegistry};
    use cordis_rs::plugin_ports::{NativeToolExecutor, ToolCallSpec};

    let registry = ToolRegistry::default();
    let _ = registry.register(echo_tool());
    let pipeline = ToolPipeline::default();
    pipeline.allow_unapproved();
    let executor = NativeToolExecutor::new(registry, pipeline).with_max_parallel(0);
    let outcomes = executor
        .execute(
            vec![ToolCallSpec {
                name: "echo".to_string(),
                args: serde_json::json!({"text": "hello"}),
            }],
            ToolExecContext::anonymous(),
        )
        .await;
    assert_eq!(outcomes.len(), 1);
    assert!(
        outcomes[0].result.is_ok(),
        "clamped parallelism must run the call"
    );
}

#[test]
fn tool_execution_agent_normalises_empty_name() {
    use cordis_rs::plugin_ports::ToolExecution;

    assert_eq!(ToolExecution::agent("").agent, None);
    assert_eq!(ToolExecution::agent("   ").agent, None);
    assert_eq!(ToolExecution::agent("a").agent.as_deref(), Some("a"));
    assert_eq!(ToolExecution::agent(" a ").agent.as_deref(), Some(" a "));
    assert_eq!(ToolExecution::anonymous().agent, None);
}

#[test]
fn tool_registry_try_register_rejects_empty_name() {
    use cordis_rs::core_services::{ToolDefinition, ToolRegistry};
    use std::sync::Arc;

    let registry = ToolRegistry::default();
    let handler = Arc::new(
        |_args: serde_json::Value,
         _ctx: cordis_rs::core_services::ToolExecContext|
         -> cordis_rs::events::BoxFuture<
            'static,
            Result<cordis_rs::core_services::ToolOutput, cordis_rs::core_services::ToolError>,
        > { Box::pin(async { Ok(cordis_rs::core_services::ToolOutput::text("ok")) }) },
    );
    assert!(
        registry
            .try_register(ToolDefinition::new("", "", handler.clone()))
            .is_err()
    );
    assert!(
        registry
            .try_register(ToolDefinition::new("good", "", handler))
            .is_ok()
    );
}

#[test]
fn fallible_cap_builders_reject_zero() {
    use cordis_rs::core_services::{EventLogOptions, EventLogReporter, PlanMode};

    // Result variants let hosts handle a zero cap without catching a panic
    // (swarm review R21-LM04).
    assert!(
        EventLogReporter::new("zero-cap", EventLogOptions::default())
            .try_with_max_counters(0)
            .is_err()
    );
    assert!(
        EventLogReporter::new("ok-cap", EventLogOptions::default())
            .try_with_max_counters(10)
            .is_ok()
    );
    assert!(PlanMode::default().try_with_max_events(0).is_err());
    assert!(PlanMode::default().try_with_max_events(10).is_ok());
}
