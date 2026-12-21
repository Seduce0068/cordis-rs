//! Filesystem, shell/tool execution, and small helper contract tests for official plugin ports.

use crate::support::TempDirGuard;
use cordis_rs::Context;

#[tokio::test]
async fn fs_observation_policy_prevents_unobserved_edits() {
    use cordis_rs::plugin_ports::{
        FsObservationPolicy, Observation, PolicyError, WriteIntent, provide_fs_observation_policy,
    };

    let ctx = Context::root("fs-observation");
    let policy: FsObservationPolicy = provide_fs_observation_policy(&ctx).await.unwrap();

    // No observation -> both intents rejected.
    assert!(matches!(
        policy.edit_intent("agent-1", "/tmp/a.txt"),
        Err(PolicyError::NotObserved)
    ));
    assert!(matches!(
        policy.write_intent("agent-1", "/tmp/a.txt"),
        Err(PolicyError::NotObserved)
    ));

    // Absent observation -> create intent, edit denied.
    policy.observe("agent-1", "/tmp/a.txt", Observation::Absent);
    assert_eq!(
        policy.write_intent("agent-1", "/tmp/a.txt").unwrap(),
        WriteIntent::CreateIfAbsent
    );
    assert!(matches!(
        policy.edit_intent("agent-1", "/tmp/a.txt"),
        Err(PolicyError::NotFound)
    ));

    // Present observation -> versioned replace and edit version.
    policy.observe("agent-1", "/tmp/a.txt", Observation::Present { version: 7 });
    assert_eq!(
        policy.write_intent("agent-1", "/tmp/a.txt").unwrap(),
        WriteIntent::ReplaceIfVersion { version: 7 }
    );
    assert_eq!(policy.edit_intent("agent-1", "/tmp/a.txt").unwrap(), 7);

    // Owner isolation and clear.
    assert!(matches!(
        policy.edit_intent("agent-2", "/tmp/a.txt"),
        Err(PolicyError::NotObserved)
    ));
    policy.clear();
    assert!(matches!(
        policy.edit_intent("agent-1", "/tmp/a.txt"),
        Err(PolicyError::NotObserved)
    ));
}

#[tokio::test]
async fn tool_session_list_registers_paginated_read_tools() {
    use cordis_rs::core_services::{
        ToolError, ToolExecContext, provide_session_query, provide_sessions, provide_tools,
        provide_workspace,
    };
    use cordis_rs::plugin_ports::{mount_tool_session_list, resolve_page};

    assert_eq!(resolve_page(None, None).unwrap().limit, 20);
    assert!(matches!(
        resolve_page(Some(0), None),
        Err(ToolError::InvalidArgs(_))
    ));
    assert!(matches!(
        resolve_page(Some(101), None),
        Err(ToolError::InvalidArgs(_))
    ));

    let ctx = Context::root("tool-session-list");
    let (tools, _) = provide_tools(&ctx).await.unwrap();
    provide_sessions(&ctx).await.unwrap();
    provide_session_query(&ctx).await.unwrap();
    provide_workspace(&ctx).await.unwrap();
    mount_tool_session_list(&ctx).await.unwrap();

    let mut names = tools.names();
    names.sort();
    assert_eq!(names, ["list_session", "list_workspace"]);

    let workspaces = tools
        .invoke(
            "list_workspace",
            serde_json::json!({ "limit": 1, "offset": 0 }),
            ToolExecContext::agent("a"),
        )
        .await
        .unwrap();
    assert_eq!(workspaces.content["limit"], 1);

    let sessions = tools
        .invoke(
            "list_session",
            serde_json::json!({ "limit": 5 }),
            ToolExecContext::agent("a"),
        )
        .await
        .unwrap();
    assert_eq!(sessions.content["limit"], 5);
    let _ = sessions;
}

#[tokio::test]
async fn tool_str_replace_editor_handles_four_commands() {
    use cordis_rs::core_services::{ToolExecContext, provide_fs, provide_tools};
    use cordis_rs::plugin_ports::mount_tool_str_replace_editor;

    let ctx = Context::root("str-replace-editor");
    let (tools, _) = provide_tools(&ctx).await.unwrap();
    provide_fs(&ctx).await.unwrap();
    mount_tool_str_replace_editor(&ctx).await.unwrap();
    assert!(tools.names().contains(&"str_replace_editor".to_string()));

    let dir = TempDirGuard::new("str-replace");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("sample.txt");
    let _ = std::fs::remove_file(&path);
    let path_str = path.to_string_lossy().to_string();
    let exec = || ToolExecContext::agent("a");

    let created = tools
        .invoke(
            "str_replace_editor",
            serde_json::json!({ "command": "create", "path": path_str, "file_text": "alpha\nbeta\ngamma" }),
            exec(),
        )
        .await
        .unwrap();
    assert!(created.rendered[0].contains("Created"));
    assert!(
        tools
            .invoke(
                "str_replace_editor",
                serde_json::json!({ "command": "create", "path": path_str, "file_text": "dup" }),
                exec(),
            )
            .await
            .is_err()
    );

    let viewed = tools
        .invoke(
            "str_replace_editor",
            serde_json::json!({ "command": "view", "path": path_str, "view_range": [2, 3] }),
            exec(),
        )
        .await
        .unwrap();
    assert!(viewed.rendered[0].contains("beta"));
    assert!(!viewed.rendered[0].contains("alpha"));

    let replaced = tools
        .invoke(
            "str_replace_editor",
            serde_json::json!({ "command": "str_replace", "path": path_str, "old_str": "beta", "new_str": "BETA" }),
            exec(),
        )
        .await
        .unwrap();
    assert!(replaced.rendered[0].contains("Updated"));
    assert!(tools
        .invoke(
            "str_replace_editor",
            serde_json::json!({ "command": "str_replace", "path": path_str, "old_str": "missing", "new_str": "x" }),
            exec(),
        )
        .await
        .is_err());

    let inserted = tools
        .invoke(
            "str_replace_editor",
            serde_json::json!({ "command": "insert", "path": path_str, "insert_line": 1, "new_str": "inserted" }),
            exec(),
        )
        .await
        .unwrap();
    assert!(inserted.rendered[0].contains("Inserted"));
    assert!(std::fs::read_to_string(&path).unwrap().contains("inserted"));

    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn tool_jobs_registers_three_tools_and_kill_two_branches() {
    use cordis_rs::core_services::{JobStatus, ToolExecContext, provide_jobs, provide_tools};
    use cordis_rs::plugin_ports::mount_tool_jobs;

    let ctx = Context::root("tool-jobs-port");
    let (tools, _) = provide_tools(&ctx).await.unwrap();
    let jobs = provide_jobs(&ctx).await.unwrap();
    mount_tool_jobs(&ctx).await.unwrap();

    let mut names = tools.names();
    names.sort();
    assert_eq!(names, ["job_kill", "job_list", "job_output"]);

    let exec = || ToolExecContext::agent("a");
    let handle = jobs.start(Some("a".to_string())).unwrap();
    let id = handle.id();
    handle.append("first output");

    let list = tools
        .invoke("job_list", serde_json::json!({ "session_id": "a" }), exec())
        .await
        .unwrap();
    assert_eq!(list.content["jobs"].as_array().unwrap().len(), 1);

    let output = tools
        .invoke(
            "job_output",
            serde_json::json!({ "job_id": id, "session_id": "a" }),
            exec(),
        )
        .await
        .unwrap();
    assert_eq!(output.content["job"]["status"], "Running");
    assert!(output.rendered[1].contains("first output"));

    let killed = tools
        .invoke(
            "job_kill",
            serde_json::json!({ "job_id": id, "session_id": "a" }),
            exec(),
        )
        .await
        .unwrap();
    assert_eq!(killed.rendered[0], "cancellation-requested");
    assert_eq!(handle.status(), JobStatus::Killed);

    let again = tools
        .invoke(
            "job_kill",
            serde_json::json!({ "job_id": id, "session_id": "a" }),
            exec(),
        )
        .await
        .unwrap();
    assert_eq!(again.rendered[0], "already-finished");

    let empty = tools
        .invoke(
            "job_list",
            serde_json::json!({ "session_id": "other" }),
            exec(),
        )
        .await
        .unwrap();
    assert_eq!(empty.rendered[0], "(no background jobs)");
}

#[tokio::test]
async fn fs_patch_parses_and_applies_codex_style_patch() {
    use cordis_rs::plugin_ports::{ApplyHunksResult, PatchOperation, apply_hunks, parse_patch};

    let patch =
        "*** Begin Patch\n*** Update File: hello.txt\n@@ greeting\n-hello\n+hi\n*** End Patch";
    let ops = parse_patch(patch).unwrap();
    assert_eq!(ops.len(), 1);
    let PatchOperation::Update { path, hunks, .. } = &ops[0] else {
        panic!("expected update");
    };
    assert_eq!(path, "hello.txt");
    assert_eq!(hunks.len(), 1);
    assert_eq!(hunks[0].context.as_deref(), Some("greeting"));
    assert_eq!(hunks[0].old_lines, vec!["hello"]);
    assert_eq!(hunks[0].new_lines, vec!["hi"]);

    let result = apply_hunks("greeting\nhello\n", hunks);
    assert_eq!(
        result,
        ApplyHunksResult::Ok {
            after: "greeting\nhi\n".to_string()
        }
    );

    // Add + delete + heredoc wrapper.
    let wrapped = "<<EOF\n*** Begin Patch\n*** Add File: new.txt\n+one\n+two\n*** Delete File: old.txt\n*** End Patch\nEOF";
    let ops = parse_patch(wrapped).unwrap();
    assert_eq!(ops.len(), 2);
    let PatchOperation::Add { content, .. } = &ops[0] else {
        panic!("expected add");
    };
    assert_eq!(content, "one\ntwo\n");
    assert!(matches!(ops[1], PatchOperation::Delete { .. }));

    // Malformed patch reports the original line number.
    let error = parse_patch("not a patch\n*** End Patch").unwrap_err();
    assert_eq!(error.line_number, 1);

    // Unmatched hunk returns a structured failure (not a panic).
    let failure = apply_hunks("other\ntext\n", hunks);
    match failure {
        ApplyHunksResult::Failure { failure } => {
            assert_eq!(failure.stage, "context");
            assert_eq!(failure.pattern, vec!["greeting"]);
        }
        _ => panic!("expected failure"),
    }
}

#[tokio::test]
async fn multiple_port_mounts_unregister_and_reload_with_fs_service() {
    use cordis_rs::core_services::provide_tools;
    use cordis_rs::plugin_ports::{mount_tool_fs, mount_tool_str_replace_editor};
    use cordis_rs::services::fs::provide as provide_fs_service;
    use std::time::Duration;

    let ctx = Context::root("multi-port-unload");
    let (tools, _) = provide_tools(&ctx).await.unwrap();
    provide_fs_service(&ctx).await.unwrap();
    mount_tool_fs(
        &ctx,
        cordis_rs::core_services::FileSystem::local(),
        Default::default(),
    )
    .await
    .unwrap();
    mount_tool_str_replace_editor(&ctx).await.unwrap();

    assert_eq!(
        tools
            .names()
            .iter()
            .filter(|name| *name == "str_replace_editor")
            .count(),
        1
    );
    assert!(tools.names().contains(&"read".to_string()));

    // Removing the shared fs service unloads both dependent fibers. Poll with
    // a bounded deadline instead of a fixed sleep.
    ctx.remove_service("fs").unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let names = tools.names();
            if !names.contains(&"str_replace_editor".to_string())
                && !names.contains(&"read".to_string())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("dependent tools were not unloaded after fs removal");

    // Re-provide fs: both reload without duplicate tool registrations.
    provide_fs_service(&ctx).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let names = tools.names();
            if names
                .iter()
                .filter(|name| *name == "str_replace_editor")
                .count()
                == 1
                && names.iter().filter(|name| *name == "read").count() == 1
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("dependent tools did not reload after fs re-provide");
}

#[tokio::test]
async fn native_tool_executor_describes_and_executes_in_model_order() {
    use cordis_rs::core_services::{ToolDefinition, ToolExecContext, ToolOutput, provide_tools};
    use cordis_rs::plugin_ports::{
        ExecutorSelector, NativeToolExecutor, ToolCallSpec, mount_native_tool_executor,
    };
    use std::sync::Arc as StdArc;

    let ctx = Context::root("native-executor");
    let (registry, pipeline) = provide_tools(&ctx).await.unwrap();
    pipeline.allow_unapproved();
    let _d1 = registry.register(ToolDefinition::new(
        "alpha",
        "first",
        StdArc::new(|_args, _exec| Box::pin(async { Ok(ToolOutput::text("a")) })),
    ));
    let _d2 = registry.register(ToolDefinition::new(
        "beta",
        "second",
        StdArc::new(|_args, _exec| Box::pin(async { Ok(ToolOutput::text("b")) })),
    ));

    let executor = mount_native_tool_executor(&ctx, 2).await.unwrap();
    assert_eq!(executor.describe().len(), 2);
    assert_eq!(executor.describe()[0].parameters["type"], "object");

    let outcomes = executor
        .execute(
            vec![
                ToolCallSpec {
                    name: "alpha".to_string(),
                    args: serde_json::json!({}),
                },
                ToolCallSpec {
                    name: "beta".to_string(),
                    args: serde_json::json!({}),
                },
            ],
            ToolExecContext::agent("a"),
        )
        .await;
    // Model order preserved even with buffer_unordered.
    assert_eq!(outcomes.len(), 2);
    assert_eq!(outcomes[0].name, "alpha");
    assert_eq!(outcomes[1].name, "beta");

    let holder = ctx.get::<ExecutorSelector>("toolExecutor").unwrap();
    assert!(holder.current().is_some());
    assert!(!holder.register(executor.clone())); // one executor per slot
    let other = NativeToolExecutor::new(registry.clone(), pipeline.clone());
    holder.clear();
    assert!(holder.register(other));
}

#[test]
fn duration_from_millis_and_decompose() {
    use cordis_rs::plugin_ports::{Decomposed, Duration};

    let zero = Duration::from_millis(0);
    assert_eq!(
        zero.decompose().unwrap(),
        Decomposed {
            days: 0,
            hours: 0,
            minutes: 0,
            seconds: 0,
            milliseconds: 0,
        }
    );
    assert_eq!(zero.render().unwrap(), "0ms");

    let d = Duration::from_millis(1234);
    assert_eq!(
        d.decompose().unwrap(),
        Decomposed {
            days: 0,
            hours: 0,
            minutes: 0,
            seconds: 1,
            milliseconds: 234,
        }
    );
    assert_eq!(d.render().unwrap(), "1s 234ms");

    let day = Duration::from_millis(86_400_000);
    let parts = day.decompose().unwrap();
    assert_eq!(parts.days, 1);
    assert_eq!(parts.hours, 0);

    // Negative spans can be built but not decomposed.
    let negative = Duration::from_millis(-1);
    assert!(negative.decompose().is_err());

    // Range check mirrors the safe-integer ceiling.
    assert!(Duration::try_from_millis(Duration::MAX_SAFE_MILLIS).is_ok());
    assert!(Duration::try_from_millis(Duration::MAX_SAFE_MILLIS + 1).is_err());
}

#[test]
fn tool_pairing_balance_checks_cuts_and_rejects_orphans() {
    use cordis_rs::core_services::Session;
    use cordis_rs::plugin_ports::{ToolPairingError, all_cuts, balanced_after, balanced_before};

    let session = Session::new("pairing", None);
    let call = session.append("tool/call", serde_json::json!({ "tool": "bash" }));
    let result = session.append("tool/result", serde_json::json!({ "text": "ok" }));
    let events = session.events();

    // Before the call is balanced; between call and result is not.
    assert!(balanced_before(&events, call.seq).unwrap());
    assert!(!balanced_after(&events, call.seq).unwrap());
    assert!(!balanced_before(&events, result.seq).unwrap());
    assert!(balanced_after(&events, result.seq).unwrap());

    let cuts = all_cuts(&events).unwrap();
    assert_eq!(cuts.len(), 3);
    assert!(cuts[0].safe && !cuts[1].safe && cuts[2].safe);

    // Unknown seq is an explicit error, never a silent clamp.
    assert_eq!(
        balanced_before(&events, 999),
        Err(ToolPairingError::UnknownSeq(999))
    );

    // Orphan result fails loud.
    let orphan = Session::new("orphan", None);
    let result = orphan.append("tool/result", serde_json::json!({ "text": "late" }));
    let events = orphan.events();
    assert_eq!(
        balanced_after(&events, result.seq),
        Err(ToolPairingError::OrphanResult { seq: result.seq })
    );
}

#[test]
fn fs_errno_classifies_host_errors_with_cause() {
    use cordis_rs::plugin_ports::{FsErrorCode, fs_error_from_errno};

    let not_found = std::io::Error::from_raw_os_error(2);
    let classified = fs_error_from_errno("read", "/tmp/missing", &not_found);
    assert_eq!(classified.code, FsErrorCode::NotFound);
    assert_eq!(
        classified.message,
        "cannot read \"/tmp/missing\": not found"
    );
    assert_eq!(classified.cause().to_string(), not_found.to_string());

    let denied = std::io::Error::from_raw_os_error(13);
    assert_eq!(
        fs_error_from_errno("stat", "/secret", &denied).code,
        FsErrorCode::PermissionDenied
    );
    assert_eq!(
        fs_error_from_errno("stat", "/secret", &std::io::Error::from_raw_os_error(1)).code,
        FsErrorCode::PermissionDenied
    );
    assert_eq!(
        fs_error_from_errno("read", "/dir", &std::io::Error::from_raw_os_error(21)).code,
        FsErrorCode::NotRegularFile
    );
    assert_eq!(
        fs_error_from_errno("list", "/dir", &std::io::Error::from_raw_os_error(20)).code,
        FsErrorCode::NotFound
    );

    // No raw errno -> generic IO error with the original message preserved.
    let other = std::io::Error::other("boom");
    let classified = fs_error_from_errno("read", "/x", &other);
    assert_eq!(classified.code, FsErrorCode::IoError);
    assert!(classified.message.contains("boom"));
    assert_eq!(classified.cause().to_string(), "boom");
}

#[test]
fn code_language_maps_extensions_and_dotfiles() {
    use cordis_rs::plugin_ports::{extension_for_path, language_for_path, read_lang_hint_for_path};

    assert_eq!(language_for_path("main.rs"), Some("rust"));
    assert_eq!(language_for_path("MAIN.RS"), Some("rust"));
    assert_eq!(language_for_path("dir/main.tsx"), Some("typescript"));
    assert_eq!(language_for_path(r"C:\dir\main.PS1"), Some("powershell"));
    assert_eq!(language_for_path("config/.env"), Some("dotenv"));
    assert_eq!(language_for_path(".gitignore"), None);
    assert_eq!(language_for_path("Makefile"), None);
    assert_eq!(extension_for_path("a.b.TXT"), Some("txt".to_string()));

    // Short hints: suffix-specific overrides and language short names.
    assert_eq!(read_lang_hint_for_path("a.ts"), Some("ts"));
    assert_eq!(read_lang_hint_for_path("a.tsx"), Some("tsx"));
    assert_eq!(read_lang_hint_for_path("a.tf"), Some("tf"));
    assert_eq!(read_lang_hint_for_path("a.py"), Some("py"));
    assert_eq!(read_lang_hint_for_path("a.rs"), Some("rs"));
    assert_eq!(read_lang_hint_for_path(".env"), Some("env"));
    assert_eq!(read_lang_hint_for_path("a.unknown"), None);

    // Prototype-like names never resolve (table is explicit, no object lookup).
    assert_eq!(language_for_path("constructor"), None);
    assert_eq!(language_for_path("__proto__"), None);
}

#[test]
fn attachment_admission_rejects_non_canonical_base64() {
    use cordis_rs::plugin_ports::{
        AttachmentErrorCode, EncodedFile, EncodedImage, decode_canonical_base64, decode_file,
        decode_images,
    };

    // Canonical standard base64 decodes and re-encodes identically.
    let decoded =
        decode_canonical_base64("aGVsbG8=", true, AttachmentErrorCode::InvalidImageBase64).unwrap();
    assert_eq!(decoded, b"hello");

    // Empty image is rejected; empty file is a valid zero-byte payload.
    assert!(decode_canonical_base64("", true, AttachmentErrorCode::InvalidImageBase64,).is_err());
    assert_eq!(
        decode_file(&EncodedFile {
            data: String::new(),
            name: None
        })
        .unwrap(),
        Vec::<u8>::new()
    );

    // Non-canonical forms (extra padding, whitespace, bad chars) are rejected.
    for bad in ["AB==", "aGVsbG8=\n", "aGVsbG8", "!!!!"] {
        assert!(
            decode_canonical_base64(bad, true, AttachmentErrorCode::InvalidImageBase64,).is_err(),
            "{bad}"
        );
    }

    // Batch preserves order and error code.
    let images = vec![
        EncodedImage {
            data: "aGk=".to_string(),
            media_type: "text/plain".to_string(),
            name: None,
        },
        EncodedImage {
            data: "YQ==".to_string(),
            media_type: "text/plain".to_string(),
            name: None,
        },
    ];
    let decoded = decode_images(&images).unwrap();
    assert_eq!(decoded.len(), 2);
    assert_eq!(decoded[0].data, b"hi");
    assert_eq!(decoded[1].data, b"a");
}

#[test]
fn workspace_path_helpers_handle_posix_windows_and_control_chars() {
    use cordis_rs::plugin_ports::{
        abbreviate_home_path, file_address_for, is_absolute_workspace_path, path_parts_of,
        relativize_to_cwd, resolve_workspace_path, validate_segment, workspace_title_of,
    };

    assert!(is_absolute_workspace_path("/tmp/x"));
    assert!(is_absolute_workspace_path(r"C:\dir"));
    assert!(is_absolute_workspace_path(r"\\server\share"));
    assert!(!is_absolute_workspace_path("relative/path"));

    assert_eq!(
        resolve_workspace_path(Some("/work"), "./src/main.rs"),
        "/work/src/main.rs"
    );
    assert_eq!(resolve_workspace_path(Some("/work"), ".env"), "/work/.env");
    assert_eq!(
        resolve_workspace_path(Some("/work"), "./.github/workflows/ci.yml"),
        "/work/.github/workflows/ci.yml"
    );
    assert_eq!(
        resolve_workspace_path(Some(r"C:\work"), r".\.env"),
        r"C:\work\.env"
    );
    assert_eq!(resolve_workspace_path(None, "rel"), "rel");
    assert_eq!(
        abbreviate_home_path("/home/user/a", Some("/home/user")),
        "~/a"
    );
    assert_eq!(abbreviate_home_path("/home/user", Some("/home/user")), "~");

    assert_eq!(workspace_title_of(r"C:\dir\main.rs"), "main.rs");
    assert_eq!(
        path_parts_of("dir/sub/file.txt"),
        ("dir/sub/".to_string(), "file.txt".to_string())
    );
    assert_eq!(relativize_to_cwd("/work/a/b", Some("/work")), "a/b");

    let address = file_address_for("s1", Some("/work"), "/work/src/main.rs");
    assert!(address.starts_with("dsh-resource://file/session/s1/"));
    assert!(address.ends_with("src/main.rs"));

    // Control characters (C0/C1, bidi) and separators are rejected in segments.
    assert!(validate_segment("ok").is_ok());
    assert!(validate_segment("../").is_err());
    assert!(validate_segment("a\nb").is_err());
    assert!(validate_segment("a\u{202e}b").is_err());
}

#[test]
fn base64_decode_limited_rejects_before_allocating() {
    use cordis_rs::plugin_ports::{
        AttachmentErrorCode, decode_canonical_base64, decode_canonical_base64_limited,
    };

    let code = AttachmentErrorCode::InvalidImageBase64;
    let payload = "aGVsbG8="; // "hello" -> 5 bytes

    // Existing adapter accepts canonical base64.
    assert_eq!(
        decode_canonical_base64(payload, true, code).unwrap(),
        b"hello"
    );

    // A generous limit still succeeds.
    assert_eq!(
        decode_canonical_base64_limited(payload, true, code, 5).unwrap(),
        b"hello"
    );

    // A tiny limit is rejected before decode; message distinguishes size.
    let error = decode_canonical_base64_limited(payload, true, code, 2).unwrap_err();
    assert_eq!(error.code, code);
    assert!(error.message.contains("exceeds maximum size"));

    // A huge invalid base64 string is rejected immediately by length, not by
    // attempting decode (which would allocate a large buffer, R3-IV08).
    let huge = "!".repeat(1_000_000);
    let error = decode_canonical_base64_limited(&huge, true, code, 1024).unwrap_err();
    assert!(error.message.contains("exceeds maximum size"));
}

#[tokio::test]
async fn native_executor_clear_if_is_owner_scoped() {
    use cordis_rs::core_services::{ToolPipeline, provide_tools};
    use cordis_rs::plugin_ports::{ExecutorSelector, NativeToolExecutor};

    let ctx = cordis_rs::Context::root("executor-clear-if");
    provide_tools(&ctx).await.unwrap();

    let holder = ExecutorSelector::new();
    let registry = (*ctx
        .get::<cordis_rs::core_services::ToolRegistry>("tools")
        .unwrap())
    .clone();
    let pipeline = ToolPipeline::default();
    let first = NativeToolExecutor::new(registry.clone(), pipeline.clone());
    let second = NativeToolExecutor::new(registry, pipeline);

    let generation = holder.register_with_id(first).unwrap();
    // A stale generation cannot clear the current registration.
    assert!(!holder.clear_generation(generation + 100));
    assert!(holder.current().is_some());
    let _ = second;
    // The owning generation clears its own entry.
    assert!(holder.clear_generation(generation));
    assert!(holder.current().is_none());
}

#[tokio::test]
async fn str_replace_editor_view_range_rejects_negative_end() {
    use cordis_rs::core_services::{ToolExecContext, provide_fs, provide_tools};
    use cordis_rs::plugin_ports::mount_tool_str_replace_editor;

    let ctx = Context::root("editor-range-validation");
    let (tools, _) = provide_tools(&ctx).await.unwrap();
    provide_fs(&ctx).await.unwrap();
    mount_tool_str_replace_editor(&ctx).await.unwrap();

    let dir = TempDirGuard::new("editor-range");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("sample.txt");
    let _ = std::fs::remove_file(&path);
    let path_str = path.to_string_lossy().to_string();
    let exec = || ToolExecContext::agent("a");

    tools
        .invoke(
            "str_replace_editor",
            serde_json::json!({ "command": "create", "path": path_str, "file_text": "a\nb\nc" }),
            exec(),
        )
        .await
        .unwrap();

    // -1 still means "to end of file".
    assert!(
        tools
            .invoke(
                "str_replace_editor",
                serde_json::json!({ "command": "view", "path": path_str, "view_range": [1, -1] }),
                exec(),
            )
            .await
            .is_ok()
    );

    // -2 and below are explicitly rejected (swarm review R12-IV01).
    assert!(
        tools
            .invoke(
                "str_replace_editor",
                serde_json::json!({ "command": "view", "path": path_str, "view_range": [1, -2] }),
                exec(),
            )
            .await
            .is_err()
    );
}

#[tokio::test]
async fn tool_jobs_rejects_invalid_timeout_ms() {
    use cordis_rs::core_services::{ToolError, ToolExecContext, provide_jobs, provide_tools};
    use cordis_rs::plugin_ports::mount_tool_jobs;

    let ctx = Context::root("tool-jobs-timeout");
    let (tools, _) = provide_tools(&ctx).await.unwrap();
    let jobs = provide_jobs(&ctx).await.unwrap();
    mount_tool_jobs(&ctx).await.unwrap();
    let exec = || ToolExecContext::agent("a");
    let handle = jobs.start(Some("a".to_string())).unwrap();

    let error = tools
        .invoke(
            "job_output",
            serde_json::json!({ "job_id": handle.id(), "session_id": "a", "timeout_ms": -1 }),
            exec(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, ToolError::InvalidArgs(ref msg) if msg.contains("non-negative integer")),
        "unexpected error: {error}"
    );
}
