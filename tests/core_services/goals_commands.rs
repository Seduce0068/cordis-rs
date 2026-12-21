//! Goals, schedules, plan mode, commands, and plugin registry tests.

use cordis_rs::Context;
use std::sync::Arc;

#[tokio::test]
async fn command_feedback_records_log_only_event() {
    use cordis_rs::core_services::{CommandInvocation, CommandResult, Session};
    use cordis_rs::plugin_ports::{FEEDBACK_CATEGORIES, feedback_events, mount_command_feedback};

    assert!(FEEDBACK_CATEGORIES.contains(&"task-result"));

    let ctx = Context::root("feedback-port");
    let session = Session::new("session-1", None);
    let commands = mount_command_feedback(&ctx, session.clone()).await.unwrap();
    assert_eq!(commands.names(), ["/feedback"]);

    let blank = commands
        .invoke("/feedback", CommandInvocation::new("   "))
        .await
        .unwrap();
    assert!(matches!(blank, CommandResult::Error { .. }));
    assert!(feedback_events(&session).is_empty());

    let ok = commands
        .invoke(
            "/feedback",
            CommandInvocation::new("great response").with_session("session-1"),
        )
        .await
        .unwrap();
    assert!(matches!(ok, CommandResult::Success { .. }));
    let events = feedback_events(&session);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event_type, "feedback/record");
    assert_eq!(events[0].data["text"], serde_json::json!("great response"));
}

#[tokio::test]
async fn goal_store_enforces_revisions_and_command_registers() {
    use cordis_rs::core_services::{CommandResult, provide_commands};
    use cordis_rs::plugin_ports::mount_command_goal;
    use cordis_rs::services::goals::GoalError;

    let ctx = Context::root("goals-service");
    let commands = provide_commands(&ctx).await.unwrap();
    let store = mount_command_goal(&ctx).await.unwrap();
    assert!(commands.names().contains(&"/goal".to_string()));

    let goal = store.set("finish the port", 100).unwrap();
    assert_eq!(goal.revision, 1);
    assert_eq!(goal.objective, "finish the port");

    // A stale edit is rejected.
    assert!(matches!(
        store.edit("new objective", 100, 0),
        Err(GoalError::StaleRevision { .. })
    ));

    let goal = store.edit("new objective", 100, goal.revision).unwrap();
    assert_eq!(goal.revision, 2);
    let goal = store.pause(goal.revision).unwrap();
    assert_eq!(goal.status, cordis_rs::services::goals::GoalStatus::Paused);
    let goal = store.resume(goal.revision).unwrap();
    assert_eq!(goal.status, cordis_rs::services::goals::GoalStatus::Active);

    // The command reflects the live store.
    let result = commands
        .invoke(
            "/goal",
            cordis_rs::services::commands::CommandInvocation::new(""),
        )
        .await
        .unwrap();
    eprintln!("RESULT={:?}", result);
    assert!(matches!(result, CommandResult::Success { .. }));

    store.clear();
    assert!(store.get().is_none());
    assert!(store.event_count() > 0);

    // try_clear exposes the commit result while clear() stays an adapter
    // (swarm review R8-ER01).
    store.set("again", 5).expect("set must succeed after clear");
    store
        .try_clear()
        .expect("try_clear must succeed with a goal set");
    assert!(store.get().is_none());
}

#[tokio::test]
async fn switching_preset_updates_approval_mode() {
    use cordis_rs::core_services::{ApprovalMode, provide_approval, provide_permission_presets};

    let ctx = Context::root("preset-approval");
    let approval = provide_approval(&ctx).await.unwrap();
    let presets = provide_permission_presets(&ctx).await.unwrap();
    presets.bind_approval(approval.clone());

    // danger-full-access has approval=ask in the upstream spec.
    presets.switch("danger-full-access").unwrap();
    assert_eq!(approval.policy(), ApprovalMode::Ask);

    // read-only and workspace-write both use approval=never.
    presets.switch("read-only").unwrap();
    assert_eq!(approval.policy(), ApprovalMode::Never);
    presets.switch("workspace-write").unwrap();
    assert_eq!(approval.policy(), ApprovalMode::Never);
}

#[tokio::test]
async fn command_compact_port_compacts_active_session() {
    use cordis_rs::core_services::{
        CommandInvocation, CommandRegistry, CommandResult, CompactionConfig, CompactionEngine,
        TokenMeter, provide_commands, provide_sessions,
    };
    use cordis_rs::plugin_ports::mount_command_compact;

    let ctx = Context::root("command-compact-port");
    let commands: CommandRegistry = provide_commands(&ctx).await.unwrap();
    let (sessions, _) = provide_sessions(&ctx).await.unwrap();
    let session = sessions
        .create(Some("compact-cmd".to_string()), None)
        .unwrap();
    session.append(
        "user/message",
        serde_json::json!({ "text": "keep this line" }),
    );

    // A high threshold: automatic compaction would not fire, but /compact forces it.
    let engine = CompactionEngine::new(
        CompactionConfig {
            pressure_threshold: 0.99,
            head_chars: 4,
            tail_chars: 4,
        },
        TokenMeter::new(1000),
    )
    .unwrap();
    ctx.provide("compaction", engine).await.unwrap();
    mount_command_compact(&ctx, sessions.clone()).await.unwrap();

    assert!(commands.names().contains(&"/compact".to_string()));
    let result = commands
        .invoke(
            "/compact",
            CommandInvocation::new("").with_session("compact-cmd"),
        )
        .await
        .unwrap();
    assert!(matches!(result, CommandResult::Success { .. }));
    assert!(
        session
            .events()
            .iter()
            .any(|event| event.event_type == "compaction/checkpoint")
    );

    let with_args = commands
        .invoke("/compact", CommandInvocation::new("extra"))
        .await
        .unwrap();
    assert!(matches!(with_args, CommandResult::Error { .. }));
}

#[tokio::test]
async fn schedule_service_manages_status_and_due_tasks() {
    use cordis_rs::core_services::{ScheduleError, ScheduleStatus, provide_schedule};

    let ctx = Context::root("schedule");
    let service = provide_schedule(&ctx).await.unwrap();

    let a = service.create("morning", "check builds", 1000);
    let b = service.create("evening", "summarize", 5000);
    assert_eq!(a.status, ScheduleStatus::Active);
    assert_eq!(service.list().len(), 2);

    // Only the first is due at t=2000.
    let due = service.due(2000);
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].id, a.id);

    // Pausing removes it from due tasks.
    service.pause(&a.id).unwrap();
    assert!(service.due(9000).iter().all(|item| item.id != a.id));
    service.resume(&a.id).unwrap();
    assert_eq!(service.due(9000).len(), 2);

    service.cancel(&b.id).unwrap();
    assert_eq!(
        service.get(&b.id).unwrap().status,
        ScheduleStatus::Cancelled
    );
    assert!(matches!(
        service.pause("missing"),
        Err(ScheduleError::NotFound(_))
    ));
}

#[tokio::test]
async fn tool_schedule_exposes_management_tools() {
    use cordis_rs::core_services::{ToolExecContext, provide_schedule, provide_tools};
    use cordis_rs::plugin_ports::mount_tool_schedule;

    let ctx = Context::root("tool-schedule");
    let (tools, _) = provide_tools(&ctx).await.unwrap();
    provide_schedule(&ctx).await.unwrap();
    mount_tool_schedule(&ctx).await.unwrap();

    let mut names = tools.names();
    names.sort();
    assert_eq!(
        names,
        [
            "schedule_create",
            "schedule_edit",
            "schedule_list",
            "schedule_view"
        ]
    );

    let created = tools
        .invoke(
            "schedule_create",
            serde_json::json!({ "title": "build", "prompt": "run tests", "due_ms": 1000 }),
            ToolExecContext::agent("a"),
        )
        .await
        .unwrap();
    assert!(created.rendered[0].contains("Created schedule"));
    let id = created.content["id"].as_str().unwrap().to_string();

    let listed = tools
        .invoke(
            "schedule_list",
            serde_json::json!({}),
            ToolExecContext::agent("a"),
        )
        .await
        .unwrap();
    assert_eq!(listed.content["schedules"].as_array().unwrap().len(), 1);

    let edited = tools
        .invoke(
            "schedule_edit",
            serde_json::json!({ "id": id, "action": "pause" }),
            ToolExecContext::agent("a"),
        )
        .await
        .unwrap();
    assert!(edited.rendered[0].contains("paused"));
}

#[tokio::test]
async fn plan_mode_folds_last_session_event() {
    use cordis_rs::core_services::{PlanMode, provide_plan_mode};

    let ctx = Context::root("plan-mode");
    let plan: PlanMode = provide_plan_mode(&ctx).await.unwrap();

    // No events -> inactive.
    assert!(!plan.is_active("s1"));

    let first = plan.enter("s1");
    assert!(plan.is_active("s1"));
    let second = plan.exit("s1");
    assert!(!plan.is_active("s1"));
    plan.enter("s1");
    assert!(plan.is_active("s1"));

    let trace = plan.trace("s1");
    assert_eq!(trace.len(), 3);
    assert!(trace[0].seq < trace[1].seq && trace[1].seq < trace[2].seq);
    assert!(trace[0].active && !trace[1].active && trace[2].active);
    assert_eq!(first.seq, trace[0].seq);
    assert_eq!(second.seq, trace[1].seq);

    // Sessions are isolated.
    assert!(!plan.is_active("s2"));
}

#[tokio::test]
async fn exit_plan_mode_tool_gates_on_plan_state() {
    use cordis_rs::core_services::{ToolExecContext, provide_plan_mode, provide_tools};
    use cordis_rs::plugin_ports::{EXIT_PLAN_MODE, mount_tool_exit_plan_mode, validate_plan};

    let ctx = Context::root("exit-plan-tool");
    let (tools, _) = provide_tools(&ctx).await.unwrap();
    let plan = provide_plan_mode(&ctx).await.unwrap();
    mount_tool_exit_plan_mode(&ctx).await.unwrap();
    assert!(tools.names().contains(&EXIT_PLAN_MODE.to_string()));

    let exec = ToolExecContext::agent("a");
    let mut with_session = exec.clone();
    with_session.session = Some("s1".to_string());

    // Not in plan mode -> informational response, state unchanged.
    let result = tools
        .invoke(
            EXIT_PLAN_MODE,
            serde_json::json!({ "plan": "# Plan", "approved": true }),
            with_session.clone(),
        )
        .await
        .unwrap();
    assert!(result.rendered[0].contains("PLAN_NOT_ACTIVE"));

    plan.enter("s1");
    // Invalid plan text is rejected.
    let result = tools
        .invoke(
            EXIT_PLAN_MODE,
            serde_json::json!({ "plan": "not markdown", "approved": true }),
            with_session.clone(),
        )
        .await
        .unwrap();
    assert!(result.rendered[0].contains("non-empty"));
    assert!(plan.is_active("s1"));

    // Approved call exits plan mode.
    let result = tools
        .invoke(
            EXIT_PLAN_MODE,
            serde_json::json!({ "plan": "# Plan\nsteps", "approved": true }),
            with_session,
        )
        .await
        .unwrap();
    assert!(result.rendered[0].contains("Plan approved"));
    assert!(!plan.is_active("s1"));

    assert!(validate_plan("# ok").is_ok());
    assert!(validate_plan("bad").is_err());
}

#[tokio::test]
async fn plugin_inventory_projects_composition_entries() {
    use cordis_rs::core_services::provide_plugin_inventory;
    use cordis_rs::loader::{Composition, CompositionState};

    let ctx = Context::root("plugin-inventory");
    let inventory = provide_plugin_inventory(&ctx).await.unwrap();
    assert!(inventory.list().entries.is_empty());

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
    inventory.set_composition(Composition::parse(yaml).unwrap());
    let snapshot = inventory.list();
    assert_eq!(snapshot.entries.len(), 2);
    assert_eq!(snapshot.entries[0].entry_id, "a");
    assert!(snapshot.entries[0].enabled);
    assert!(!snapshot.entries[1].enabled);

    // Overrides are reflected on the next read (no cache).
    let mut state = CompositionState::new();
    state.set("a", false);
    state.set("b", true);
    inventory.set_state(state);
    let snapshot = inventory.list();
    assert!(!snapshot.entries[0].enabled);
    assert!(snapshot.entries[1].enabled);
}

#[tokio::test]
async fn tool_goal_registers_three_tools_with_cas() {
    use cordis_rs::core_services::{ToolExecContext, provide_agents, provide_goals, provide_tools};
    use cordis_rs::plugin_ports::mount_tool_goal;

    let ctx = Context::root("tool-goal");
    let (tools, _) = provide_tools(&ctx).await.unwrap();
    let store = provide_goals(&ctx).await.unwrap();
    provide_agents(&ctx).await.unwrap();
    mount_tool_goal(&ctx).await.unwrap();

    let mut names = tools.names();
    names.sort();
    assert_eq!(names, ["create_goal", "get_goal", "update_goal"]);

    let human = ToolExecContext::agent("human");
    let created = tools
        .invoke(
            "create_goal",
            serde_json::json!({ "objective": "ship the port", "max_goal_rounds": 10 }),
            human.clone(),
        )
        .await
        .unwrap();
    assert_eq!(created.content["goal"]["objective"], "ship the port");
    let revision = created.content["goal"]["revision"].as_u64().unwrap();

    // Out-of-range max_goal_rounds must be rejected, not truncated via `as`
    // (swarm review R6-IV06).
    let too_large = tools
        .invoke(
            "create_goal",
            serde_json::json!({
                "objective": "bad",
                "max_goal_rounds": 4_294_967_296_u64
            }),
            human.clone(),
        )
        .await
        .unwrap_err();
    assert!(
        too_large
            .to_string()
            .contains("max_goal_rounds out of range")
    );

    // Stale revision is rejected via CAS.
    let stale = tools
        .invoke(
            "update_goal",
            serde_json::json!({ "goal_id": revision + 1, "action": "edit", "objective": "new" }),
            human.clone(),
        )
        .await;
    assert!(
        stale.is_err()
            || matches!(
                stale.unwrap().content["error"],
                serde_json::Value::String(_)
            )
    );

    let read = tools
        .invoke("get_goal", serde_json::json!({}), human)
        .await
        .unwrap();
    assert_eq!(read.content["goal"]["objective"], "ship the port");
    assert_eq!(store.get().unwrap().objective, "ship the port");

    // A goal round cannot create, but may complete.
    let round = ToolExecContext::agent("agent");
    assert!(
        tools
            .invoke(
                "create_goal",
                serde_json::json!({ "objective": "no" }),
                round,
            )
            .await
            .is_err()
    );
}

#[test]
fn goal_fold_strictly_decodes_and_validates_replay() {
    use cordis_rs::core_services::Session;
    use cordis_rs::plugin_ports::{
        GoalPhase, apply_goal_change, decode_goal_change, empty_goal_fold_state, fold_goal,
        goal_change_ref,
    };

    let create = serde_json::json!({
        "kind": "goal/change", "version": 1, "operation": "create",
        "goal": {
            "id": "g1", "revision": 1, "objective": "Ship it",
            "phase": "active", "maxGoalRounds": 5
        },
        "roundsStarted": 0, "createdAt": 100, "updatedAt": 100
    });
    let change = decode_goal_change(&create).unwrap().unwrap();
    assert_eq!(goal_change_ref(&change).revision, 1);
    let mut state = empty_goal_fold_state();
    apply_goal_change(&mut state, change).unwrap();
    assert_eq!(state.goal.as_ref().unwrap().phase, GoalPhase::Active);

    // Revision jump is rejected (CAS on the read side).
    let edit = serde_json::json!({
        "kind": "goal/change", "version": 1, "operation": "edit",
        "goal": {
            "id": "g1", "revision": 3, "objective": "Ship more",
            "phase": "active", "maxGoalRounds": 5
        },
        "roundsStarted": 0, "createdAt": 100, "updatedAt": 110
    });
    let bad = decode_goal_change(&edit).unwrap().unwrap();
    let mut before = state.clone();
    assert!(apply_goal_change(&mut before, bad).is_err());
    assert_eq!(before.goal.as_ref().unwrap().revision, 1);

    // Malformed changes fail loudly.
    assert!(
        decode_goal_change(&serde_json::json!({
            "kind": "goal/change", "version": 2, "operation": "create"
        }))
        .is_err()
    );
    assert!(
        decode_goal_change(&serde_json::json!({"kind": "other"}))
            .unwrap()
            .is_none()
    );

    // Fold through session events, ignoring unrelated ones.
    let session = Session::new("fold", None);
    session.append("user/message", serde_json::json!({}));
    session.append("goal/change", create);
    let folded = fold_goal(&session.events()).unwrap();
    assert_eq!(folded.goal.as_ref().unwrap().id, "g1");
}

#[tokio::test]
async fn goal_round_driver_queues_and_fences_rounds() {
    use cordis_rs::core_services::{AgentRecord, provide_agents, provide_goals, provide_sessions};
    use cordis_rs::plugin_ports::DriveOutcome;
    use cordis_rs::plugin_ports::GoalRoundDriver;

    let ctx = Context::root("goal-driver");
    let (sessions, _) = provide_sessions(&ctx).await.unwrap();
    let goals = provide_goals(&ctx).await.unwrap();
    let agents = provide_agents(&ctx).await.unwrap();

    let session = sessions
        .create(Some("driver-session".to_string()), None)
        .unwrap();
    agents
        .register(AgentRecord {
            id: "a1".to_string(),
            session_id: session.id().to_string(),
            cwd: None,
        })
        .unwrap();
    goals.set("Ship it".to_string(), 3).unwrap();

    let driver = GoalRoundDriver::new();
    assert_eq!(
        driver.drive(&ctx, "a1").unwrap(),
        DriveOutcome::Queued { round: 1 }
    );
    // Duplicate guard: no second round without an intervening step/competition.
    assert_eq!(driver.drive(&ctx, "a1").unwrap(), DriveOutcome::Noop);
    let prompts = session.events();
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0].data["source"]["kind"], "goal");
    assert!(
        prompts[0].data["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Round: 1/3")
    );

    // A competing human input drops the attempt so the next drive advances.
    driver.note_competing();
    assert_eq!(driver.drive(&ctx, "a1").unwrap(), DriveOutcome::Noop);
    assert_eq!(
        driver.drive(&ctx, "a1").unwrap(),
        DriveOutcome::Queued { round: 2 }
    );

    // Unknown agent is a no-op.
    assert_eq!(driver.drive(&ctx, "missing").unwrap(), DriveOutcome::Noop);

    // Prompt rendering preserves the upstream frame.
    let prompt = GoalRoundDriver::prompt("obj", 2, 5);
    assert!(prompt.starts_with("<goal_round>"));
    assert!(prompt.contains("Objective: obj"));
    assert!(prompt.contains("Round: 2/5"));
}

#[test]
fn goal_change_decoding_tolerates_unknown_fields_but_requires_known_ones() {
    use cordis_rs::plugin_ports::decode_goal_change;

    let mut change = serde_json::json!({
        "kind": "goal/change", "version": 1, "operation": "create",
        "goal": {
            "id": "g1", "revision": 1, "objective": "Ship it",
            "phase": "active", "maxGoalRounds": 5,
            "futureGoalField": "ignored"
        },
        "roundsStarted": 0, "createdAt": 100, "updatedAt": 100,
        "futureChangeField": 42
    });
    assert!(decode_goal_change(&change).unwrap().is_some());

    // A missing required field still fails.
    change.as_object_mut().unwrap().remove("roundsStarted");
    assert!(decode_goal_change(&change).is_err());

    // Unknown version is still rejected.
    let mut wrong_version = serde_json::json!({
        "kind": "goal/change", "version": 2, "operation": "create",
        "goal": {
            "id": "g1", "revision": 1, "objective": "Ship it",
            "phase": "active", "maxGoalRounds": 5
        },
        "roundsStarted": 0, "createdAt": 100, "updatedAt": 100
    });
    wrong_version
        .as_object_mut()
        .unwrap()
        .insert("future".into(), serde_json::json!(1));
    assert!(decode_goal_change(&wrong_version).is_err());
}

#[test]
fn plan_mode_log_is_bounded_per_session() {
    use cordis_rs::core_services::PlanMode;

    let mode = PlanMode::new().with_max_events(3);
    for _ in 0..5 {
        mode.set("s1", true);
    }
    let log = mode.trace("s1");
    assert_eq!(log.len(), 3, "log must be capped at max_events");
    assert_eq!(log.last().map(|event| event.seq), Some(5));
    assert!(mode.is_active("s1"));
}

#[test]
fn registered_custom_preset_can_be_switched() {
    use cordis_rs::core_services::{ApprovalPolicy, PermissionPresets, PresetSpec, SandboxMode};

    let registry = PermissionPresets::new();
    registry.register(
        "auto",
        PresetSpec {
            sandbox: SandboxMode::WorkspaceWrite,
            approval: ApprovalPolicy::Never,
            label: Some("Auto review".to_string()),
            description: None,
        },
    );

    // A custom name has no canonical Preset identity, but its spec must still
    // be applicable (swarm review R3-AP01).
    let state = registry.switch("auto").unwrap();
    assert_eq!(state.preset, None);
    assert_eq!(state.sandbox, SandboxMode::WorkspaceWrite);
    assert_eq!(state.approval, ApprovalPolicy::Never);

    // Canonical presets keep their identity, and unknown names still fail.
    let canonical = registry.switch("read-only").unwrap();
    assert!(canonical.preset.is_some());
    assert!(registry.switch("unknown").is_err());
}

#[test]
#[should_panic(expected = "invalid command name")]
fn command_definition_rejects_unparseable_name() {
    use cordis_rs::core_services::{CommandDefinition, CommandHandler, CommandResult};

    let handler: CommandHandler = Arc::new(|_| Box::pin(async { CommandResult::success("") }));
    // parse_command only produces "/[a-z][a-z0-9_-]*"; a bare name would never
    // be found by parsed input (swarm review R5-IV05).
    let _ = CommandDefinition::new("compact", "bad", handler);
}

#[test]
fn command_definition_accepts_canonical_name() {
    use cordis_rs::core_services::{CommandDefinition, CommandHandler, CommandResult};

    let handler: CommandHandler = Arc::new(|_| Box::pin(async { CommandResult::success("") }));
    assert_eq!(
        CommandDefinition::new("/compact", "ok", handler).name(),
        "/compact"
    );
}

#[test]
fn plugin_registry_try_register_rejects_duplicate_id() {
    use cordis_rs::{PluginFactory, PluginRegistry};

    let factory = || {
        PluginFactory::new(
            |_ctx: &cordis_rs::Context, _config: &cordis_rs::config::Value| async { Ok(()) },
        )
    };
    let mut registry = PluginRegistry::new();
    registry.try_register("demo", factory()).unwrap();
    let error = match registry.try_register("demo", factory()) {
        Ok(_) => panic!("duplicate id must be rejected"),
        Err(error) => error,
    };
    assert!(
        matches!(&error, cordis_rs::LoaderError::DuplicatePlugin { id } if id == "demo"),
        "unexpected error: {error}"
    );
    assert!(registry.get("demo").is_some());

    // legacy register keeps its last-write-wins behaviour.
    registry.register("demo", factory());
    assert!(registry.get("demo").is_some());
}

#[tokio::test]
async fn command_registry_last_registration_wins_with_generation_fencing() {
    use cordis_rs::core_services::{
        CommandDefinition, CommandInvocation, CommandResult, provide_commands,
    };

    let ctx = Context::root("command-generation");
    let commands = provide_commands(&ctx).await.unwrap();
    let handler = || {
        std::sync::Arc::new(|_inv: CommandInvocation| {
            Box::pin(async { CommandResult::success("ok") })
                as core::pin::Pin<Box<dyn futures::Future<Output = CommandResult> + Send>>
        })
    };

    let old = commands.register(CommandDefinition::new("/demo", "old", handler()));
    assert_eq!(commands.description("/demo").as_deref(), Some("old"));

    let new = commands.register(CommandDefinition::new("/demo", "new", handler()));
    assert_eq!(commands.description("/demo").as_deref(), Some("new"));
    assert_eq!(commands.names(), vec!["/demo"]);

    // Disposing the stale registration must not remove the newer one
    // (swarm review R5-AP03).
    old.dispose().await.unwrap();
    assert_eq!(commands.description("/demo").as_deref(), Some("new"));

    new.dispose().await.unwrap();
    assert!(commands.names().is_empty());
}

#[tokio::test]
async fn cancelled_schedule_is_terminal_but_cancel_is_idempotent() {
    use cordis_rs::core_services::{ScheduleError, ScheduleStatus, provide_schedule};

    let ctx = Context::root("schedule-cancelled");
    let service = provide_schedule(&ctx).await.unwrap();
    let record = service.create("task", "work", 1000);

    service.cancel(&record.id).unwrap();
    assert_eq!(
        service.get(&record.id).unwrap().status,
        ScheduleStatus::Cancelled
    );

    // Cancelling again is idempotent.
    assert!(service.cancel(&record.id).is_ok());

    // No transition back to Active/Paused is allowed (R10-IV02).
    assert!(matches!(
        service.resume(&record.id),
        Err(ScheduleError::Cancelled(_))
    ));
    assert!(matches!(
        service.pause(&record.id),
        Err(ScheduleError::Cancelled(_))
    ));
    assert!(matches!(
        service.set_status_public(&record.id, ScheduleStatus::Active),
        Err(ScheduleError::Cancelled(_))
    ));
    assert!(
        service
            .due(u64::MAX)
            .iter()
            .all(|item| item.id != record.id)
    );
}

#[test]
fn plan_mode_try_set_rejects_empty_session_id() {
    use cordis_rs::core_services::{PlanMode, PlanModeError};

    let plan = PlanMode::new();
    assert_eq!(plan.try_set("", true), Err(PlanModeError::EmptySessionId));
    assert_eq!(plan.try_enter("   "), Err(PlanModeError::EmptySessionId));
    assert_eq!(plan.try_exit(""), Err(PlanModeError::EmptySessionId));

    // Rejected writes consume no sequence number and create no session.
    assert!(plan.trace("").is_empty());
    assert!(!plan.is_active(""));

    // A normal id still works through both APIs.
    assert!(plan.try_enter("s1").is_ok());
    assert!(plan.is_active("s1"));
    assert_eq!(plan.trace("s1").len(), 1);
}

#[test]
fn goal_driver_append_observer_can_reenter_note_competing() {
    use cordis_rs::core_services::{AgentRecord, provide_agents, provide_goals, provide_sessions};
    use cordis_rs::plugin_ports::{DriveOutcome, GoalRoundDriver};
    use std::sync::Arc;
    use std::time::Duration;

    let rt = tokio::runtime::Runtime::new().unwrap();
    let ctx = rt.block_on(async {
        let ctx = Context::root("goal-driver-reentry");
        provide_sessions(&ctx).await.unwrap();
        provide_goals(&ctx).await.unwrap();
        provide_agents(&ctx).await.unwrap();
        ctx
    });

    let sessions = ctx
        .get::<cordis_rs::core_services::SessionStore>("sessions")
        .unwrap();
    let agents = ctx
        .get::<cordis_rs::core_services::AgentRegistry>("agents")
        .unwrap();
    let goals = ctx
        .get::<cordis_rs::core_services::GoalStore>("goals")
        .unwrap();
    let session = sessions
        .create(Some("reentry-session".to_string()), None)
        .unwrap();
    agents
        .register(AgentRecord {
            id: "a1".to_string(),
            session_id: session.id().to_string(),
            cwd: None,
        })
        .unwrap();
    goals.set("Ship it".to_string(), 3).unwrap();

    let driver = Arc::new(GoalRoundDriver::new());
    let driver_for_observer = driver.clone();
    session.observe(Arc::new(move |_id, _event| {
        driver_for_observer.note_competing();
    }));

    // Run drive on a worker thread with a timeout: a deadlock would hang here.
    let driver_for_thread = driver.clone();
    let ctx_for_thread = ctx.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let result = driver_for_thread.drive(&ctx_for_thread, "a1");
        let _ = tx.send(result);
    });
    let result = rx
        .recv_timeout(Duration::from_secs(3))
        .expect("drive deadlocked");
    assert_eq!(result.unwrap(), DriveOutcome::Queued { round: 1 });

    // The competing flag is consumed by the next drive (swarm review R11-LC01).
    assert_eq!(driver.drive(&ctx, "a1").unwrap(), DriveOutcome::Noop);
}

#[test]
fn schedule_create_accepts_empty_text_without_new_error_variant() {
    use cordis_rs::core_services::ScheduleService;

    let service = ScheduleService::new();
    let record = service.create("", "", 0);
    assert_eq!(record.title, "");
    assert_eq!(record.prompt, "");
    assert!(service.get(&record.id).is_some());
}

#[test]
fn goal_commit_rejected_event_leaves_state_unchanged() {
    use cordis_rs::core_services::{GoalError, GoalStore};

    let store = GoalStore::new();
    let goal = store.set("first objective", 3).unwrap();
    assert_eq!(store.event_count(), 1);

    // A rejected commit must not advance state or append an event (swarm
    // review R14-RB09).
    let rejected = store.set("", 3);
    assert!(matches!(rejected, Err(GoalError::EmptyObjective)));
    assert_eq!(store.event_count(), 1);
    let current = store.get().unwrap();
    assert_eq!(current.objective, "first objective");
    assert_eq!(current.revision, goal.revision);
}

#[test]
#[should_panic(expected = "session_id must not be empty")]
fn plan_mode_set_panics_on_empty_session_id() {
    use cordis_rs::core_services::PlanMode;

    let plan = PlanMode::new();
    let _ = plan.set("", true);
}

#[test]
fn raw_todo_validation_is_deferred_to_to_todo_list() {
    use cordis_rs::plugin_ports::{RawTodo, to_todo_list};

    // The constructor stores invalid fields verbatim (swarm review R18-BD01).
    let raw = RawTodo::new("", "bogus");
    assert_eq!(raw.content, "");
    assert_eq!(raw.status, "bogus");
    assert!(to_todo_list(&[raw], false).is_err());
}
