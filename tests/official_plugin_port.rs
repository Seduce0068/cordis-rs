//! A Rust port of the official `@deepseek-ai/dsh-command-compact` plugin.
//!
//! Source (MIT): `packages/compaction/command-compact/src/index.ts` in
//! deepseek-ai/deepseek-harness. The port keeps the plugin's contract:
//! `inject = ['commands', 'compaction']`, an argument-free `/compact`
//! command, and the human-facing outcome strings.
//!
//! NOTE: this is a LOCAL REPRODUCTION with in-test stubs, NOT a test of the
//! production `src/ports/command_compact.rs` (whose result string differs).
//! Production ports are covered by `tests/production_ports.rs`.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use cordis_rs::{Context, Fiber, Lifecycle, Plugin, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
enum CommandResult {
    Success {
        text: String,
        source_event_seq: Option<usize>,
    },
    Error {
        text: String,
    },
}

#[derive(Default)]
struct Commands {
    registered: Mutex<Vec<String>>,
}

impl Commands {
    fn register(&self, name: &str) {
        self.registered
            .lock()
            .expect("commands poisoned")
            .push(name.to_string());
    }
}

#[derive(Default, Clone)]
struct Compaction {
    calls: Arc<Mutex<u32>>,
}

impl Compaction {
    async fn compact_now(&self) -> Option<CompactOutcome> {
        *self.calls.lock().expect("compaction poisoned") += 1;
        Some(CompactOutcome {
            shadowed_seqs: 3,
            shadowed_token_count: 128,
            summary_seq: 9,
        })
    }
}

struct CompactOutcome {
    shadowed_seqs: usize,
    shadowed_token_count: usize,
    summary_seq: usize,
}

async fn execute_compact_async(raw_input: &str, compaction: &Compaction) -> CommandResult {
    const USAGE: &str = "Usage: /compact (no arguments)";
    if !raw_input.trim().is_empty() {
        return CommandResult::Error {
            text: USAGE.to_string(),
        };
    }
    match compaction.compact_now().await {
        None => CommandResult::Success {
            text: "No compactable history yet.".to_string(),
            source_event_seq: None,
        },
        Some(result) => CommandResult::Success {
            text: format!(
                "Compacted {} history items (~{} tokens).",
                result.shadowed_seqs, result.shadowed_token_count
            ),
            source_event_seq: Some(result.summary_seq),
        },
    }
}

struct CommandCompact {
    last_result: Arc<Mutex<Option<CommandResult>>>,
}

#[async_trait]
impl Plugin for CommandCompact {
    fn name(&self) -> &str {
        "command-compact"
    }

    fn inject(&self) -> &[&str] {
        &["commands", "compaction"]
    }

    async fn apply(&self, ctx: &Context) -> Result<()> {
        let commands = ctx.require::<Commands>("commands").await?;
        let compaction = ctx.require::<Arc<Compaction>>("compaction").await?;
        commands.register("/compact");

        let last_result = self.last_result.clone();
        let compaction = compaction.clone();
        ctx.effect(move |_scope| {
            let last_result = last_result.clone();
            let compaction = compaction.clone();
            async move {
                *last_result.lock().expect("result poisoned") =
                    Some(execute_compact_async("", &compaction).await);
                Ok(())
            }
        })
        .await
    }
}

#[tokio::test]
async fn command_compact_runs_after_both_injections_and_reloads() {
    let ctx = Context::root("official-plugin-port");
    let last_result = Arc::new(Mutex::new(None));
    let fiber = Fiber::mount(
        &ctx,
        Box::new(CommandCompact {
            last_result: last_result.clone(),
        }),
    )
    .await
    .unwrap();

    assert_eq!(fiber.state(), Lifecycle::Pending);
    assert!(last_result.lock().unwrap().is_none());

    ctx.provide("commands", Commands::default()).await.unwrap();
    fiber.refresh().await.unwrap();
    assert_eq!(fiber.state(), Lifecycle::Pending);

    let compaction = Arc::new(Compaction::default());
    ctx.provide("compaction", compaction.clone()).await.unwrap();
    fiber.refresh().await.unwrap();
    assert_eq!(fiber.state(), Lifecycle::Active);

    assert_eq!(
        last_result.lock().unwrap().clone(),
        Some(CommandResult::Success {
            text: "Compacted 3 history items (~128 tokens).".to_string(),
            source_event_seq: Some(9),
        })
    );
    assert_eq!(*compaction.calls.lock().unwrap(), 1);

    // Removing one dependency unloads the fiber, as upstream does.
    ctx.remove_service("compaction").unwrap();
    fiber.refresh().await.unwrap();
    assert_eq!(fiber.state(), Lifecycle::Pending);

    verify_pass5_port_hardening();
}

fn verify_pass5_port_hardening() {
    use cordis_rs::ports::{goal_fold, session_turn_outline, tool_pairing};
    use cordis_rs::services::sessions::SessionEvent;

    // 1. tool_pairing::all_cuts O(N) parity & orphan error reporting.
    let mut events = Vec::new();
    for i in 0u64..200 {
        events.push(SessionEvent {
            seq: i * 2 + 1,
            event_type: "tool/call".to_string(),
            data: serde_json::json!({}),
        });
        events.push(SessionEvent {
            seq: i * 2 + 2,
            event_type: "tool/result".to_string(),
            data: serde_json::json!({}),
        });
    }
    let cuts = tool_pairing::all_cuts(&events).expect("balanced sequence");
    assert_eq!(cuts.len(), events.len() + 1);
    assert!(cuts[0].safe && cuts[0].open_calls == 0);
    assert!(!cuts[1].safe && cuts[1].open_calls == 1);
    assert!(cuts[2].safe && cuts[2].open_calls == 0);
    assert!(cuts.last().unwrap().safe);

    let orphan = vec![SessionEvent {
        seq: 42,
        event_type: "tool/result".to_string(),
        data: serde_json::json!({}),
    }];
    assert_eq!(
        tool_pairing::all_cuts(&orphan),
        Err(tool_pairing::ToolPairingError::OrphanResult { seq: 42 })
    );

    // 2. goal_fold rejects u64::MAX revision/round overflow instead of panicking or wrapping.
    let mut overflow_state = goal_fold::GoalFoldState {
        goal: Some(goal_fold::GoalSnapshot {
            id: "g-max".to_string(),
            revision: u64::MAX,
            objective: "ship".to_string(),
            phase: goal_fold::GoalPhase::Active,
            max_goal_rounds: u64::MAX,
            blocked_reason: None,
        }),
        rounds_started: u64::MAX,
        created_at: Some(1),
        updated_at: Some(1),
        last_ref: None,
        seen_goal_ids: std::iter::once("g-max".to_string()).collect(),
    };
    let wrap_clear = goal_fold::GoalChange::Clear {
        cleared: goal_fold::GoalRef {
            id: "g-max".to_string(),
            revision: 0,
        },
        cleared_at: 2,
    };
    assert!(goal_fold::apply_goal_change(&mut overflow_state, wrap_clear).is_err());

    let wrap_round_event = SessionEvent {
        seq: 1,
        event_type: "user/message".to_string(),
        data: serde_json::json!({
            "source": {
                "kind": "goal",
                "goalId": "g-max",
                "revision": u64::MAX,
                "round": 0
            }
        }),
    };
    assert!(goal_fold::apply_goal_event(&mut overflow_state, &wrap_round_event).is_err());

    // 3. session_turn_outline preview streams large multibyte text with ellipsis.
    let huge = "あ".repeat(10_000);
    let state = session_turn_outline::fold(
        serde_json::Value::Null,
        &SessionEvent {
            seq: 1,
            event_type: "turn/start".to_string(),
            data: serde_json::json!({ "turn": 1 }),
        },
    );
    let state = session_turn_outline::fold(
        state,
        &SessionEvent {
            seq: 2,
            event_type: "user/message".to_string(),
            data: serde_json::json!({
                "source": { "kind": "user" },
                "content": [{ "type": "text", "text": huge }]
            }),
        },
    );
    let prompt = state["turns"][0]["prompt"].as_str().unwrap();
    assert!(prompt.ends_with('…'), "expected ellipsis: {prompt}");
    assert_eq!(
        prompt.chars().count(),
        session_turn_outline::PROMPT_PREVIEW_LIMIT
    );
}
