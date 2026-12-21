//! Session projection, outline, stats, title, and logging port tests.

use cordis_rs::Context;

#[tokio::test]
async fn time_context_plugin_registers_projection() {
    use cordis_rs::core_services::{Session, provide_agents, provide_sessions};
    use cordis_rs::plugin_ports::{TimeContextPluginConfig, mount_time_context};

    let ctx = Context::root("time-context-port");
    provide_agents(&ctx).await.unwrap();
    let (sessions, projections) = provide_sessions(&ctx).await.unwrap();
    mount_time_context(
        &ctx,
        TimeContextPluginConfig {
            refresh_interval_ms: 1000,
            time_zone: Some("Asia/Tokyo".to_string()),
        },
    )
    .await
    .unwrap();

    let session = sessions.create(Some("tc-1".to_string()), None).unwrap();
    session.append("turn/start", serde_json::json!({}));
    session.append("user/message", serde_json::json!({ "text": "hi" }));
    let view = projections.view("timeContext", &session);
    assert!(view.is_some());
    let view = view.unwrap();
    assert_eq!(view["turns"], 1);
    assert_eq!(view["messages"], 1);
    let _ = Session::new("unused", None);
}

#[tokio::test]
async fn tmux_context_projects_samples_and_gates_step_one() {
    use cordis_rs::core_services::{TmuxContext, provide_agents, provide_sessions};
    use cordis_rs::plugin_ports::{
        TmuxContextPluginConfig, mount_tmux_context, sample_reading, should_sample,
    };

    let ctx = Context::root("tmux-context-port");
    provide_agents(&ctx).await.unwrap();
    let (sessions, projections) = provide_sessions(&ctx).await.unwrap();
    mount_tmux_context(&ctx, TmuxContextPluginConfig::default())
        .await
        .unwrap();

    let session = sessions.create(Some("tmux-1".to_string()), None).unwrap();
    session.append(
        "user/message",
        serde_json::json!({
            "source": { "kind": "tmux-context" },
            "text": "tmux location (turn 1):\nmain:0"
        }),
    );
    let view = projections.view("tmuxContext", &session).unwrap();
    assert_eq!(view["samples"], 1);

    let location = cordis_rs::core_services::parse_location(
        "main\\t0\\tshell\\t1\\t%3\\t1\\t0\\t=,80,24,0,0,0",
    )
    .unwrap();
    let helper = TmuxContext::new();
    assert!(should_sample(&helper, 1, &location));
    assert!(!should_sample(&helper, 2, &location));
    assert!(sample_reading(1, 1, &location, "2026-11-18T05:00:00+09:00").contains("session=main"));
}

#[tokio::test]
async fn session_turn_outline_folds_turns_and_commits_draft() {
    use cordis_rs::core_services::{Session, provide_agents, provide_sessions};
    use cordis_rs::plugin_ports::mount_session_turn_outline;

    let ctx = Context::root("turn-outline-port");
    provide_agents(&ctx).await.unwrap();
    let (sessions, projections) = provide_sessions(&ctx).await.unwrap();
    mount_session_turn_outline(&ctx).await.unwrap();
    let session = sessions
        .create(Some("outline-1".to_string()), None)
        .unwrap();

    session.append("turn/start", serde_json::json!({ "turn": 1 }));
    session.append(
        "user/message",
        serde_json::json!({
            "source": { "kind": "user" },
            "content": [{ "type": "text", "text": "  hello   world  " }]
        }),
    );
    session.append(
        "assistant/message",
        serde_json::json!({
            "message": { "content": [{ "type": "text", "text": "draft answer" }] }
        }),
    );
    let before_end = projections.view("turnOutline", &session).unwrap();
    assert_eq!(before_end["turns"][0]["response"], "");

    session.append("turn/end", serde_json::json!({}));
    let view = projections.view("turnOutline", &session).unwrap();
    assert_eq!(view["turns"].as_array().unwrap().len(), 1);
    assert_eq!(view["turns"][0]["prompt"], "hello world");
    assert_eq!(view["turns"][0]["response"], "draft answer");

    // Steering message must not overwrite the first prompt; a new turn appends.
    session.append(
        "user/message",
        serde_json::json!({
            "source": { "kind": "user" },
            "content": [{ "type": "text", "text": "steering" }]
        }),
    );
    session.append("turn/start", serde_json::json!({ "turn": 2 }));
    let view = projections.view("turnOutline", &session).unwrap();
    assert_eq!(view["turns"].as_array().unwrap().len(), 2);
    assert_eq!(view["turns"][0]["prompt"], "hello world");

    // Non-user sources never fill a prompt.
    session.append(
        "user/message",
        serde_json::json!({
            "source": { "kind": "time-context" },
            "content": [{ "type": "text", "text": "injected" }]
        }),
    );
    let view = projections.view("turnOutline", &session).unwrap();
    assert_eq!(view["turns"][1]["prompt"], "");

    let _ = Session::new("unused", None);
}

#[tokio::test]
async fn session_title_first_prompt_validates_and_strips_emphasis() {
    use cordis_rs::plugin_ports::{
        FirstPromptTitleConfig, first_title_line, mount_session_title_first_prompt_llm,
        strip_emphasis,
    };

    let valid = FirstPromptTitleConfig {
        provider: "deepseek".to_string(),
        model: "deepseek-chat".to_string(),
        ..Default::default()
    };
    let ctx = Context::root("first-prompt-title");
    mount_session_title_first_prompt_llm(&ctx, valid)
        .await
        .unwrap();

    let bad = FirstPromptTitleConfig {
        target_words: 0,
        provider: "deepseek".to_string(),
        model: "m".to_string(),
        ..Default::default()
    };
    assert!(
        mount_session_title_first_prompt_llm(&Context::root("bad-title"), bad)
            .await
            .is_err()
    );

    assert_eq!(strip_emphasis("**A title**"), "A title");
    assert_eq!(strip_emphasis("*one*"), "one");
    assert_eq!(strip_emphasis("plain"), "plain");
    assert_eq!(
        first_title_line("  **Hello**\nsecond"),
        Some("Hello".to_string())
    );
    assert_eq!(first_title_line("\n\n"), None);
}

#[tokio::test]
async fn session_stats_folds_steps_tools_and_clears_pending() {
    use cordis_rs::core_services::{Session, provide_agents, provide_sessions};
    use cordis_rs::plugin_ports::{mount_session_stats, session_stats_view};

    let ctx = Context::root("session-stats-port");
    provide_agents(&ctx).await.unwrap();
    let (sessions, projections) = provide_sessions(&ctx).await.unwrap();
    mount_session_stats(&ctx).await.unwrap();
    let session = sessions.create(Some("stats-1".to_string()), None).unwrap();

    session.append("step/start", serde_json::json!({ "turn": 1, "step": 1 }));
    session.append(
        "assistant/message",
        serde_json::json!({
            "turn": 1, "step": 1, "text": "hi",
            "usage": { "outputTokens": 5 }
        }),
    );
    session.append("tool/call", serde_json::json!({ "tool": "echo" }));
    session.append("tool/result", serde_json::json!({ "text": "ok" }));
    session.append("step/end", serde_json::json!({ "turn": 1 }));
    session.append("turn/end", serde_json::json!({}));

    let state = projections.view("sessionStats", &session).unwrap();
    let wire = session_stats_view(&state);
    assert_eq!(wire["steps"], 1);
    assert_eq!(wire["turns"], 1);
    assert_eq!(wire["llmEvents"], 1);
    assert_eq!(wire["decodeTokens"], 5);
    assert_eq!(wire["toolMs"], 1); // one event apart (count unit)
    assert_eq!(wire["approximate"], true);

    // Unmatched results do not poison state; pending cleared at turn/end.
    session.append("tool/result", serde_json::json!({ "text": "late" }));
    let state = projections.view("sessionStats", &session).unwrap();
    assert_eq!(session_stats_view(&state)["unmatched"], 1);

    let _ = Session::new("unused", None);
}

#[tokio::test]
async fn session_log_deepseek_builds_incremental_field_and_watermark() {
    use cordis_rs::core_services::provide_sessions;
    use cordis_rs::plugin_ports::{
        SessionLogConfig, WATERMARK_EVENT, accepted_seq, fitting_prefix, prepare_field,
    };

    let ctx = Context::root("session-log-port");
    let (sessions, _) = provide_sessions(&ctx).await.unwrap();
    let session = sessions.create(Some("log-1".to_string()), None).unwrap();
    for index in 1..=5 {
        session.append(
            "user/message",
            serde_json::json!({ "text": format!("m{index}") }),
        );
    }

    let request = serde_json::json!({ "sessionId": "log-1" });

    // Egress is opt-in, and the allowlist never carries conversation text.
    assert!(!SessionLogConfig::default().enabled);
    assert!(
        prepare_field(&sessions, &request, &SessionLogConfig::default())
            .unwrap()
            .is_none(),
        "default config must not upload the session log"
    );
    let config = SessionLogConfig {
        enabled: true,
        ..SessionLogConfig::default()
    };
    let prepared = prepare_field(&sessions, &request, &config)
        .unwrap()
        .unwrap();
    assert_eq!(prepared.value["events"].as_array().unwrap().len(), 5);
    assert_eq!(prepared.value["afterSeq"], 0);
    assert_eq!(prepared.value["throughSeq"], 5);
    assert_eq!(prepared.value["events"][0]["data"]["text"], "[redacted]");
    assert!(!cordis_rs::plugin_ports::ALLOWED_DATA_KEYS.contains(&"text"));

    // Accept appends a watermark; next prepare starts after it.
    prepared.accept.as_ref().unwrap()().unwrap();
    let next = prepare_field(&sessions, &request, &config).unwrap();
    assert!(next.is_none(), "no new events after watermark");

    let watermark_events = session
        .events()
        .into_iter()
        .map(|event| {
            serde_json::json!({
                "type": event.event_type,
                "version": event.data.get("version").cloned().unwrap_or(serde_json::Value::Null),
                "last_seq": event.data.get("last_seq").cloned().unwrap_or(serde_json::Value::Null),
            })
        })
        .collect::<Vec<_>>();
    assert_eq!(accepted_seq(&watermark_events), 5);

    // Tight budget keeps only a whole-event prefix (no byte slicing).
    let (events, through) = fitting_prefix(&sessions, "log-1", 0, 250).unwrap();
    assert!(!events.is_empty() && events.len() < 5);
    assert!((1..=5).contains(&through));

    // Foreign watermark generation is ignored.
    assert_eq!(
        accepted_seq(&[serde_json::json!({
            "type": WATERMARK_EVENT, "version": 2, "last_seq": 99
        })]),
        0
    );
}

#[test]
fn session_filename_generates_and_parses_canonical_names() {
    use cordis_rs::plugin_ports::{
        parse_session_format_log_filename, session_format_log_filename, session_format_version,
    };

    // Round-trip for v0, v1 and v12.
    for version in [0u32, 1, 12] {
        let name = session_format_log_filename(version);
        assert_eq!(parse_session_format_log_filename(&name), Some(version));
    }
    assert_eq!(session_format_log_filename(0), "session.jsonl");
    assert_eq!(session_format_log_filename(1), "session.v1.jsonl");

    // Non-canonical names are rejected.
    for name in [
        "session.v01.jsonl",
        "session.v0.jsonl",
        "session.V1.jsonl",
        "session.v1.jsonl.gz",
        "session.jsonl.tmp",
        "SESSION.jsonl",
        "other.jsonl",
        "session.v1.jsonl\n",
    ] {
        assert_eq!(parse_session_format_log_filename(name), None, "{name}");
    }

    // Version validation.
    assert_eq!(session_format_version(3, "label").unwrap(), 3);
    assert!(session_format_version(-1, "label").is_err());
    assert!(session_format_version(i64::MAX, "label").is_err());
}

#[test]
fn llm_message_helpers_bound_summary_and_extract_text() {
    use cordis_rs::plugin_ports::{bound_context_summary, extract_text_content};

    // 119 / 120 chars unchanged, 121 -> 119 + ellipsis (ellipsis included in 120).
    let s119 = "a".repeat(119);
    let s120 = "a".repeat(120);
    let s121 = "a".repeat(121);
    assert_eq!(bound_context_summary(&s119), s119);
    assert_eq!(bound_context_summary(&s120), s120);
    let clipped = bound_context_summary(&s121);
    assert_eq!(clipped.chars().count(), 120);
    assert!(clipped.ends_with('…'));

    // UTF-8 multibyte text never panics at a byte boundary.
    let unicode = "あ".repeat(130);
    assert_eq!(bound_context_summary(&unicode).chars().count(), 120);

    // Only text blocks are extracted, order preserved, separator applied.
    let content = serde_json::json!([
        {"type": "text", "text": "first"},
        {"type": "image", "url": "x"},
        {"type": "text", "text": "second"},
        {"type": "text", "text": ""}
    ]);
    assert_eq!(extract_text_content(&content, " "), "first second");
    assert_eq!(extract_text_content(&content, "\n"), "first\nsecond");
    assert_eq!(extract_text_content(&serde_json::json!([]), " "), "");
}

#[test]
fn session_log_masks_sensitive_data_before_egress() {
    use cordis_rs::plugin_ports::mask_event_data;

    let mut nested = serde_json::Map::new();
    nested.insert("password".to_string(), serde_json::json!("hidden"));
    let data = serde_json::json!({
        "text": "hello",
        "role": "user",
        "api_key": "super-secret",
        "nested": nested,
    });
    let masked = mask_event_data(&data);
    assert_eq!(masked["text"], "[redacted]");
    assert_eq!(masked["role"], "user");
    assert_eq!(masked["api_key"], "[redacted]");
    assert_eq!(masked["nested"], "[redacted]");

    // Idempotent: re-masking produces the same value.
    assert_eq!(mask_event_data(&masked), masked);

    // Scalar payloads carry no key-level signal and are fully redacted.
    assert_eq!(mask_event_data(&serde_json::json!("secret")), "[redacted]");
}

#[tokio::test]
async fn session_stats_attempt_then_message_counts_ttft_once() {
    use cordis_rs::core_services::{provide_agents, provide_sessions};
    use cordis_rs::plugin_ports::{mount_session_stats, session_stats_view};

    let ctx = Context::root("session-stats-ttft");
    provide_agents(&ctx).await.unwrap();
    let (sessions, projections) = provide_sessions(&ctx).await.unwrap();
    mount_session_stats(&ctx).await.unwrap();
    let session = sessions.create(Some("ttft-1".to_string()), None).unwrap();

    session.append("step/start", serde_json::json!({ "turn": 1, "step": 1 }));
    session.append(
        "assistant/attempt",
        serde_json::json!({ "turn": 1, "step": 1 }),
    );
    session.append(
        "assistant/message",
        serde_json::json!({ "turn": 1, "step": 1, "text": "hi" }),
    );

    let state = projections.view("sessionStats", &session).unwrap();
    let stats = session_stats_view(&state);
    assert_eq!(
        stats["ttftEvents"], 1,
        "first token counted once (R12-IV08)"
    );
    assert_eq!(stats["ttftSteps"], 1);
}
