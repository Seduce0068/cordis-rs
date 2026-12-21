//! Session store, query, title, reference, projection, and checkpoint tests.

use crate::support::TempDirGuard;
use cordis_rs::Context;
use std::sync::Arc;

#[tokio::test]
async fn session_store_appends_and_projections_fold() {
    let ctx = Context::root("sessions-service");
    let (sessions, projections) = cordis_rs::core_services::provide_sessions(&ctx)
        .await
        .unwrap();

    let session = sessions
        .create(Some("s1".to_string()), Some("/tmp".to_string()))
        .unwrap();
    assert_eq!(session.id(), "s1");
    assert_eq!(session.cwd(), Some("/tmp"));
    assert!(sessions.get("s1").is_some());
    assert_eq!(sessions.list().len(), 1);

    let disposer = projections.register(
        "count",
        Arc::new(|state, event| {
            let mut count = state.as_u64().unwrap_or(0);
            if event.event_type == "tick" {
                count += 1;
            }
            serde_json::json!(count)
        }),
    );
    assert!(projections.has("count"));

    session.append("tick", serde_json::json!({}));
    session.append("other", serde_json::json!({}));
    session.append("tick", serde_json::json!({}));
    assert_eq!(session.seq(), 3);
    assert_eq!(
        projections.view("count", &session),
        Some(serde_json::json!(2))
    );

    let forked = sessions.fork(&session, 2, Some("s2".to_string())).unwrap();
    assert_eq!(forked.seq(), 2);
    assert_eq!(
        projections.view("count", &forked),
        Some(serde_json::json!(1))
    );

    disposer.dispose().await.unwrap();
    assert!(!projections.has("count"));
}

#[tokio::test]
async fn checkpoint_cursor_appends_only_new_events() {
    use cordis_rs::core_services::{CheckpointCursor, Session};

    let session = Session::new("session-cursor", None);
    let cursor = CheckpointCursor::new();

    session.append("first", serde_json::json!({}));
    assert_eq!(cursor.pending(&session).len(), 1);
    let first = cursor.pending(&session);
    cursor.commit(first.len());
    assert_eq!(cursor.written(), 1);
    assert!(cursor.pending(&session).is_empty());

    session.append("second", serde_json::json!({}));
    session.append("third", serde_json::json!({}));
    let pending = cursor.pending(&session);
    assert_eq!(pending.len(), 2);
    assert_eq!(pending[0].event_type, "second");
    cursor.commit(pending.len());
    assert_eq!(cursor.written(), 3);
    assert!(cursor.pending(&session).is_empty());

    // Re-checkpointing an unchanged session writes nothing.
    assert!(cursor.pending(&session).is_empty());
    assert_eq!(cursor.written(), 3);
}

#[tokio::test]
async fn checkpoint_cursor_survives_restart() {
    use cordis_rs::core_services::{CheckpointCursor, Session};

    let dir = TempDirGuard::new("cordis-cursor");
    let _ = std::fs::create_dir_all(&dir);
    let cursor_path = dir.join("cursor.json");

    let session = Session::new("restart-session", None);
    session.append("first", serde_json::json!({}));
    session.append("second", serde_json::json!({}));

    let cursor = CheckpointCursor::new();
    let pending = cursor.pending(&session);
    assert_eq!(pending.len(), 2);
    cursor.commit(pending.len());
    cursor.save(&cursor_path).unwrap();
    assert_eq!(cursor.written(), 2);

    // Simulate a restart: a fresh session log with two more events and a
    // cursor restored from disk.
    session.append("third", serde_json::json!({}));
    session.append("fourth", serde_json::json!({}));
    let resumed = CheckpointCursor::load(&cursor_path);
    assert_eq!(resumed.written(), 2);
    let pending = resumed.pending(&session);
    assert_eq!(pending.len(), 2);
    assert_eq!(pending[0].event_type, "third");
    assert_eq!(pending[1].event_type, "fourth");

    // A missing cursor file starts from zero.
    let fresh = CheckpointCursor::load(dir.join("missing.json"));
    assert_eq!(fresh.written(), 0);
    assert_eq!(fresh.pending(&session).len(), 4);

    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn checkpoint_cursor_save_is_atomic_and_overwrites_cleanly() {
    use cordis_rs::core_services::{CheckpointCursor, Session};

    let dir = TempDirGuard::new("cordis-cursor-atomic");
    let _ = std::fs::create_dir_all(&dir);
    let cursor_path = dir.join("cursor.json");

    let session = Session::new("atomic", None);
    let cursor = CheckpointCursor::new();

    // First save.
    session.append("a", serde_json::json!({}));
    cursor.commit(cursor.pending(&session).len());
    cursor.save(&cursor_path).unwrap();
    assert_eq!(CheckpointCursor::load(&cursor_path).written(), 1);

    // Second save overwrites the existing file without leaving a temp file.
    session.append("b", serde_json::json!({}));
    cursor.commit(cursor.pending(&session).len());
    cursor.save(&cursor_path).unwrap();
    assert_eq!(CheckpointCursor::load(&cursor_path).written(), 2);
    assert!(!cursor_path.with_extension("tmp").exists());

    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn session_query_indexes_traces_filters_and_searches() {
    use cordis_rs::core_services::{Session, provide_session_query};

    let ctx = Context::root("session-query");
    let engine = provide_session_query(&ctx).await.unwrap();

    let s1 = Session::new("s1", None);
    s1.append(
        "user/message",
        serde_json::json!({ "text": "Implement Rust port" }),
    );
    s1.append(
        "assistant/message",
        serde_json::json!({ "text": "Done, the rust port works" }),
    );
    let s2 = Session::new("s2", None);
    s2.append(
        "user/message",
        serde_json::json!({ "text": "Unrelated question" }),
    );

    engine.index(s1.clone());
    engine.index(s2);
    assert_eq!(engine.session_ids(), ["s1", "s2"]);

    let trace = engine.trace("s1");
    assert_eq!(trace.len(), 2);
    assert_eq!(trace[0].event_type, "user/message");

    let users = engine.filter("user/message");
    assert_eq!(users.len(), 2);

    let hits = engine.search("RUST PORT");
    assert_eq!(hits.len(), 2); // both s1 messages mention the rust port
    assert!(hits.iter().all(|hit| hit.session_id == "s1"));
    assert_eq!(hits[0].event_seq, 1);

    assert!(engine.search("").is_empty());
    assert!(engine.search("nothing").is_empty());
    assert!(engine.trace("missing").is_empty());
}

#[tokio::test]
async fn session_query_tool_searches_and_traces() {
    use cordis_rs::core_services::{Session, ToolExecContext, provide_tools};
    use cordis_rs::plugin_ports::mount_tool_session_query;

    let ctx = Context::root("session-query-tool");
    let (tools, _) = provide_tools(&ctx).await.unwrap();
    let engine = cordis_rs::core_services::provide_session_query(&ctx)
        .await
        .unwrap();
    let _mounted = mount_tool_session_query(&ctx, Default::default())
        .await
        .unwrap();

    let session = Session::new("qa-1", None);
    session.append(
        "user/message",
        serde_json::json!({ "text": "How to port plugins?" }),
    );
    session.append(
        "assistant/message",
        serde_json::json!({ "text": "Use the Cordis seams" }),
    );
    engine.index(session);

    let mut names = tools.names();
    names.sort();
    assert_eq!(names, ["session_search", "session_trace"]);

    let result = tools
        .invoke(
            "session_search",
            serde_json::json!({ "query": "port" }),
            ToolExecContext::agent("agent"),
        )
        .await
        .unwrap();
    assert_eq!(result.content["hits"].as_array().unwrap().len(), 1);

    let result = tools
        .invoke(
            "session_trace",
            serde_json::json!({ "session_id": "qa-1" }),
            ToolExecContext::agent("agent"),
        )
        .await
        .unwrap();
    assert_eq!(result.content["events"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn session_titles_keep_generated_and_fallback_titles() {
    use cordis_rs::core_services::{SessionTitles, provide_session_titles};

    let ctx = Context::root("session-titles");
    let titles: SessionTitles = provide_session_titles(&ctx).await.unwrap();

    let messages = vec!["How do I port plugins?".to_string()];
    titles.derive_from_messages("s1", &messages, 12);
    assert_eq!(titles.get("s1").as_deref(), Some("How do I por"));

    // An existing title is not overwritten by the fallback.
    titles.derive_from_messages("s1", &["Different question".to_string()], 20);
    assert_eq!(titles.get("s1").as_deref(), Some("How do I por"));

    // A generated title replaces it, using the first non-empty line.
    assert!(titles.set_generated("s1", "\n  Rust plugin port  \nextra", 30));
    assert_eq!(titles.get("s1").as_deref(), Some("Rust plugin port"));

    // Empty provider output is ignored.
    assert!(!titles.set_generated("s2", "  \n  ", 30));
    assert!(titles.get("s2").is_none());

    titles.set("s3", "  trimmed  ");
    assert_eq!(titles.get("s3").as_deref(), Some("trimmed"));
    assert_eq!(titles.list().len(), 2);
}

#[tokio::test]
async fn title_provider_frames_messages_and_parses_output() {
    use cordis_rs::core_services::{
        TitleProviderConfig, frame_messages, title_from_output, title_system_prompt,
    };

    let config = TitleProviderConfig::default();
    let prompt = title_system_prompt(&config, false);
    assert!(prompt.contains("about 6 words"));
    assert!(!prompt.contains("currentTitle"));
    let with_title = title_system_prompt(&config, true);
    assert!(with_title.contains("currentTitle"));

    let framed = frame_messages(&["hello".to_string(), "world".to_string()], None);
    assert!(framed.contains("\"hello\""));
    let updated = frame_messages(&["more".to_string()], Some("Old title"));
    assert!(updated.contains("\"Old title\""));

    assert_eq!(
        title_from_output("\n  **My Title**  \nextra").as_deref(),
        Some("My Title")
    );
    assert_eq!(
        title_from_output("plain title").as_deref(),
        Some("plain title")
    );
    assert!(title_from_output("   \n  ").is_none());
}

#[tokio::test]
async fn session_title_llm_port_generates_and_stores_title() {
    use cordis_rs::core_services::{
        LlmRequest, TitleProviderConfig, provide_llm, provide_session_titles,
    };
    use cordis_rs::plugin_ports::{SessionTitleLlm, mount_session_title_llm};

    let ctx = Context::root("title-llm-port");
    let llm = provide_llm(&ctx).await.unwrap();
    let titles = provide_session_titles(&ctx).await.unwrap();
    let config = TitleProviderConfig::default();
    mount_session_title_llm(&ctx, config.clone()).await.unwrap();

    let provider = cordis_rs::core_services::from_async_text(
        "titles",
        "titles-1",
        |_request: LlmRequest| async { Ok::<_, String>("**Ported Plugins**\nextra".to_string()) },
    );
    let _p = llm.register(provider);
    llm.set_default("titles");

    let generator = SessionTitleLlm::new(config);
    let messages = vec!["How do I port plugins?".to_string()];
    assert!(
        generator
            .generate(&llm, &titles, "s1", &messages)
            .await
            .unwrap()
    );
    assert_eq!(titles.get("s1").as_deref(), Some("Ported Plugins"));
    assert!(
        !generator
            .generate(&llm, &titles, "empty", &[])
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn session_reference_roundtrips_encoded_uris() {
    use cordis_rs::core_services::{
        SessionReference, decode_session_reference_uri, encode_session_reference_uri,
        format_session_reference_mention,
    };

    let uri = encode_session_reference_uri("session-123");
    assert!(uri.starts_with("dsh-session:"));
    assert_eq!(decode_session_reference_uri(&uri).unwrap(), "session-123");

    let mention = format_session_reference_mention(&SessionReference {
        session_id: "session-123".to_string(),
        label: "Prior work".to_string(),
    });
    assert!(mention.contains("Prior work"));
    assert!(mention.contains("dsh-session:"));

    assert!(decode_session_reference_uri("not-a-reference").is_err());
    assert!(decode_session_reference_uri("dsh-session:!!!").is_err());
}

#[tokio::test]
async fn file_reference_formats_and_detects_mentions() {
    use cordis_rs::core_services::{ReferenceKind, active_at_token, format_file_mention};

    assert_eq!(
        format_file_mention("src/main.rs", ReferenceKind::File, false).as_deref(),
        Some("@src/main.rs")
    );
    assert_eq!(
        format_file_mention("my docs", ReferenceKind::File, false).as_deref(),
        Some("@\"my docs\"")
    );
    assert_eq!(
        format_file_mention("src", ReferenceKind::Directory, false).as_deref(),
        Some("@src/")
    );
    assert!(format_file_mention("bad\"path", ReferenceKind::File, false).is_none());

    let token = active_at_token("look at @src/ma", 15).unwrap();
    assert_eq!(token.raw, "src/ma");
    assert!(!token.quoted);

    let quoted = active_at_token("use @\"my docs", 13).unwrap();
    assert_eq!(quoted.raw, "my docs");
    assert!(quoted.quoted);

    assert!(active_at_token("no mention", 2).is_none());
}

#[tokio::test]
async fn workspace_file_search_indexes_and_filters() {
    use cordis_rs::core_services::WorkspaceFileSearch;

    let dir = TempDirGuard::new("file-search");
    let _ = std::fs::create_dir_all(dir.join("src"));
    let _ = std::fs::create_dir_all(dir.join("node_modules"));
    std::fs::write(dir.join("src/main.rs"), "").unwrap();
    std::fs::write(dir.join("src/lib.rs"), "").unwrap();
    std::fs::write(dir.join("node_modules/ignored.js"), "").unwrap();

    let search = WorkspaceFileSearch::new(dir.to_path_buf(), Default::default()).unwrap();
    let all = search.search("");
    assert!(all.iter().any(|entry| entry.path == "src/main.rs"));
    assert!(!all.iter().any(|entry| entry.path.contains("node_modules")));

    let src = search.search("src/");
    assert_eq!(src.len(), 2);
    assert!(src.iter().all(|entry| !entry.is_directory));

    // Invalid config is rejected.
    let config = cordis_rs::core_services::FileSearchConfig {
        max_results: 0,
        ..Default::default()
    };
    assert!(WorkspaceFileSearch::new(dir.path(), config).is_err());

    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn session_store_rejects_duplicate_ids_and_invalid_forks() {
    use cordis_rs::Error;
    use cordis_rs::core_services::provide_sessions;

    let ctx = Context::root("session-validation");
    let (store, _) = provide_sessions(&ctx).await.unwrap();

    let first = store.create(Some("dup".to_string()), None).unwrap();
    assert!(matches!(
        store.create(Some("dup".to_string()), None),
        Err(Error::DuplicateSession(_))
    ));
    assert_eq!(store.list().len(), 1);
    assert_eq!(store.get("dup").unwrap().id(), first.id());

    first.append("a", serde_json::json!({}));
    first.append("b", serde_json::json!({}));
    first.append("c", serde_json::json!({}));

    // Boundary beyond the event count is rejected (local seq is 1-based).
    assert!(matches!(
        store.fork(&first, 99, Some("child-a".to_string())),
        Err(Error::InvalidBoundary { .. })
    ));
    // Zero boundary is invalid.
    assert!(matches!(
        store.fork(&first, 0, Some("child-b".to_string())),
        Err(Error::InvalidBoundary { .. })
    ));
    // An existing child id is rejected.
    assert!(matches!(
        store.fork(&first, 2, Some("dup".to_string())),
        Err(Error::DuplicateSession(_))
    ));

    // Inclusive boundary copies only the first two events.
    let forked = store.fork(&first, 2, Some("child-ok".to_string())).unwrap();
    assert_eq!(forked.seq(), 2);
    assert_eq!(forked.events().len(), 2);
}

#[tokio::test]
async fn checkpoint_try_load_fails_closed_on_corruption_and_tool_output_exposes_error() {
    use cordis_rs::core_services::{CheckpointCursor, ToolOutput};

    let dir = TempDirGuard::new("checkpoint-fc");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("cursor.json");

    // Missing file is a fresh start (Ok with zero).
    let cursor = CheckpointCursor::try_load(&path).unwrap();
    assert_eq!(cursor.written(), 0);

    // Malformed JSON is surfaced instead of silently reprocessing the log.
    std::fs::write(&path, "not json").unwrap();
    assert!(CheckpointCursor::try_load(&path).is_err());

    // `load` keeps legacy fallback behaviour.
    assert_eq!(CheckpointCursor::load(&path).written(), 0);

    // Structured tool errors are detectable by callers.
    let timeout = ToolOutput {
        content: serde_json::json!({ "code": "TOOL_TIMEOUT", "message": "timeout" }),
        rendered: vec!["timeout".to_string()],
    };
    assert!(timeout.is_error());
    assert!(!ToolOutput::text("ok").is_error());

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn session_append_is_atomic_under_concurrency() {
    use std::thread;

    let session = cordis_rs::core_services::Session::new("concurrent", None);
    let mut handles = Vec::new();
    for _ in 0..8 {
        let session = session.clone();
        handles.push(thread::spawn(move || {
            for _ in 0..50 {
                session.append("user/message", serde_json::json!({"text": "x"}));
            }
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }

    let events = session.events();
    assert_eq!(events.len(), 400);
    let seqs: Vec<u64> = events.iter().map(|event| event.seq).collect();
    let expected: Vec<u64> = (1..=400).collect();
    assert_eq!(seqs, expected, "seq order must match log order");
    assert_eq!(session.seq(), 400);
}

#[test]
fn projection_fold_can_reenter_registry_without_deadlock() {
    use std::sync::mpsc;
    use std::time::Duration;

    let registry = cordis_rs::core_services::SessionProjectionRegistry::default();
    let session = cordis_rs::core_services::Session::new("proj", None);
    session.append("user/message", serde_json::json!({"text": "x"}));

    // The fold re-enters the registry (has()) while view() is running. Before
    // the fix, view() held the read guard and this deadlocked.
    let registry_for_fold = registry.clone();
    registry.register(
        "reentrant",
        std::sync::Arc::new(move |value, _event| {
            let _ = registry_for_fold.has("reentrant");
            value
        }),
    );

    let (tx, rx) = mpsc::channel();
    let registry_for_thread = registry.clone();
    let session_for_thread = session.clone();
    std::thread::spawn(move || {
        let result = registry_for_thread.view("reentrant", &session_for_thread);
        tx.send(result).unwrap();
    });
    let result = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("view deadlocked while fold re-entered the registry");
    assert!(result.is_some());
}

#[test]
fn file_search_reports_index_truncation_and_io_errors() {
    use cordis_rs::core_services::{FileSearchConfig, WorkspaceFileSearch};

    let dir = TempDirGuard::new("cordis-fs-search");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for name in ["a", "b", "c", "d"] {
        std::fs::write(dir.join(name), "").unwrap();
    }

    let config = FileSearchConfig {
        max_entries: 2,
        ..Default::default()
    };
    let search = WorkspaceFileSearch::new(dir.path(), config).unwrap();
    assert!(
        search.status().truncated,
        "small max_entries must mark truncation"
    );
    assert!(search.status().io_errors.is_empty());

    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn projection_registry_same_key_replacement_is_generation_fenced() {
    use cordis_rs::core_services::SessionProjectionRegistry;
    use std::sync::Arc;

    let registry = SessionProjectionRegistry::default();
    let session = cordis_rs::core_services::Session::new("proj-dup", None);
    session.append("n", serde_json::json!(1));

    let first = registry.register(
        "count",
        Arc::new(|mut value, _event| {
            value["first"] = serde_json::json!(true);
            value
        }),
    );
    // Last registration wins: view() must use the second fold.
    let second = registry.register(
        "count",
        Arc::new(|mut value, _event| {
            value["second"] = serde_json::json!(true);
            value
        }),
    );
    let view = registry.view("count", &session).unwrap();
    assert_eq!(view["second"], true);
    assert_eq!(view["first"], serde_json::Value::Null);

    // Disposing the first registration must not remove the second one.
    first.dispose().await.unwrap();
    assert!(registry.has("count"));
    let view = registry.view("count", &session).unwrap();
    assert_eq!(view["second"], true);

    // Disposing the current registration removes the key.
    second.dispose().await.unwrap();
    assert!(!registry.has("count"));
}

#[test]
fn session_reference_bounds_input_and_escapes_mention() {
    use cordis_rs::core_services::{
        MAX_REFERENCE_PAYLOAD_LEN, SessionReference, decode_session_reference_uri,
        encode_session_reference_uri, format_session_reference_mention,
    };

    // Round-trip still works.
    let uri = encode_session_reference_uri("session-1");
    assert_eq!(decode_session_reference_uri(&uri).unwrap(), "session-1");

    // Oversized payload is rejected before allocation, and the error does not
    // echo the untrusted URI (R3-IV10).
    let huge = format!("dsh-session:{}", "A".repeat(MAX_REFERENCE_PAYLOAD_LEN + 1));
    let error = decode_session_reference_uri(&huge).unwrap_err().to_string();
    assert!(error.contains("length"));
    assert!(
        !error.contains('A'),
        "URI must not appear in error: {error}"
    );

    // All markdown-significant characters in the label are escaped.
    let mention = format_session_reference_mention(&SessionReference {
        session_id: "s".to_string(),
        label: "a[b]c)\nd".to_string(),
    });
    assert!(mention.contains("a\\[b\\]c\\)"));
    assert!(mention.contains("\\\n"), "newline must be escaped");
    assert!(mention.starts_with("@[") && mention.contains("](dsh-session:"));
}

#[test]
fn session_title_fallback_does_not_overwrite_existing_title() {
    use cordis_rs::core_services::SessionTitles;

    let titles = SessionTitles::new();
    assert!(titles.set_generated("s1", "LLM generated", 40));
    titles.derive_from_messages("s1", &["fallback first message".to_string()], 40);
    assert_eq!(titles.get("s1").as_deref(), Some("LLM generated"));

    // No title yet: the deterministic fallback still works.
    titles.derive_from_messages("s2", &["fallback title".to_string()], 40);
    assert_eq!(titles.get("s2").as_deref(), Some("fallback title"));
}

#[test]
fn session_query_index_is_a_snapshot_with_refresh_and_remove() {
    use cordis_rs::core_services::{Session, SessionQueryEngine};

    let engine = SessionQueryEngine::new();
    let session = Session::new("sq1", None);
    session.append("user/message", serde_json::json!({"text": "first"}));
    engine.index(session.clone());
    assert_eq!(engine.trace("sq1").len(), 1);

    // Session clones share their inner state, so an append on the original
    // is visible through the index (live reference, not a deep copy).
    session.append("user/message", serde_json::json!({"text": "second"}));
    assert_eq!(engine.trace("sq1").len(), 2);

    // refresh re-indexes explicitly; remove drops the entry entirely.
    engine.refresh(session.clone());
    assert_eq!(engine.trace("sq1").len(), 2);
    assert!(engine.remove("sq1"));
    assert!(engine.trace("sq1").is_empty());
    assert!(!engine.remove("sq1"));
}

#[test]
fn turn_outline_compares_large_turn_numbers_without_i64_wrap() {
    use cordis_rs::core_services::LoggedSessionEvent as SessionEvent;
    use cordis_rs::plugin_ports::fold;

    let big = i64::MAX as u64 + 10;
    let mut state = serde_json::json!({ "turns": [], "draft": "" });
    for turn in [big - 1, big, big + 1] {
        let event = SessionEvent {
            seq: turn,
            event_type: "turn/start".to_string(),
            data: serde_json::json!({ "turn": turn }),
        };
        state = fold(state, &event);
    }
    let turns = state["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 3, "ascending large turns must all be recorded");
    assert_eq!(turns[2]["turn"].as_u64(), Some(big + 1));

    // A stale turn must be ignored rather than wrapped into a large positive.
    let stale = SessionEvent {
        seq: 0,
        event_type: "turn/start".to_string(),
        data: serde_json::json!({ "turn": big - 2 }),
    };
    let next = fold(state, &stale);
    assert_eq!(next["turns"].as_array().unwrap().len(), 3);
}

#[test]
fn utf8_boundary_helpers_do_not_panic_on_multibyte_input() {
    use cordis_rs::core_services::{active_at_token, has_utc_offset};

    // A trailing offset slice must land on a char boundary.
    assert!(!has_utc_offset("あいうえおX"));
    assert!(has_utc_offset("2026-11-22T10:00:00+09:00"));

    // A cursor column must be converted to a valid byte offset.
    let line = "あいうえお @file";
    let token = active_at_token(line, 11);
    assert!(token.is_some(), "line: {line}");
    assert_eq!(token.unwrap().raw, "file");
}

#[test]
fn session_store_auto_ids_are_consecutive() {
    use cordis_rs::core_services::SessionStore;

    let store = SessionStore::default();
    let a = store.create(None, None).unwrap();
    let b = store.create(None, None).unwrap();
    let c = store.create(None, None).unwrap();

    let suffix = |id: &str| id.strip_prefix("session-").unwrap().parse::<u64>().unwrap();
    assert_eq!(suffix(b.id()), suffix(a.id()) + 1);
    assert_eq!(suffix(c.id()), suffix(b.id()) + 1);
}

#[test]
fn observe_all_observer_can_reenter_session_store() {
    use cordis_rs::core_services::SessionStore;
    use std::sync::Arc;
    use std::time::Duration;

    let store = SessionStore::default();
    let session = store
        .create(Some("observer-reentry".to_string()), None)
        .unwrap();

    let store_for_observer = store.clone();
    store.observe_all(Arc::new(move |_id, _event| {
        // Re-enter the store from inside an observer; this used to deadlock
        // while observe_all held the store write guard (swarm review R11-LC04).
        let _ = store_for_observer.get("observer-reentry");
    }));

    let (tx, rx) = std::sync::mpsc::channel();
    let session_for_thread = session.clone();
    std::thread::spawn(move || {
        session_for_thread.append("e", serde_json::json!({}));
        let _ = tx.send(());
    });
    rx.recv_timeout(Duration::from_secs(3))
        .expect("append deadlocked after observe_all");
}

#[test]
fn session_log_default_max_bytes_is_public() {
    use cordis_rs::plugin_ports::DEFAULT_MAX_BYTES;
    assert_eq!(DEFAULT_MAX_BYTES, 8 * 1024 * 1024);
}

#[test]
fn session_stats_counters_saturate_at_u64_max() {
    use cordis_rs::plugin_ports::session_stats_fold;
    use cordis_rs::services::sessions::SessionEvent;

    let state = serde_json::json!({
        "steps": u64::MAX,
        "turns": u64::MAX,
    });
    let event = SessionEvent {
        seq: 1,
        event_type: "step/end".to_string(),
        data: serde_json::json!({ "turn": 1 }),
    };
    // A corrupt external state must not panic (debug) or wrap to zero
    // (release) (swarm review R12-IV02).
    let next = session_stats_fold(state, &event);
    assert_eq!(next["steps"], serde_json::json!(u64::MAX));
    assert_eq!(next["turns"], serde_json::json!(u64::MAX));
}

#[tokio::test]
async fn first_prompt_title_empty_messages_returns_false() {
    use cordis_rs::core_services::{LlmService, SessionTitles};
    use cordis_rs::plugin_ports::{FirstPromptTitleConfig, SessionTitleFirstPromptLlm};

    let generator = SessionTitleFirstPromptLlm::new(FirstPromptTitleConfig {
        provider: "deepseek".to_string(),
        model: "deepseek-chat".to_string(),
        ..Default::default()
    });
    let llm = LlmService::default();
    let titles = SessionTitles::default();

    // No LLM call is needed for the empty-input early return (swarm review
    // R13-ST03).
    assert!(
        !generator
            .generate(&llm, &titles, "session-1", &[])
            .await
            .unwrap()
    );
}

#[test]
fn file_mention_quoted_directory_omits_trailing_quote() {
    use cordis_rs::core_services::{ReferenceKind, format_file_mention};

    assert_eq!(
        format_file_mention("my docs", ReferenceKind::Directory, true),
        Some("@\"my docs/".to_string())
    );
    assert_eq!(
        format_file_mention("my docs", ReferenceKind::File, true),
        Some("@\"my docs\"".to_string())
    );
}

#[test]
fn append_with_seq_does_not_notify_observers() {
    use cordis_rs::core_services::Session;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let session = Session::new("observer-replay", None);
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    session.observe(Arc::new(move |_id, _event| {
        counter.fetch_add(1, Ordering::SeqCst);
    }));

    // Normal append notifies.
    session.append("normal", serde_json::json!({}));
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Restore replay must not notify (otherwise JSONL would double-write).
    assert!(session.append_with_seq(2, "replayed", serde_json::json!({})));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn session_titles_zero_max_chars_is_treated_as_one() {
    use cordis_rs::core_services::SessionTitles;

    let titles = SessionTitles::default();
    assert!(titles.set_generated("s1", "hello world", 0));
    let stored: Vec<_> = titles
        .list()
        .into_iter()
        .filter(|(id, _)| id == "s1")
        .collect();
    assert_eq!(stored[0].1, "h");

    titles.derive_from_messages("s2", &["fallback title".to_string()], 0);
    let stored: Vec<_> = titles
        .list()
        .into_iter()
        .filter(|(id, _)| id == "s2")
        .collect();
    assert_eq!(stored[0].1, "f");
}

#[test]
fn attachment_zero_max_bytes_allows_only_empty_file() {
    use cordis_rs::plugin_ports::{AttachmentErrorCode, decode_canonical_base64_limited};

    let empty =
        decode_canonical_base64_limited("", false, AttachmentErrorCode::InvalidFileBase64, 0)
            .unwrap();
    assert!(empty.is_empty());

    assert!(
        decode_canonical_base64_limited("", true, AttachmentErrorCode::InvalidImageBase64, 0)
            .is_err()
    );
    assert!(
        decode_canonical_base64_limited("eA==", false, AttachmentErrorCode::InvalidFileBase64, 0)
            .is_err()
    );
}

#[test]
fn has_utc_offset_handles_multibyte_chars_without_panic() {
    use cordis_rs::core_services::has_utc_offset;

    // A multibyte character inside the trailing six bytes used to make the
    // byte slices offset[1..3] / offset[4..6] land off a char boundary.
    assert!(!has_utc_offset("X+あ:00"));
    assert!(!has_utc_offset("あ+12:あ0"));
    // Normal offsets still work.
    assert!(has_utc_offset("2026-11-24T00:00:00+09:00"));
    assert!(has_utc_offset("2026-11-24T00:00:00Z"));
    assert!(!has_utc_offset("2026-11-24T00:00:00"));
}

#[test]
fn title_from_output_handles_all_emphasis_widths() {
    use cordis_rs::core_services::title_from_output;

    assert_eq!(title_from_output("*T*").as_deref(), Some("T"));
    assert_eq!(title_from_output("**T**").as_deref(), Some("T"));
    assert_eq!(title_from_output("***T***").as_deref(), Some("T"));
    // Nested emphasis is kept verbatim rather than partially stripped.
    assert_eq!(title_from_output("**a*b**").as_deref(), Some("**a*b**"));
}

#[tokio::test]
async fn session_query_search_does_not_normalize_accents() {
    use cordis_rs::core_services::{Session, provide_session_query};

    let ctx = Context::root("session-query-accents");
    let engine = provide_session_query(&ctx).await.unwrap();
    let session = Session::new("sq", None);
    session.append("user/message", serde_json::json!({ "text": "café" }));
    engine.index(session);

    assert_eq!(engine.search("CAFÉ").len(), 1);
    assert!(engine.search("cafe").is_empty());
}
