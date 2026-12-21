//! Workspace, time/tmux context, OTEL, telemetry, and platform integration tests.

use cordis_rs::Context;

#[tokio::test]
async fn workspace_registry_orders_and_attaches_sessions() {
    use cordis_rs::core_services::{WorkspaceError, provide_workspace};

    let ctx = Context::root("workspace");
    let registry = provide_workspace(&ctx).await.unwrap();

    let w1 = registry.create("w1", "/home/user/project-a").unwrap();
    let _w2 = registry.create("w2", "/home/user/project-b").unwrap();
    assert_eq!(w1.title, "project-a");
    assert!(matches!(
        registry.create("w1", "/another"),
        Err(WorkspaceError::Duplicate(_))
    ));

    registry.attach("w1", "s1").unwrap();
    registry.attach("w1", "s1").unwrap(); // idempotent
    registry.attach("w1", "s2").unwrap();
    assert_eq!(registry.sessions_in("w1"), ["s1", "s2"]);

    let list = registry.list();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].id, "w1"); // durable registry order

    assert!(matches!(
        registry.attach("missing", "s1"),
        Err(WorkspaceError::NotFound(_))
    ));
    registry.archive("w1").unwrap();
    assert!(matches!(
        registry.attach("w1", "s3"),
        Err(WorkspaceError::Archived(_))
    ));
    // Archived records remain visible for display but reject mutations
    // (swarm review R17-DUAL2-05).
    assert!(registry.get("w1").is_some());
    assert!(registry.get("w1").unwrap().archived);
}

#[tokio::test]
async fn agent_registry_creates_and_lists_agents() {
    use std::sync::Arc as StdArc;

    use cordis_rs::core_services::{AgentError, AgentRecord, provide_agents};

    let ctx = Context::root("agents");
    let registry = provide_agents(&ctx).await.unwrap();

    let _factory = registry.register_factory(
        "demo",
        StdArc::new(|id| {
            Ok(AgentRecord {
                id: id.to_string(),
                session_id: String::new(),
                cwd: Some("/tmp".to_string()),
            })
        }),
    );

    let agent = registry.create("demo", "a-1").unwrap();
    assert_eq!(agent.id, "a-1");
    assert_eq!(agent.session_id, "a-1"); // 1:1 with session
    assert_eq!(agent.cwd.as_deref(), Some("/tmp"));

    assert!(matches!(
        registry.create("demo", "a-1"),
        Err(AgentError::Duplicate(_))
    ));
    assert!(matches!(
        registry.create("unknown", "a-2"),
        Err(AgentError::UnknownFactory(_))
    ));

    let direct = AgentRecord {
        id: "a-2".to_string(),
        session_id: "a-2".to_string(),
        cwd: None,
    };
    let _disposer = registry.register(direct).unwrap();
    assert_eq!(registry.list().len(), 2);
    assert!(registry.get("a-1").is_some());
    assert!(registry.get("missing").is_none());
}

#[tokio::test]
async fn otel_event_channels_batch_and_bound_records() {
    use cordis_rs::core_services::{EventLogOptions, TelemetryError, provide_otel};
    use std::collections::HashMap;

    let ctx = Context::root("otel");
    let otel = provide_otel(&ctx).await.unwrap();
    assert!(otel.channel_names().is_empty());

    let (reporter, _disposer) = otel.event_channel(
        "diagnostics",
        EventLogOptions {
            max_events: 3,
            batch_size: 2,
        },
    );
    assert_eq!(otel.channel_names(), ["diagnostics"]);

    let mut attrs = HashMap::new();
    attrs.insert("kind".to_string(), "test".to_string());
    assert!(!reporter.record("tick", attrs.clone()).unwrap());
    assert!(reporter.record("tick", attrs.clone()).unwrap()); // batch boundary (2 ticks)
    assert!(!reporter.record("tick", attrs.clone()).unwrap());
    reporter.record("tick", attrs.clone()).unwrap();
    assert_eq!(reporter.events().len(), 3); // bounded by max_events
    assert_eq!(reporter.dropped(), 1); // one event evicted by the cap (R5-VU04)
    assert_eq!(reporter.count("tick"), 4);
    assert!(reporter.record("", attrs).is_err());
    assert!(matches!(
        reporter.record("", HashMap::new()),
        Err(TelemetryError::InvalidName)
    ));
}

#[tokio::test]
async fn time_context_formats_samples_and_respects_refresh_interval() {
    use cordis_rs::core_services::{
        TimeContext, TimeContextConfig, format_sample, has_utc_offset, provide_time_context,
        validate_refresh_interval,
    };

    let ctx = Context::root("time-context");
    let _service = provide_time_context(&ctx).await.unwrap();
    assert!(validate_refresh_interval(1000).is_ok());

    let line = format_sample(7, 3, "2026-11-17T21:56:29+09:00").unwrap();
    assert_eq!(
        line,
        "Time sampled while preparing turn 7, step 3: 2026-11-17T21:56:29+09:00\n"
    );
    assert!(format_sample(1, 1, "2026-11-17T12:56:29Z").is_ok());
    assert!(format_sample(1, 1, "2026-11-17T12:56:29").is_err());
    assert!(has_utc_offset("2026-11-17T12:56:29-05:00"));
    assert!(!has_utc_offset("no-offset"));

    let throttled = TimeContext::new(TimeContextConfig {
        refresh_interval_ms: 1000,
    })
    .unwrap();
    assert!(throttled.should_inject(10_000));
    throttled.mark_injected(10_000);
    assert!(!throttled.should_inject(10_500));
    assert!(throttled.should_inject(11_000));
}

#[tokio::test]
async fn harness_dev_context_injects_runtime_values() {
    use cordis_rs::core_services::AssembleContext;
    use cordis_rs::plugin_ports::{
        HARNESS_SOURCE_KEY, WEB_GUI_URL_KEY, harness_context_value, with_harness_context,
    };

    let context = with_harness_context(
        AssembleContext::default(),
        "/opt/dsh",
        "https://example.ts.net:8445/",
    );
    assert_eq!(
        harness_context_value(&context, HARNESS_SOURCE_KEY),
        Some("/opt/dsh")
    );
    assert_eq!(
        harness_context_value(&context, WEB_GUI_URL_KEY),
        Some("https://example.ts.net:8445/")
    );
    assert!(harness_context_value(&context, "missing").is_none());
}

#[tokio::test]
async fn tmux_context_parses_and_formats_locations() {
    use cordis_rs::core_services::{TmuxContext, TmuxLocation, format_reading, parse_location};

    let raw = "main\\t0\\tshell\\t1\\t%3\\t1\\t0\\t=,80,24,0,0,0";
    let location = parse_location(raw).unwrap();
    assert_eq!(location.session_name, "main");
    assert_eq!(location.window_name, "shell");
    assert_eq!(location.pane_id, "%3");
    assert!(parse_location("only\\ttwo").is_err());

    let line = format_reading(4, 2, &location, "2026-11-18T00:00:00+09:00");
    assert!(line.contains("turn 4, step 2"));
    assert!(line.contains("session=main"));
    assert!(line.contains("window=0:shell"));

    let context = TmuxContext::new();
    assert!(context.should_inject(&location));
    context.mark_injected(location.clone());
    assert!(!context.should_inject(&location));
    let moved = TmuxLocation {
        window_name: "editor".to_string(),
        ..location
    };
    assert!(context.should_inject(&moved));
}

#[tokio::test]
async fn repeat_reminder_detects_consecutive_identical_calls() {
    use cordis_rs::core_services::{
        ReminderConfig, RepeatToolReminder, canonicalize, validate_thresholds,
    };

    assert!(validate_thresholds(&[3, 5]).is_ok());
    assert!(validate_thresholds(&[]).is_err());
    assert!(validate_thresholds(&[1]).is_err());
    assert!(validate_thresholds(&[3, 3]).is_err());

    // Deep key-sort makes argument order irrelevant.
    let a = serde_json::json!({ "b": 2, "a": 1 });
    let b = serde_json::json!({ "a": 1, "b": 2 });
    assert_eq!(canonicalize(&a), canonicalize(&b));

    let mut detector = RepeatToolReminder::new(ReminderConfig {
        thresholds: vec![3],
        ..Default::default()
    })
    .unwrap();
    for _ in 0..2 {
        assert!(detector.observe("bash", &a).is_none());
    }
    let reminder = detector.observe("bash", &b).unwrap();
    assert_eq!(reminder.run_length, 3);
    assert!(!reminder.detailed);

    // A different call resets the chain.
    assert!(detector.observe("fs", &a).is_none());
}

#[test]
fn otel_exporter_redacts_secrets_and_builds_otlp_payload() {
    use cordis_rs::plugin_ports::{
        FakeCollector, OTelExporter, RedactingExporter, otlp_payload, redact_record,
    };
    use std::collections::HashMap;
    use std::sync::Arc;

    let mut attributes = HashMap::new();
    attributes.insert("tool".to_string(), "bash".to_string());
    attributes.insert("api_key".to_string(), "super-secret".to_string());
    let record = cordis_rs::core_services::EventRecord {
        name: "tool\ncall".to_string(),
        attributes,
        seq: 1,
    };

    // Redaction strips control chars from names and masks unlisted attributes.
    let redacted = redact_record(&record);
    assert_eq!(redacted.name, "toolcall");
    assert_eq!(redacted.attributes["tool"], "bash");
    assert_eq!(redacted.attributes["api_key"], "[redacted]");

    // The wrapper applies redaction exactly once before delegating.
    let collector = FakeCollector::new();
    let exporter = RedactingExporter::new(Arc::new(collector.clone()) as Arc<dyn OTelExporter>);
    exporter.export(&[record]).unwrap();
    let batches = collector.batches();
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0][0].attributes["api_key"], "[redacted]");

    // OTLP payload uses the redacted values.
    let payload = otlp_payload(&batches[0]);
    let text = payload.to_string();
    assert!(!text.contains("super-secret"));
    assert!(text.contains("resourceLogs"));
}

#[test]
fn otlp_payload_always_redacts_raw_records() {
    use cordis_rs::plugin_ports::{otlp_payload, redact_record};
    use cordis_rs::services::telemetry::EventRecord;
    use std::collections::HashMap;

    let mut attrs = HashMap::new();
    attrs.insert("api_key".to_string(), "super-secret".to_string());
    attrs.insert("tool".to_string(), "bash\nINJECTED".to_string());
    let raw = EventRecord {
        name: "evil\nline".to_string(),
        attributes: attrs,
        seq: 7,
    };

    // Passing a RAW record directly must not leak the secret (R4-OB01).
    let payload = otlp_payload(std::slice::from_ref(&raw)).to_string();
    assert!(
        !payload.contains("super-secret"),
        "secret leaked: {payload}"
    );
    assert!(
        !payload.contains('\n'),
        "raw control char in payload: {payload}"
    );
    assert!(payload.contains("[redacted]"));

    // Idempotence: redact_record is stable under a second application
    // (compare records directly; HashMap iteration order is not significant).
    let safe = redact_record(&raw);
    let twice = redact_record(&safe);
    assert_eq!(safe, twice);
}

#[test]
fn otlp_redaction_caps_length_idempotently() {
    use cordis_rs::plugin_ports::{MAX_NAME_LEN, MAX_SESSION_ID_LEN, MAX_VALUE_LEN, redact_record};
    use cordis_rs::services::telemetry::EventRecord;
    use std::collections::HashMap;

    let mut attrs = HashMap::new();
    attrs.insert("tool".to_string(), "x".repeat(MAX_VALUE_LEN + 500));
    attrs.insert(
        "session_id".to_string(),
        "s".repeat(MAX_SESSION_ID_LEN + 500),
    );
    attrs.insert("secret".to_string(), "y".repeat(MAX_VALUE_LEN + 500));
    let raw = EventRecord {
        name: "n".repeat(MAX_NAME_LEN + 500),
        attributes: attrs,
        seq: 1,
    };

    let once = redact_record(&raw);
    // Long values truncated with marker; secret always redacted.
    assert!(once.name.chars().count() <= MAX_NAME_LEN);
    assert!(once.name.ends_with("…[truncated]"));
    assert!(once.attributes["tool"].chars().count() <= MAX_VALUE_LEN);
    assert!(once.attributes["session_id"].chars().count() <= MAX_SESSION_ID_LEN);
    assert_eq!(once.attributes["secret"], "[redacted]");

    // Idempotence: a second redaction does not stack markers.
    let twice = redact_record(&once);
    assert_eq!(once, twice);

    // UTF-8 safe: multibyte chars cut at a valid boundary.
    let mut utf8_attrs = HashMap::new();
    utf8_attrs.insert("tool".to_string(), "あ".repeat(MAX_VALUE_LEN + 100));
    let utf8 = redact_record(&EventRecord {
        name: "evt".to_string(),
        attributes: utf8_attrs,
        seq: 2,
    });
    let value = &utf8.attributes["tool"];
    assert!(std::str::from_utf8(value.as_bytes()).is_ok());
    assert!(value.chars().count() <= MAX_VALUE_LEN);
}

#[test]
fn redacting_exporter_counts_failures_without_failing_host() {
    use cordis_rs::plugin_ports::{OTelExporter, RedactingExporter};
    use cordis_rs::services::telemetry::{EventRecord, TelemetryError};
    use std::collections::HashMap;
    use std::sync::Arc;

    struct AlwaysFails;
    impl OTelExporter for AlwaysFails {
        fn export(&self, _records: &[EventRecord]) -> Result<(), TelemetryError> {
            Err(TelemetryError::InvalidName)
        }
    }

    let record = EventRecord {
        name: "evt".to_string(),
        attributes: HashMap::new(),
        seq: 1,
    };
    let exporter = RedactingExporter::new(Arc::new(AlwaysFails));
    assert_eq!(exporter.failures(), 0);

    // Host-facing API keeps returning Ok (R4-OB04).
    assert!(exporter.export(std::slice::from_ref(&record)).is_ok());
    assert_eq!(exporter.failures(), 1);
    exporter.export(std::slice::from_ref(&record)).unwrap();
    assert_eq!(exporter.failures(), 2);

    // Clones share the counter.
    let clone = exporter.clone();
    clone.export(&[record]).unwrap();
    assert_eq!(exporter.failures(), 3);
    assert_eq!(clone.failures(), 3);
}

#[test]
fn otlp_payload_carries_export_timestamp() {
    use cordis_rs::plugin_ports::otlp_payload;
    use cordis_rs::services::telemetry::EventRecord;
    use std::collections::HashMap;

    let record = EventRecord {
        name: "evt".to_string(),
        attributes: HashMap::new(),
        seq: 1,
    };

    let payload = otlp_payload(std::slice::from_ref(&record));
    let nano = payload["resourceLogs"][0]["scopeLogs"][0]["logRecords"][0]["timeUnixNano"]
        .as_str()
        .unwrap();
    assert_ne!(nano, "0", "timestamp must not be the fixed placeholder");
    assert!(
        nano.chars().all(|ch| ch.is_ascii_digit()) && nano.len() >= 18,
        "timestamp must be unix nanoseconds as a numeric string: {nano}"
    );
}

#[test]
fn telemetry_counters_are_bounded_and_collapse_into_other() {
    use cordis_rs::core_services::{EventLogOptions, EventLogReporter, OTHER_COUNTER_KEY};

    let reporter =
        EventLogReporter::new("bounded", EventLogOptions::default()).with_max_counters(2);

    // First two names get their own counters.
    reporter
        .record("alpha", std::collections::HashMap::new())
        .unwrap();
    reporter
        .record("alpha", std::collections::HashMap::new())
        .unwrap();
    reporter
        .record("beta", std::collections::HashMap::new())
        .unwrap();
    assert_eq!(reporter.count("alpha"), 2);
    assert_eq!(reporter.count("beta"), 1);

    // Third and later names collapse into the shared bucket.
    reporter
        .record("gamma", std::collections::HashMap::new())
        .unwrap();
    reporter
        .record("delta", std::collections::HashMap::new())
        .unwrap();
    assert_eq!(reporter.count("gamma"), 0); // unknown name not tracked separately
    assert_eq!(reporter.count(OTHER_COUNTER_KEY), 2);

    // Reserved key cannot collide with a user event name.
    reporter
        .record(OTHER_COUNTER_KEY, std::collections::HashMap::new())
        .unwrap();
    assert_eq!(reporter.count(OTHER_COUNTER_KEY), 3);
}

#[test]
fn event_log_options_reject_zero_values() {
    use cordis_rs::core_services::EventLogOptions;

    for options in [
        EventLogOptions {
            max_events: 0,
            batch_size: 100,
        },
        EventLogOptions {
            max_events: 100,
            batch_size: 0,
        },
    ] {
        // new() itself now fails fast on invalid options (swarm review R3-CF07).
        assert!(options.validate().is_err());
    }

    assert!(EventLogOptions::default().validate().is_ok());
}

#[test]
#[should_panic(expected = "invalid EventLogOptions")]
fn event_log_reporter_new_rejects_invalid_options() {
    use cordis_rs::core_services::{EventLogOptions, EventLogReporter};
    let _ = EventLogReporter::new(
        "invalid",
        EventLogOptions {
            max_events: 0,
            batch_size: 100,
        },
    );
}

#[test]
fn plugin_error_preserves_source_chain() {
    use cordis_rs::Error;
    use std::error::Error as _;

    let inner = Error::ServiceNotFound("config".to_string());
    let wrapped = Error::Plugin("greeter".to_string(), Box::new(inner));
    let source = wrapped
        .source()
        .expect("Plugin must expose its cause via source()");
    assert!(source.to_string().contains("config"));
    assert!(wrapped.to_string().contains("greeter"));
}

#[test]
fn time_and_tmux_context_share_state_across_clones() {
    use cordis_rs::core_services::{TimeContext, TimeContextConfig, TmuxContext, TmuxLocation};

    let time = TimeContext::new(TimeContextConfig {
        refresh_interval_ms: 1000,
    })
    .unwrap();
    let time_clone = time.clone();
    assert!(time_clone.should_inject(100));
    time.mark_injected(100);
    assert!(
        !time_clone.should_inject(200),
        "clones must share injection state (swarm review R8-AP02)"
    );

    let tmux = TmuxContext::new();
    let tmux_clone = tmux.clone();
    let location = TmuxLocation {
        session_name: "s".to_string(),
        window_index: "0".to_string(),
        window_name: "w".to_string(),
        pane_index: "0".to_string(),
        pane_id: "%1".to_string(),
        window_active: "1".to_string(),
        pane_active: "1".to_string(),
        window_layout: "x".to_string(),
    };
    assert!(tmux_clone.should_inject(&location));
    tmux.mark_injected(location.clone());
    assert!(!tmux_clone.should_inject(&location));
}

#[test]
fn otlp_payload_uses_per_event_timestamps() {
    use cordis_rs::core_services::{EventLogOptions, EventLogReporter};
    use cordis_rs::plugin_ports::otlp_payload_with_timestamps;

    let reporter = EventLogReporter::new(
        "test",
        EventLogOptions {
            max_events: 10,
            batch_size: 100,
        },
    );
    reporter
        .record("first", std::collections::HashMap::new())
        .unwrap();
    reporter
        .record("second", std::collections::HashMap::new())
        .unwrap();

    let dated = reporter.events_with_timestamps();
    assert_eq!(dated.len(), 2);
    assert!(dated[0].1 <= dated[1].1, "captured times must be monotonic");

    let records: Vec<_> = dated.iter().map(|(record, _)| record.clone()).collect();
    let times: Vec<u64> = dated.iter().map(|(_, ms)| *ms).collect();
    let payload = otlp_payload_with_timestamps(&records, &times).to_string();
    assert!(payload.contains(&(times[0] * 1_000_000).to_string()));
    assert!(payload.contains(&(times[1] * 1_000_000).to_string()));
}

#[tokio::test]
async fn stale_provider_disposer_keeps_newer_registration() {
    use cordis_rs::core_services::{AgentFactory, AgentRecord, AgentRegistry, SubagentRegistry};
    use std::sync::Arc;

    let subagents = SubagentRegistry::default();
    let handler: cordis_rs::services::subagents::SubagentHandler =
        Arc::new(|_| Box::pin(async { "first".to_string() }));
    let old = subagents.register("worker", handler.clone());
    let new = subagents.register("worker", handler);

    old.dispose().await.unwrap();
    assert!(subagents.names().iter().any(|name| name == "worker"));

    new.dispose().await.unwrap();
    assert!(!subagents.names().iter().any(|name| name == "worker"));

    let agents = AgentRegistry::new();
    let factory: AgentFactory = Arc::new(|id| {
        Ok(AgentRecord {
            id: id.to_string(),
            session_id: id.to_string(),
            cwd: None,
        })
    });
    let old_factory = agents.register_factory("builder", factory.clone());
    let new_factory = agents.register_factory("builder", factory);
    old_factory.dispose().await.unwrap();
    assert!(
        agents.create("builder", "a").is_ok(),
        "new factory must survive a stale disposer"
    );
    new_factory.dispose().await.unwrap();
}

#[test]
fn workspace_archived_id_can_be_reused_without_order_duplication() {
    use cordis_rs::core_services::{WorkspaceError, WorkspaceRegistry};

    let registry = WorkspaceRegistry::new();
    let first = registry.create("w1", "/old").unwrap();
    assert!(!first.archived);

    // A live id still cannot be recreated.
    assert!(matches!(
        registry.create("w1", "/other"),
        Err(WorkspaceError::Duplicate(_))
    ));

    registry.archive("w1").unwrap();
    let reused = registry.create("w1", "/new").unwrap();
    assert!(!reused.archived);
    assert_eq!(reused.path, "/new");
    assert!(reused.session_ids.is_empty());

    // Original order position is kept (no duplicate entry), and attach works
    // on the fresh record (swarm review R10-TX02).
    assert_eq!(registry.list().len(), 1);
    assert!(registry.attach("w1", "s3").is_ok());
    assert_eq!(registry.sessions_in("w1"), vec!["s3"]);
}

#[test]
fn otel_timestamp_overflow_saturates() {
    use cordis_rs::core_services::EventRecord;
    use cordis_rs::plugin_ports::otlp_payload_with_timestamps;

    let record = EventRecord {
        name: "x".to_string(),
        attributes: std::collections::HashMap::new(),
        seq: 1,
    };
    let payload = otlp_payload_with_timestamps(&[record], &[u64::MAX]);
    let rendered = payload.to_string();
    assert!(rendered.contains(&u64::MAX.to_string()));
    // The wrapped (release-mode) product would be 2^64 - 1_000_000.
    assert!(!rendered.contains(&(u64::MAX - 999_999).to_string()));
}

#[test]
fn time_context_zero_refresh_interval_means_every_step() {
    use cordis_rs::core_services::{TimeContext, TimeContextConfig, validate_refresh_interval};

    assert!(validate_refresh_interval(0).is_ok());
    assert!(validate_refresh_interval(1000).is_ok());
    assert!(validate_refresh_interval(i64::MAX as u64 + 1).is_err());
    // Zero is documented as "inject every step" (swarm review R19-TM01).
    let ctx = TimeContext::new(TimeContextConfig {
        refresh_interval_ms: 0,
    })
    .unwrap();
    assert!(ctx.should_inject(100));
    ctx.mark_injected(100);
    assert!(ctx.should_inject(100));
}

#[tokio::test]
async fn otel_channel_names_follow_registration_order() {
    use cordis_rs::core_services::{EventLogOptions, provide_otel};

    let ctx = Context::root("otel-order");
    let otel = provide_otel(&ctx).await.unwrap();
    let options = EventLogOptions {
        max_events: 3,
        batch_size: 2,
    };
    let _a = otel.event_channel("a", options.clone());
    let _b = otel.event_channel("b", options);
    // Registration order is the documented contract (swarm review R20-ID01).
    assert_eq!(otel.channel_names(), ["a", "b"]);
}

#[test]
fn otlp_sanitizes_attribute_keys_without_fail_open() {
    use cordis_rs::core_services::EventRecord;
    use cordis_rs::plugin_ports::otlp_payload;
    use std::collections::HashMap;

    let make = |key: &str, value: &str| EventRecord {
        name: "e".to_string(),
        attributes: HashMap::from([(key.to_string(), value.to_string())]),
        seq: 1,
    };

    // A control char in a key is stripped from the emitted field name
    // (swarm review R21-CTL04).
    let payload = otlp_payload(&[make("\nfoo", "bar")]).to_string();
    assert!(!payload.contains('\n'));
    assert!(payload.contains("foo"));

    // Sanitizing must not widen the allowlist: "too\nl" stays unauthorized.
    let payload = otlp_payload(&[make("too\nl", "secret-value")]).to_string();
    assert!(!payload.contains("secret-value"));
    assert!(payload.contains("[redacted]"));
}
