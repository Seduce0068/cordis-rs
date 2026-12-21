//! Composition mounting, overrides, and warning integration tests.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::support::{TempDirGuard, raw_object, schema};
use cordis_rs::{
    Composition, ConfigValue, Context, Fiber, Lifecycle, LoaderError, PluginFactory, PluginRegistry,
};

#[tokio::test]
async fn loader_skips_disabled_and_mounts_enabled_entry_through_fiber() {
    let yaml = r#"
entries:
  - id: active
    plugin: demo/greet
    config:
      targets: [a, b]
      retries: 2
  - id: dormant
    plugin: demo/greet
    disabled: true
    config:
      targets: [c]
  - id: literal
    plugin: demo/greet
    config:
      targets: [$not-a-ref]
"#;
    let composition = Composition::parse(yaml).unwrap();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let body_seen = seen.clone();
    let mut registry = PluginRegistry::new();
    registry.register(
        "demo/greet",
        PluginFactory::new(move |_ctx, config| {
            let seen = body_seen.clone();
            let targets = config.as_object().unwrap()["targets"].clone();
            async move {
                seen.lock().unwrap().push(targets);
                Ok(())
            }
        })
        .with_schema(schema()),
    );

    let ctx = Context::root("loader");
    let fibers = composition.mount(&ctx, &registry).await.unwrap();
    assert_eq!(fibers.len(), 2, "disabled row must be skipped");
    assert!(
        fibers
            .iter()
            .all(|fiber| fiber.state() == Lifecycle::Active)
    );

    let expected = [
        ConfigValue::Array(vec![
            ConfigValue::String("a".into()),
            ConfigValue::String("b".into()),
        ]),
        ConfigValue::Array(vec![ConfigValue::String("$not-a-ref".into())]),
    ];
    assert_eq!(*seen.lock().unwrap(), expected);
    assert!(fibers.iter().any(|fiber: &Fiber| fiber.name() == "literal"));
    assert!(!fibers.iter().any(|fiber: &Fiber| fiber.name() == "dormant"));
}

#[tokio::test]
async fn loader_surfaces_validation_errors_before_plugin_runs() {
    let yaml = "entries:\n  - id: bad\n    plugin: demo/greet\n    config:\n      targets: nope\n";
    let composition = Composition::parse(yaml).unwrap();
    let mut registry = PluginRegistry::new();
    let ran = Arc::new(AtomicBool::new(false));
    let body_ran = ran.clone();
    registry.register(
        "demo/greet",
        PluginFactory::new(move |_ctx, _config| {
            let ran = body_ran.clone();
            async move {
                ran.store(true, Ordering::SeqCst);
                Ok(())
            }
        })
        .with_schema(schema()),
    );
    let ctx = Context::root("invalid-config");
    let error = composition
        .mount(&ctx, &registry)
        .await
        .err()
        .expect("mount must fail on invalid config");
    assert!(matches!(error, LoaderError::Validation(_)));
    assert!(error.to_string().contains("targets"));
    assert!(
        !ran.load(Ordering::SeqCst),
        "plugin must never start on bad config"
    );
}

#[tokio::test]
async fn loader_passes_raw_config_to_plugins_without_a_schema() {
    let yaml = "entries:\n  - id: raw\n    plugin: demo/raw\n    config:\n      anything: 42\n";
    let composition = Composition::parse(yaml).unwrap();
    let mut registry = PluginRegistry::new();
    let seen = Arc::new(std::sync::Mutex::new(None));
    let body_seen = seen.clone();
    registry.register(
        "demo/raw",
        PluginFactory::new(move |_ctx, config| {
            let seen = body_seen.clone();
            let config = config.clone();
            async move {
                *seen.lock().unwrap() = Some(config);
                Ok(())
            }
        }),
    );
    let ctx = Context::root("raw-config");
    let fibers = composition.mount(&ctx, &registry).await.unwrap();
    assert_eq!(fibers.len(), 1);
    assert_eq!(
        seen.lock().unwrap().clone(),
        Some(raw_object(vec![("anything", ConfigValue::Integer(42))]))
    );
}

#[tokio::test]
async fn mount_failure_unloads_already_mounted_fibers() {
    let yaml =
        "entries:\n  - id: first\n    plugin: demo/ok\n  - id: broken\n    plugin: demo/bad\n";
    let composition = Composition::parse(yaml).unwrap();
    let mut registry = PluginRegistry::new();
    let disposed = Arc::new(AtomicBool::new(false));
    let body_disposed = disposed.clone();
    registry.register(
        "demo/ok",
        PluginFactory::new(move |ctx, _config| {
            let ctx = ctx.clone();
            let disposed = body_disposed.clone();
            async move {
                ctx.effect(move |scope| {
                    let disposed = disposed.clone();
                    async move {
                        scope.on_dispose(move || {
                            let disposed = disposed.clone();
                            async move {
                                disposed.store(true, Ordering::SeqCst);
                                Ok(())
                            }
                        });
                        Ok(())
                    }
                })
                .await
            }
        }),
    );
    registry.register(
        "demo/bad",
        PluginFactory::new(|_ctx, _config| async { Err(cordis_rs::Error::Other("boom".into())) }),
    );

    let ctx = Context::root("rollback");
    let result = composition.mount(&ctx, &registry).await;
    let error = result.err().expect("second plugin must fail the mount");
    assert!(matches!(error, LoaderError::Mount(_)));
    assert!(
        disposed.load(Ordering::SeqCst),
        "first fiber must be unloaded"
    );
}

#[tokio::test]
async fn yaml_inject_delays_fiber_until_dependency_is_provided() {
    let yaml = "entries:\n  - id: needs-input\n    plugin: demo/greet\n    inject: [input]\n";
    let composition = Composition::parse(yaml).unwrap();
    let ran = Arc::new(AtomicBool::new(false));
    let body_ran = ran.clone();
    let mut registry = PluginRegistry::new();
    registry.register(
        "demo/greet",
        PluginFactory::new(move |_ctx, _config| {
            let ran = body_ran.clone();
            async move {
                ran.store(true, Ordering::SeqCst);
                Ok(())
            }
        }),
    );

    let ctx = Context::root("yaml-inject");
    let fibers = composition.mount(&ctx, &registry).await.unwrap();
    assert_eq!(fibers.len(), 1);
    assert_eq!(fibers[0].state(), Lifecycle::Pending);
    assert!(!ran.load(Ordering::SeqCst));

    ctx.provide("input", 1u32).await.unwrap();
    // Poll with a bounded deadline instead of a fixed sleep (R5-TS02).
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while fibers[0].state() != Lifecycle::Active {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("fiber did not reach Active within 2s");
    assert_eq!(fibers[0].state(), Lifecycle::Active);
    assert!(ran.load(Ordering::SeqCst));
}

#[test]
fn composition_state_persists_toggle_overrides() {
    use cordis_rs::loader::{Composition, CompositionState};

    let yaml = r#"
entries:
  - id: a
    plugin: demo/a
    config: {}
  - id: b
    plugin: demo/b
    disabled: true
    config: {}
"#;
    let composition = Composition::parse(yaml).unwrap();
    assert_eq!(composition.enabled().count(), 1); // only "a"

    let mut state = CompositionState::new();
    state.set("a", false); // disable a
    state.set("b", true); // re-enable b

    let enabled = composition.enabled_with(&state);
    let ids: Vec<_> = enabled.iter().map(|entry| entry.id.as_str()).collect();
    assert_eq!(ids, ["b"]);

    let dir = TempDirGuard::new("cordis-composition-state");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("state.json");
    state.save(&path).unwrap();
    assert!(!path.with_extension("tmp").exists());

    let restored = CompositionState::load(&path);
    assert_eq!(restored, state);
    let enabled_restored = composition.enabled_with(&restored);
    let ids: Vec<_> = enabled_restored
        .iter()
        .map(|entry| entry.id.as_str())
        .collect();
    assert_eq!(ids, ["b"]);

    // Missing file yields no overrides (YAML defaults).
    let fresh = CompositionState::load(dir.join("missing.json"));
    assert!(fresh.overrides.is_empty());
    assert_eq!(composition.enabled_with(&fresh).len(), 1);

    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn mount_with_applies_persisted_overrides() {
    use cordis_rs::{Composition, CompositionState, PluginFactory, PluginRegistry};

    let yaml = r#"
entries:
  - id: a
    plugin: demo/x
    config: {}
  - id: b
    plugin: demo/x
    disabled: true
    config: {}
"#;
    let composition = Composition::parse(yaml).unwrap();
    let mut registry = PluginRegistry::new();
    registry.register("demo/x", PluginFactory::new(|_ctx, _cfg| async { Ok(()) }));

    let ctx = Context::root("mount-with");
    // Default: only a (YAML default).
    let fibers = composition.mount(&ctx, &registry).await.unwrap();
    assert_eq!(fibers.len(), 1);
    for fiber in fibers {
        let _ = fiber.unload().await;
    }

    // Override: disable a and re-enable b -> only b mounts.
    let mut state = CompositionState::new();
    state.set("a", false);
    state.set("b", true);
    let fibers = composition
        .mount_with(&ctx, &registry, &state)
        .await
        .unwrap();
    assert_eq!(fibers.len(), 1);
    for fiber in fibers {
        let _ = fiber.unload().await;
    }

    // mount_available_with honours the same overrides.
    let report = composition
        .mount_available_with(&ctx, &registry, &state)
        .await
        .unwrap();
    assert_eq!(report.mounted.len(), 1);
}

#[test]
fn composition_state_try_load_surfaces_corruption() {
    use cordis_rs::CompositionState;

    let dir = TempDirGuard::new("cordis-state-corrupt");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Missing file is a fresh start.
    let missing = dir.join("missing.json");
    assert_eq!(
        CompositionState::try_load(&missing).unwrap(),
        CompositionState::new()
    );

    // Valid JSON round-trips.
    let valid = dir.join("valid.json");
    let mut state = CompositionState::new();
    state.set("a", false);
    state.save(&valid).unwrap();
    assert_eq!(CompositionState::try_load(&valid).unwrap(), state);

    // Corrupt JSON fails closed.
    let corrupt = dir.join("corrupt.json");
    std::fs::write(&corrupt, "not json").unwrap();
    assert!(CompositionState::try_load(&corrupt).is_err());
    // Legacy load still falls back for compatibility.
    assert_eq!(CompositionState::load(&corrupt), CompositionState::new());

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn composition_reports_unknown_entry_keys_as_warnings() {
    use cordis_rs::{Composition, CompositionState};

    let yaml = "entries:\n  - id: a\n    plugin: demo/x\n    config: {}\n    future_key: 1\n";
    let composition = Composition::parse(yaml).unwrap();
    assert_eq!(composition.entries.len(), 1);
    assert_eq!(composition.warnings.len(), 1);
    assert_eq!(composition.warnings[0].entry, "entries[0]");
    assert_eq!(composition.warnings[0].key, "future_key");

    // Warnings do not change equality of the meaningful content.
    assert_eq!(composition, Composition::parse(yaml).unwrap());
    assert_eq!(Composition::default().warnings.len(), 0);

    // No warnings for a well-formed composition.
    let clean =
        Composition::parse("entries:\n  - id: a\n    plugin: demo/x\n    config: {}\n").unwrap();
    assert!(clean.warnings.is_empty());
    let _ = CompositionState::new();
}

#[test]
fn composition_warns_on_duplicate_entry_keys_but_keeps_last_wins() {
    use cordis_rs::Composition;

    let yaml = "entries:\n  - id: first\n    id: second\n    plugin: demo/x\n    config: {}\n";
    let composition = Composition::parse(yaml).unwrap();
    assert_eq!(composition.entries.len(), 1);
    // Last-wins: the second `id` is kept.
    assert_eq!(composition.entries[0].id, "second");
    assert!(
        composition.warnings.iter().any(|w| w.key == "duplicate:id"),
        "duplicate key must be reported as a warning"
    );

    // plugin/name are distinct aliases, not a duplicate.
    let alias = "entries:\n  - id: a\n    plugin: demo/x\n    name: demo/y\n    config: {}\n";
    let composition = Composition::parse(alias).unwrap();
    assert!(
        composition
            .warnings
            .iter()
            .all(|w| !w.key.starts_with("duplicate:"))
    );
}

#[test]
fn composition_state_save_leaves_no_temp_residue() {
    use cordis_rs::loader::CompositionState;

    let dir = TempDirGuard::new("cordis-state-tmp");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("state.json");

    let mut state = CompositionState::new();
    state.set("a", false);
    state.save(&path).unwrap();

    // No sibling .tmp residue from the atomic rename (R2-BV03).
    let residue: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .filter(|name| name.ends_with(".tmp"))
        .collect();
    assert!(residue.is_empty(), "temp residue: {residue:?}");

    // Repeated saves still round-trip and leave no residue.
    state.set("b", true);
    state.save(&path).unwrap();
    assert_eq!(CompositionState::try_load(&path).unwrap(), state);
    let residue: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .filter(|name| name.ends_with(".tmp"))
        .collect();
    assert!(
        residue.is_empty(),
        "temp residue after second save: {residue:?}"
    );

    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn mount_report_collects_undeclared_config_key_warnings() {
    use cordis_rs::config::{FieldSpec, FieldType};
    use cordis_rs::{Composition, Context, PluginFactory, PluginRegistry};

    let yaml = r#"
entries:
  - id: a
    plugin: demo/schema
    config:
      known: ok
      typo: 1
"#;
    let composition = Composition::parse(yaml).unwrap();
    let mut registry = PluginRegistry::new();
    registry.register(
        "demo/schema",
        PluginFactory::new(|_ctx, _cfg| async { Ok(()) })
            .with_schema(vec![FieldSpec::new("known", FieldType::String)]),
    );

    let ctx = Context::root("mount-warnings");
    let report = composition.mount_available(&ctx, &registry).await.unwrap();
    assert_eq!(report.mounted.len(), 1);
    assert_eq!(report.warnings.len(), 1, "warnings: {:?}", report.warnings);
    assert_eq!(report.warnings[0].entry, "a");
    assert_eq!(report.warnings[0].key, "config:undeclared config key: typo");

    // Regression: with_llm_total_timeout must not panic on Instant overflow (Duration::MAX).
    {
        use cordis_rs::core_services::{ChatMessage, LlmRequest, StreamChunk};
        use cordis_rs::plugin_ports::with_llm_total_timeout;
        use futures::StreamExt;
        use std::sync::Arc;
        use std::time::Duration;

        let inner = Arc::new(|_req: LlmRequest| {
            Box::pin(futures::stream::iter(vec![
                StreamChunk::Text("ok".to_string()),
                StreamChunk::Done,
            ])) as std::pin::Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>>
        });
        let wrapped = with_llm_total_timeout(inner, Duration::MAX);
        let req = LlmRequest {
            model: "m".to_string(),
            messages: vec![ChatMessage::user("hi")],
        };
        let chunks: Vec<StreamChunk> = wrapped(req).collect().await;
        assert_eq!(
            chunks,
            vec![StreamChunk::Text("ok".to_string()), StreamChunk::Done]
        );
    }

    // Regression: tool_subagent must reject invalid/negative explicit depth instead of falling back.
    {
        use cordis_rs::core_services::{ToolError, ToolExecContext, provide_tools};
        use cordis_rs::plugin_ports::{ToolSubagentConfig, mount_tool_subagent};

        let sub_ctx = Context::root("subagent-depth-validation");
        let (tools, _pipeline) = provide_tools(&sub_ctx).await.unwrap();
        let _ = mount_tool_subagent(&sub_ctx, ToolSubagentConfig::default())
            .await
            .unwrap();
        let exec = ToolExecContext {
            agent: None,
            session: None,
            signal_cancelled: false,
            cancel_flag: None,
        };
        let err = tools
            .invoke(
                "subagent",
                serde_json::json!({ "prompt": "hi", "depth": -1 }),
                exec.clone(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)));
        let err = tools
            .invoke(
                "subagent",
                serde_json::json!({ "prompt": "hi", "depth": "deep" }),
                exec,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)));
    }

    // Regression: AgentLoop compaction must not duplicate system messages when retain_tail >= non-system count.
    {
        use cordis_rs::core_services::{
            AgentLoop, CompactionConfig, CompactionEngine, LlmProvider, LlmRequest, LlmResponse,
            PromptSection, StreamChunk, TokenMeter, ToolOutput, provide_llm, provide_sessions,
            provide_system_prompt, provide_tools,
        };
        use std::sync::{Arc, Mutex};

        let loop_ctx = Context::root("agent-loop-compaction-no-dup-system");
        let llm = provide_llm(&loop_ctx).await.unwrap();
        let (tools, pipeline) = provide_tools(&loop_ctx).await.unwrap();
        pipeline.allow_unapproved();
        let prompt_reg = provide_system_prompt(&loop_ctx).await.unwrap();
        let _ = prompt_reg
            .section(PromptSection::new("sys", 0, "SYSTEM_RULE"))
            .unwrap();
        let seen_requests: Arc<Mutex<Vec<LlmRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = seen_requests.clone();
        let step_counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let _llm_disp = llm.register(LlmProvider::new(
            "m",
            "m",
            Arc::new(move |req: LlmRequest| {
                seen_clone.lock().unwrap().push(req);
                let n = step_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let text = if n == 0 { "CALL_TOOL" } else { "DONE" };
                Box::pin(futures::stream::iter(vec![
                    StreamChunk::Text(text.to_string()),
                    StreamChunk::Done,
                ]))
            }),
        ));
        let _tool_disp = tools.register(cordis_rs::core_services::ToolDefinition::new(
            "echo",
            "echo",
            Arc::new(|_args, _exec| Box::pin(async { Ok(ToolOutput::text("ok")) })),
        ));
        let (sessions, _proj) = provide_sessions(&loop_ctx).await.unwrap();
        let session = sessions
            .create(Some("s-compact".to_string()), None)
            .unwrap();
        let compaction =
            CompactionEngine::new(CompactionConfig::default(), TokenMeter::new(1)).unwrap();
        let agent = AgentLoop::new(llm, tools)
            .with_model("m")
            .with_pipeline(pipeline)
            .with_system_prompt(prompt_reg)
            .with_session(session)
            .with_compaction(compaction)
            .with_call_parser(Arc::new(|text| {
                if text == "CALL_TOOL" {
                    vec![cordis_rs::core_services::ToolCall::new(
                        "echo",
                        serde_json::json!({}),
                    )]
                } else {
                    Vec::new()
                }
            }));
        let run = agent.run("hello world").await.unwrap();
        let _: &LlmResponse = &run.steps[0].response;
        let reqs = seen_requests.lock().unwrap();
        assert!(reqs.len() >= 2);
        for req in reqs.iter() {
            let sys_count = req.messages.iter().filter(|m| m.role == "system").count();
            assert_eq!(sys_count, 1, "system prompt duplicated: {:?}", req.messages);
        }
    }
}

#[test]
fn composition_state_keeps_overrides_for_unknown_ids() {
    use cordis_rs::loader::CompositionState;
    use std::time::{SystemTime, UNIX_EPOCH};

    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("cordis-state-unknown-{unique}"));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("state.json");
    std::fs::write(&path, r#"{"future-id": false, "known": true}"#).unwrap();

    let state = CompositionState::try_load(&path).unwrap();
    // Unknown ids are retained as overrides rather than rejected
    // (swarm review R20-DUAL5-05).
    assert_eq!(state.overrides.get("future-id"), Some(&false));
    assert_eq!(state.overrides.get("known"), Some(&true));
    std::fs::remove_dir_all(&dir).unwrap();
}
