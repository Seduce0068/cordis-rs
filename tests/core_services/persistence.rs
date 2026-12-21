//! JSONL session persistence, recovery, and poison-state tests.

use crate::support::TempDirGuard;
use cordis_rs::Context;

#[tokio::test]
async fn jsonl_persistence_appends_reads_and_restores() {
    use cordis_rs::plugin_ports::{
        JsonlPersistence, PersistenceError, mount_session_persistence_jsonl,
    };

    let dir = TempDirGuard::new("cordis-jsonl");
    let _ = std::fs::remove_dir_all(&dir);

    let ctx = Context::root("jsonl-persistence");
    let store = mount_session_persistence_jsonl(&ctx, &dir).await.unwrap();

    let handle = store.create("session-1").unwrap();
    assert_eq!(handle.id(), "session-1");
    assert!(matches!(
        store.create("session-1"),
        Err(PersistenceError::AlreadyExists(_))
    ));

    handle
        .append(&cordis_rs::core_services::LoggedSessionEvent {
            seq: 1,
            event_type: "user/message".to_string(),
            data: serde_json::json!({ "text": "hello" }),
        })
        .unwrap();
    handle
        .append(&cordis_rs::core_services::LoggedSessionEvent {
            seq: 2,
            event_type: "assistant/message".to_string(),
            data: serde_json::json!({ "text": "hi" }),
        })
        .unwrap();

    let events = handle.read().unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].event_type, "user/message");
    assert_eq!(events[1].data["text"], "hi");

    let restored = store
        .restore("session-1", Some("/tmp".to_string()))
        .unwrap();
    assert_eq!(restored.id(), "session-1");
    assert_eq!(restored.seq(), 2);
    assert_eq!(restored.cwd(), Some("/tmp"));

    // reopen from disk after dropping the in-memory handle
    store.close("session-1");
    let reopened = store.open("session-1").unwrap();
    assert_eq!(reopened.read().unwrap().len(), 2);
    assert!(matches!(
        store.open("missing"),
        Err(PersistenceError::NotFound(_))
    ));

    let _ = JsonlPersistence::new(&dir);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn jsonl_persistence_rejects_path_traversal_session_ids() {
    use cordis_rs::plugin_ports::{JsonlPersistence, PersistenceError};

    let root = TempDirGuard::new("cordis-traversal");
    let store = JsonlPersistence::new(root.path());

    // Existing-style ids still work.
    store.create("session-1").unwrap();
    assert!(store.open("session-1").is_ok());

    // Traversal / separator / hidden / unicode ids are rejected before any file
    // is created, and no file escapes the configured root.
    for id in ["../evil", "a/b", "", ".hidden", "あ", "with space"] {
        assert!(
            matches!(store.create(id), Err(PersistenceError::InvalidId(_))),
            "{id}"
        );
        assert!(
            matches!(store.open(id), Err(PersistenceError::InvalidId(_))),
            "{id}"
        );
    }
    assert!(!root.parent().unwrap().join("evil.jsonl").exists());
}

#[test]
fn jsonl_recovery_stops_at_torn_write_and_reports_line() {
    use cordis_rs::plugin_ports::{JsonlPersistence, PersistenceError};
    use std::io::Write;

    let root = TempDirGuard::new("cordis-recovery");
    let store = JsonlPersistence::new(root.path());
    let handle = store.create("recover").unwrap();

    // Complete log: no truncation reported, existing read() still works.
    let session = cordis_rs::core_services::Session::new("recover", None);
    let event = session.append("user/message", serde_json::json!({"text": "hello"}));
    handle.append(&event).unwrap();
    let report = handle.read_recovered().unwrap();
    assert_eq!(report.events.len(), 1);
    assert_eq!(report.truncated_at_line, None);
    assert!(handle.read().is_ok());

    // Append a torn (incomplete JSON) final line, then verify recovery stops
    // there and reports the line while the strict read() still fails closed.
    {
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(handle.path())
            .unwrap();
        writeln!(file, "{{\"seq\":2,\"type\":\"user/mess").unwrap();
    }
    let recovered = handle.read_recovered().unwrap();
    assert_eq!(recovered.events.len(), 1);
    assert_eq!(recovered.truncated_at_line, Some(2));
    assert!(matches!(
        handle.read(),
        Err(PersistenceError::Corrupt { .. })
    ));
}

#[test]
fn jsonl_rejects_invalid_seq_and_type_instead_of_sentinels() {
    use cordis_rs::plugin_ports::{JsonlPersistence, PersistenceError};
    use std::io::Write;

    let root = TempDirGuard::new("cordis-schema");
    let store = JsonlPersistence::new(root.path());
    let session = cordis_rs::core_services::Session::new("schema", None);
    let good = session.append("user/message", serde_json::json!({"text": "ok"}));

    // First line is valid; second line has a string seq and no type.
    let handle = store.create("schema").unwrap();
    handle.append(&good).unwrap();
    {
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(handle.path())
            .unwrap();
        writeln!(file, "{{\"seq\":\"bad\",\"data\":{{}}}}").unwrap();
    }

    // Strict read fails closed with a line-numbered Corrupt error.
    assert!(matches!(
        handle.read(),
        Err(PersistenceError::Corrupt { .. })
    ));

    // Recovery stops at the malformed line and reports the truncation.
    let recovered = handle.read_recovered().unwrap();
    assert_eq!(recovered.events.len(), 1);
    assert_eq!(recovered.truncated_at_line, Some(2));
}

#[test]
fn jsonl_persistence_lists_sessions_from_disk_after_restart() {
    use cordis_rs::plugin_ports::JsonlPersistence;
    use std::fs;

    let root = TempDirGuard::new("cordis-list");
    let _ = fs::remove_dir_all(&root);

    // First instance creates a session and writes its file.
    let store = JsonlPersistence::new(&root);
    store.create("alpha").unwrap();
    assert_eq!(store.list(), vec!["alpha".to_string()]);

    // A fresh instance (empty in-memory handles) still sees the disk session.
    let restarted = JsonlPersistence::new(&root);
    assert_eq!(restarted.list(), vec!["alpha".to_string()]);

    // Invalid filenames are filtered out.
    fs::write(root.join("weird.name.jsonl"), "{}").unwrap();
    fs::write(root.join(".hidden.jsonl"), "{}").unwrap();
    fs::write(root.join("stray.tmp"), "{}").unwrap();
    assert_eq!(restarted.list(), vec!["alpha".to_string()]);

    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn jsonl_restore_preserves_persisted_seq_and_rejects_nonmonotonic() {
    use cordis_rs::plugin_ports::{JsonlPersistence, PersistenceError};
    use std::io::Write;

    let root = TempDirGuard::new("cordis-restore-seq");
    let _ = std::fs::remove_dir_all(&root);
    let store = JsonlPersistence::new(&root);
    let handle = store.create("seq").unwrap();

    // Write three events with explicit seq values, including a gap (1, 3, 5).
    {
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(handle.path())
            .unwrap();
        writeln!(file, "{{\"seq\":1,\"type\":\"a\",\"data\":{{}}}}").unwrap();
        writeln!(file, "{{\"seq\":3,\"type\":\"b\",\"data\":{{}}}}").unwrap();
        writeln!(file, "{{\"seq\":5,\"type\":\"c\",\"data\":{{}}}}").unwrap();
    }
    let restored = store.restore("seq", None).unwrap();
    assert_eq!(restored.seq(), 5);
    assert_eq!(restored.events()[1].seq, 3);
    assert_eq!(restored.append("d", serde_json::json!({})).seq, 6);

    // A non-monotonic log fails closed on restore.
    std::fs::write(
        handle.path(),
        "{\"seq\":2,\"type\":\"a\",\"data\":{}}\n{\"seq\":1,\"type\":\"b\",\"data\":{}}\n",
    )
    .unwrap();
    let restarted = JsonlPersistence::new(&root);
    assert!(matches!(
        restarted.restore("seq", None),
        Err(PersistenceError::Corrupt { .. })
    ));

    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn jsonl_restore_strict_mode_rejects_seq_gaps() {
    use cordis_rs::plugin_ports::JsonlPersistence;
    use std::io::Write;

    let root = TempDirGuard::new("cordis-restore-strict");
    let _ = std::fs::remove_dir_all(&root);
    let store = JsonlPersistence::new(&root);
    let handle = store.create("seq").unwrap();

    {
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(handle.path())
            .unwrap();
        writeln!(file, "{{\"seq\":1,\"type\":\"a\",\"data\":{{}}}}").unwrap();
        writeln!(file, "{{\"seq\":3,\"type\":\"b\",\"data\":{{}}}}").unwrap();
    }

    // Default restore tolerates the gap; strict mode rejects it (R10-TX03).
    assert!(store.restore("seq", None).is_ok());
    assert!(store.restore_with("seq", None, true).is_err());

    // A contiguous log passes both modes.
    std::fs::write(
        handle.path(),
        "{\"seq\":1,\"type\":\"a\",\"data\":{}}\n{\"seq\":2,\"type\":\"b\",\"data\":{}}\n",
    )
    .unwrap();
    assert!(store.restore_with("seq", None, true).is_ok());
}

#[tokio::test]
async fn jsonl_append_poison_prevents_duplicate_seq_after_failed_flush() {
    use cordis_rs::plugin_ports::mount_session_persistence_jsonl;

    let dir = TempDirGuard::new("cordis-jsonl-poison");
    let _ = std::fs::remove_dir_all(&dir);
    let ctx = Context::root("jsonl-poison");
    let store = mount_session_persistence_jsonl(&ctx, &dir).await.unwrap();
    let handle = store.create("poison-session").unwrap();
    let clone = handle.clone();

    // Replace the log file with a directory so open() fails (create(true)
    // cannot open a directory as a file), which poisons the handle
    // (swarm review R14-RB05).
    std::fs::remove_file(handle.path()).unwrap();
    std::fs::create_dir(handle.path()).unwrap();
    let event = cordis_rs::core_services::LoggedSessionEvent {
        seq: 1,
        event_type: "user/message".to_string(),
        data: serde_json::json!({ "text": "hello" }),
    };
    assert!(handle.append(&event).is_err());

    // Remove the blocking directory; the poison flag must still reject a retry
    // through either handle.
    std::fs::remove_dir(handle.path()).unwrap();
    let err = clone.append(&event).unwrap_err();
    let message = err.to_string();
    assert!(message.contains("poisoned"), "{message}");
    // The shared poison helper yields the same Category-tagged error as
    // read/read_recovered (swarm review R16-RA01).
    assert!(message.contains("persistence"), "{message}");
}

#[tokio::test]
async fn jsonl_poison_blocks_reads_and_restore() {
    use cordis_rs::plugin_ports::{PersistenceError, mount_session_persistence_jsonl};

    let dir = TempDirGuard::new("cordis-jsonl-poison-read");
    let _ = std::fs::remove_dir_all(&dir);
    let ctx = Context::root("jsonl-poison-read");
    let store = mount_session_persistence_jsonl(&ctx, &dir).await.unwrap();
    let handle = store.create("poison-read").unwrap();

    // Force an append failure via a blocking directory at the log path.
    std::fs::remove_file(handle.path()).unwrap();
    std::fs::create_dir(handle.path()).unwrap();
    let event = cordis_rs::core_services::LoggedSessionEvent {
        seq: 1,
        event_type: "user/message".to_string(),
        data: serde_json::json!({"text": "x"}),
    };
    assert!(handle.append(&event).is_err());

    // All read paths must refuse to serve the possibly partial log (swarm
    // review R15-AS04).
    assert!(matches!(
        handle.read(),
        Err(PersistenceError::Corrupt { .. })
    ));
    assert!(matches!(
        handle.read_recovered(),
        Err(PersistenceError::Corrupt { .. })
    ));
    assert!(matches!(
        store.restore("poison-read", None),
        Err(PersistenceError::Corrupt { .. })
    ));

    let _ = std::fs::remove_dir_all(&dir);
}
