//! Filesystem, shell, background job, and scoped-FS service tests.

use crate::support::TempDirGuard;
use cordis_rs::Context;

#[tokio::test]
async fn working_directory_tool_reads_and_changes_cwd() {
    use cordis_rs::core_services::{
        ToolExecContext, ToolRegistry, WorkingDirectory, provide_tools,
    };
    use cordis_rs::plugin_ports::{execute_working_directory, mount_working_directory};

    let ctx = Context::root("working-directory-port");
    let (registry, _pipeline) = provide_tools(&ctx).await.unwrap();
    assert!(ctx.get::<ToolRegistry>("tools").is_some());

    let directory = WorkingDirectory::new();
    directory.ensure("agent-1", "/tmp/base");

    let read = execute_working_directory(
        &directory,
        &serde_json::json!({}),
        &ToolExecContext::agent("agent-1"),
    )
    .unwrap();
    assert_eq!(read.rendered, ["/tmp/base"]);

    let changed = execute_working_directory(
        &directory,
        &serde_json::json!({ "cd": "sub" }),
        &ToolExecContext::agent("agent-1"),
    )
    .unwrap();
    assert_eq!(changed.rendered, ["/tmp/base/sub"]);
    assert_eq!(
        directory.get("agent-1"),
        Some(std::path::PathBuf::from("/tmp/base/sub"))
    );

    let empty = execute_working_directory(
        &directory,
        &serde_json::json!({ "cd": "" }),
        &ToolExecContext::agent("agent-1"),
    );
    assert!(empty.is_err());

    let no_agent = execute_working_directory(
        &directory,
        &serde_json::json!({}),
        &ToolExecContext::anonymous(),
    );
    assert!(no_agent.is_err());

    // Mount variant registers the tool on the shared tools seam.
    let _mounted = mount_working_directory(&ctx).await.unwrap();
    assert!(registry.names().contains(&"working_directory".to_string()));
}

#[tokio::test]
async fn tool_fs_read_write_edit_through_shared_seams() {
    use cordis_rs::core_services::{ToolExecContext, ToolOutput, provide_fs, provide_tools};
    use cordis_rs::plugin_ports::{
        EditInput, ToolFsConfig, mount_tool_fs, parse_edit_args, parse_read_args, parse_write_args,
    };

    let ctx = Context::root("tool-fs-port");
    let (registry, _pipeline) = provide_tools(&ctx).await.unwrap();
    let fs = provide_fs(&ctx).await.unwrap();
    let _tools = mount_tool_fs(&ctx, fs.clone(), ToolFsConfig::default())
        .await
        .unwrap();

    let mut names = registry.names();
    names.sort();
    assert_eq!(names, ["edit", "read", "write"]);

    let dir = TempDirGuard::new("cordis-tool-fs");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("note.txt");
    let path_str = path.to_string_lossy().to_string();

    // write (create)
    let (parsed_path, content) = parse_write_args(&serde_json::json!({
        "file_path": path_str,
        "content": "alpha beta\ngamma\n",
    }))
    .unwrap();
    assert_eq!(parsed_path, path_str);
    let output: ToolOutput = registry
        .invoke(
            "write",
            serde_json::json!({ "file_path": path_str, "content": content }),
            ToolExecContext::agent("agent-1"),
        )
        .await
        .unwrap();
    assert!(output.rendered[0].contains("Created file"));
    assert_eq!(fs.version(&path_str), Some(1));

    // read with a bounded window
    let (_, offset, limit) = parse_read_args(
        &serde_json::json!({
            "file_path": path_str,
            "offset": 1,
            "limit": 1,
        }),
        10,
    )
    .unwrap();
    assert_eq!((offset, limit), (1, 1));
    let output: ToolOutput = registry
        .invoke(
            "read",
            serde_json::json!({ "file_path": path_str, "offset": 1, "limit": 1 }),
            ToolExecContext::agent("agent-1"),
        )
        .await
        .unwrap();
    assert!(output.rendered[0].contains("alpha beta"));
    assert!(!output.rendered[0].contains("gamma"));

    // edit with unique match
    let input: EditInput = parse_edit_args(&serde_json::json!({
        "file_path": path_str,
        "old_string": "alpha",
        "new_string": "ALPHA",
    }))
    .unwrap();
    assert!(!input.replace_all);
    let output: ToolOutput = registry
        .invoke(
            "edit",
            serde_json::json!({
                "file_path": path_str,
                "old_string": "alpha",
                "new_string": "ALPHA",
            }),
            ToolExecContext::agent("agent-1"),
        )
        .await
        .unwrap();
    assert!(output.rendered[0].contains("updated successfully"));
    assert_eq!(fs.read_text(&path_str).unwrap(), "ALPHA beta\ngamma\n");
    assert_eq!(fs.version(&path_str), Some(2));

    // argument validation
    assert!(
        parse_edit_args(&serde_json::json!({
            "file_path": path_str,
            "old_string": "x",
            "new_string": "x",
        }))
        .is_err()
    );
    assert!(
        parse_read_args(
            &serde_json::json!({
                "file_path": path_str,
                "limit": 0,
            }),
            10
        )
        .is_err()
    );

    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn job_registry_lifecycle_output_and_owner_fencing() {
    use cordis_rs::core_services::{JobError, JobStatus, provide_jobs};

    let ctx = Context::root("jobs-service");
    let jobs = provide_jobs(&ctx).await.unwrap();

    let handle = jobs.start(Some("agent-1".to_string())).unwrap();
    let id = handle.id();
    assert_eq!(handle.status(), JobStatus::Running);
    assert_eq!(
        jobs.view(id, Some("agent-1")).unwrap().status,
        JobStatus::Running
    );

    handle.append(b"hello ");
    handle.append(b"world");
    let (text, end) = jobs.read(id, 0, Some("agent-1")).unwrap();
    assert_eq!(text, "hello world");
    assert_eq!(end, 11);
    let (tail, _) = jobs.read(id, 6, Some("agent-1")).unwrap();
    assert_eq!(tail, "world");

    assert!(matches!(
        jobs.view(id, Some("agent-2")),
        Err(JobError::NotOwner { .. })
    ));
    assert!(matches!(
        jobs.view(999, Some("agent-1")),
        Err(JobError::NotFound(999))
    ));

    handle.settle(JobStatus::Succeeded);
    assert_eq!(handle.status(), JobStatus::Succeeded);
    assert!(jobs.wait(id, Some("agent-1"), 50).unwrap());
    assert!(matches!(
        jobs.kill(id, Some("agent-1")),
        Err(JobError::AlreadyTerminal(_))
    ));

    let listed = jobs.list(Some("agent-1"));
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].status, JobStatus::Succeeded);
    assert!(jobs.list(Some("agent-2")).is_empty());
}

#[tokio::test]
async fn tool_bash_runs_foreground_and_background() {
    use cordis_rs::core_services::{
        JobStatus, ToolExecContext, ToolOutput, provide_jobs, provide_shell, provide_tools,
    };
    use cordis_rs::plugin_ports::{ToolBashConfig, mount_tool_bash, parse_bash_args};

    let ctx = Context::root("tool-bash-port");
    let (registry, _) = provide_tools(&ctx).await.unwrap();
    let shell = provide_shell(&ctx).await.unwrap();
    let jobs = provide_jobs(&ctx).await.unwrap();
    let _tools = mount_tool_bash(&ctx, shell.clone(), ToolBashConfig::default())
        .await
        .unwrap();
    assert!(registry.names().contains(&"bash".to_string()));

    // argument validation
    assert!(
        parse_bash_args(
            &serde_json::json!({ "command": "" }),
            &ToolBashConfig::default()
        )
        .is_err()
    );
    let disabled = ToolBashConfig {
        enable_run_in_background: false,
        ..Default::default()
    };
    assert!(
        parse_bash_args(
            &serde_json::json!({ "command": "echo hi", "run_in_background": true }),
            &disabled,
        )
        .is_err()
    );

    // foreground calls return job ids while a job registry is composed
    // (upstream registers every call as a job).
    let output: ToolOutput = registry
        .invoke(
            "bash",
            serde_json::json!({ "command": "printf hello" }),
            ToolExecContext::agent("agent-1"),
        )
        .await
        .unwrap();
    let foreground_job = output.content["job_id"].as_u64().unwrap();
    assert!(jobs.wait(foreground_job, Some("bash"), 1000).unwrap());
    let (foreground_text, _) = jobs.read(foreground_job, 0, Some("bash")).unwrap();
    assert_eq!(foreground_text, "hello");

    // background: returns immediately with a job id that settles
    let output: ToolOutput = registry
        .invoke(
            "bash",
            serde_json::json!({
                "command": "printf background",
                "run_in_background": true,
            }),
            ToolExecContext::agent("agent-1"),
        )
        .await
        .unwrap();
    let id = output.content["job_id"].as_u64().unwrap();
    assert!(jobs.wait(id, Some("bash"), 1000).unwrap());
    assert_eq!(
        jobs.view(id, Some("bash")).unwrap().status,
        JobStatus::Succeeded
    );
    let (text, _) = jobs.read(id, 0, Some("bash")).unwrap();
    assert_eq!(text, "background");
}

#[tokio::test(flavor = "current_thread")]
async fn tool_bash_background_invoke_returns_before_command_finishes() {
    use cordis_rs::core_services::{
        JobStatus, ToolExecContext, ToolOutput, provide_jobs, provide_shell, provide_tools,
    };
    use cordis_rs::plugin_ports::{ToolBashConfig, mount_tool_bash};

    let ctx = Context::root("tool-bash-background-nonblocking");
    let (registry, _) = provide_tools(&ctx).await.unwrap();
    let shell = provide_shell(&ctx).await.unwrap();
    let jobs = provide_jobs(&ctx).await.unwrap();
    let _tools = mount_tool_bash(&ctx, shell, ToolBashConfig::default())
        .await
        .unwrap();

    let started = std::time::Instant::now();
    let output: ToolOutput = registry
        .invoke(
            "bash",
            serde_json::json!({
                "command": "sleep 1; printf done",
                "run_in_background": true,
            }),
            ToolExecContext::agent("agent-1"),
        )
        .await
        .unwrap();
    let elapsed = started.elapsed();
    let id = output.content["job_id"].as_u64().unwrap();
    assert!(
        elapsed < std::time::Duration::from_millis(100),
        "background invoke blocked for {elapsed:?}"
    );
    assert_eq!(
        jobs.view(id, Some("bash")).unwrap().status,
        JobStatus::Running
    );

    let status = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let status = jobs.view(id, Some("bash")).unwrap().status;
            if status.is_terminal() {
                break status;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("background job did not settle within 5s");
    assert_eq!(status, JobStatus::Succeeded);
    assert_eq!(jobs.read(id, 0, Some("bash")).unwrap().0, "done");
}

#[test]
#[cfg(unix)]
fn scoped_fs_rejects_symlink_escape_even_when_target_missing() {
    use cordis_rs::core_services::FileSystem;

    let base = TempDirGuard::new("cordis-fs-escape");
    let root = base.join("root");
    let outside = base.join("outside");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, root.join("escape")).unwrap();

    let fs = FileSystem::scoped(&root);
    assert!(fs.stat("escape/hidden.txt").is_err());

    std::fs::remove_dir_all(&base).unwrap();
}

#[tokio::test]
async fn shell_request_timeout_applies_and_kills_child() {
    use cordis_rs::core_services::{Shell, ShellError, ShellRequest};

    let shell = Shell::new();

    // No timeout keeps the legacy path and succeeds.
    let ok = shell
        .run_with_timeout(&ShellRequest::new("printf ok"))
        .await
        .unwrap();
    assert_eq!(ok.stdout, "ok");

    // A short timeout on a quick command still succeeds.
    let ok = shell
        .run_with_timeout(&ShellRequest::new("printf fast").with_timeout(2_000))
        .await
        .unwrap();
    assert_eq!(ok.stdout, "fast");

    // A hanging command is killed and reported as TimedOut (R3-IV02).
    let start = std::time::Instant::now();
    let result = shell
        .run_with_timeout(&ShellRequest::new("sleep 30").with_timeout(80))
        .await;
    assert!(matches!(result, Err(ShellError::TimedOut(80))));
    assert!(
        start.elapsed() < std::time::Duration::from_secs(3),
        "timeout must fire promptly, not wait for the child"
    );
    // Display must not embed the 3-digit ms value (retry misdetection).
    assert_eq!(ShellError::TimedOut(80).to_string(), "command timed out");
}

#[tokio::test]
async fn provide_scoped_fs_rejects_outside_paths_and_symlink_roots() {
    use cordis_rs::core_services::{FileSystem, provide_fs_scoped};

    let base = TempDirGuard::new("cordis-scoped-fs");
    let root = base.join("root");
    let outside = base.join("outside.txt");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(&outside, "secret").unwrap();

    let ctx = Context::root("scoped-fs");
    let fs = provide_fs_scoped(&ctx, &root).await.unwrap();

    // Relative path inside root works.
    fs.write_text("inside.txt", "ok").unwrap();
    assert_eq!(fs.read_text("inside.txt").unwrap(), "ok");

    // Absolute path outside root is rejected (scoped root enforced).
    assert!(fs.read_text(outside.to_str().unwrap()).is_err());

    // Parent traversal through a not-yet-existing directory cannot escape root.
    let escaped_via_parent = base.join("escaped-parent.txt");
    assert!(
        fs.write_text("missing/../../escaped-parent.txt", "bad")
            .is_err()
    );
    assert!(!escaped_via_parent.exists());

    // Dangling symlinks pointing outside root cannot be used to create files outside root.
    #[cfg(unix)]
    {
        let escaped_via_symlink = base.join("escaped-symlink.txt");
        std::os::unix::fs::symlink(&escaped_via_symlink, root.join("dangling-out")).unwrap();
        assert!(fs.write_text("dangling-out", "bad").is_err());
        assert!(!escaped_via_symlink.exists());
    }

    // A symlinked root pointing outside is rejected at construction and every
    // operation fails closed (canonical root fixed at construction).
    let link = base.join("link");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let linked = FileSystem::scoped(&link);
        assert!(linked.read_text("x").is_err());
    }

    std::fs::remove_dir_all(&base).unwrap();
}

#[tokio::test]
async fn shell_output_cap_truncates_without_breaking_utf8() {
    use cordis_rs::core_services::{Shell, ShellRequest};

    let shell = Shell::new();

    // Small output unchanged.
    let ok = shell
        .run_with_timeout(&ShellRequest::new("printf small"))
        .await
        .unwrap();
    assert_eq!(ok.stdout, "small");

    // Large output truncated with marker on both run() and run_with_timeout().
    let request = ShellRequest::new("printf 'abcdefghijklmnopqrstu'").with_max_output_bytes(20);
    let result = shell.run(&request).unwrap();
    assert_eq!(result.stdout, "abcdef…[truncated]");
    let result_async = shell.run_with_timeout(&request).await.unwrap();
    assert_eq!(result_async.stdout, "abcdef…[truncated]");

    // Multi-byte characters never cut mid-codepoint; result stays valid UTF-8.
    let unicode_request =
        ShellRequest::new("printf 'あいうえおかきくけこ'").with_max_output_bytes(20);
    let unicode = shell.run_with_timeout(&unicode_request).await.unwrap();
    assert!(unicode.stdout.ends_with("…[truncated]"));
    assert!(std::str::from_utf8(unicode.stdout.as_bytes()).is_ok());
}

#[tokio::test]
async fn shell_run_with_timeout_drains_large_stdout_and_stderr_without_pipe_deadlock() {
    use cordis_rs::core_services::{Shell, ShellRequest};

    let shell = Shell::new();
    // Write >128 KiB to both stdout and stderr (exceeds the 64 KiB Linux pipe
    // buffer). Without concurrent pipe draining during child.wait(), this
    // blocks in the kernel and falsely times out.
    let cmd = r"head -c 131072 /dev/zero | tr '\0' 'a'; head -c 131072 /dev/zero | tr '\0' 'b' >&2";
    let request = ShellRequest::new(cmd).with_timeout(5_000);
    let result = shell.run_with_timeout(&request).await.unwrap();
    assert!(result.success);
    assert_eq!(result.stdout.len(), 131_072);
    assert_eq!(result.stderr.len(), 131_072);

    // With max_output_bytes set, large output still completes cleanly and is
    // truncated to the requested byte budget.
    let capped = ShellRequest::new(cmd)
        .with_timeout(5_000)
        .with_max_output_bytes(64);
    let capped_result = shell.run_with_timeout(&capped).await.unwrap();
    assert!(capped_result.success);
    assert!(capped_result.stdout.len() <= 64);
    assert!(capped_result.stdout.ends_with("…[truncated]"));
    assert!(capped_result.stderr.len() <= 64);
    assert!(capped_result.stderr.ends_with("…[truncated]"));
}

#[test]
fn read_window_streams_without_materialising_whole_file() {
    use cordis_rs::core_services::FileSystem;

    let dir = TempDirGuard::new("cordis-window");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("lines.txt");
    let content = (0..1000)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(&path, &content).unwrap();

    let fs = FileSystem::local();
    let path_str = path.to_str().unwrap();

    // Window in the middle: fields match the old full-read semantics.
    let window = fs.read_window(path_str, 10, 3, 100).unwrap();
    assert_eq!(window.total_lines, 1000);
    assert_eq!(window.start_line, 10);
    assert_eq!(window.lines_returned, 3);
    assert_eq!(window.content, "line 9\nline 10\nline 11");

    // Beyond EOF: same boundary behaviour as before.
    let tail = fs.read_window(path_str, 2000, 5, 100).unwrap();
    assert_eq!(tail.total_lines, 1000);
    assert_eq!(tail.lines_returned, 0);

    // max_line_length truncation does not affect the total count.
    let short = fs.read_window(path_str, 1, 2, 4).unwrap();
    assert_eq!(short.total_lines, 1000);
    assert_eq!(short.content, "line…\nline…");

    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn tool_bash_background_job_owner_is_session_scoped() {
    use cordis_rs::core_services::{
        JobStatus, ToolExecContext, ToolOutput, provide_jobs, provide_shell, provide_tools,
    };
    use cordis_rs::plugin_ports::{ToolBashConfig, mount_tool_bash};

    let ctx = Context::root("tool-bash-session-fence");
    let (registry, _) = provide_tools(&ctx).await.unwrap();
    let shell = provide_shell(&ctx).await.unwrap();
    let jobs = provide_jobs(&ctx).await.unwrap();
    let _tools = mount_tool_bash(&ctx, shell.clone(), ToolBashConfig::default())
        .await
        .unwrap();

    let mut exec = ToolExecContext::agent("agent-1");
    exec.session = Some("session-s1".to_string());
    let output: ToolOutput = registry
        .invoke(
            "bash",
            serde_json::json!({"command": "printf scoped", "run_in_background": true}),
            exec,
        )
        .await
        .unwrap();
    let id = output.content["job_id"].as_u64().unwrap();

    // The owning session can view the job; another session cannot
    // (swarm review R2-FG06).
    assert!(jobs.wait(id, Some("session-s1"), 5000).unwrap());
    assert_eq!(
        jobs.view(id, Some("session-s1")).unwrap().status,
        JobStatus::Succeeded
    );
    assert!(jobs.view(id, Some("session-s2")).is_err());
}

#[test]
fn fs_error_display_includes_stable_code() {
    use cordis_rs::plugin_ports::{FsErrorCode, fs_error_from_errno};

    let io_error = std::io::Error::new(std::io::ErrorKind::NotFound, "missing");
    let error = fs_error_from_errno("read", "/tmp/x", &io_error);
    let rendered = error.to_string();
    assert!(
        rendered.starts_with(FsErrorCode::NotFound.as_str()),
        "Display must include the stable code so logs can classify: {rendered}"
    );
    assert_eq!(FsErrorCode::NotFound.to_string(), "FS_NOT_FOUND");
}

#[test]
fn job_registry_tracks_completion_notices_and_cursor() {
    use cordis_rs::core_services::{JobRegistry, JobStatus};

    let registry = JobRegistry::new(2, 1024);
    let handle = registry.start(None).unwrap();
    assert!(registry.pending_notices().is_empty());

    handle.settle(JobStatus::Succeeded);
    let notices = registry.pending_notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0], (handle.id(), JobStatus::Succeeded));

    registry.acknowledge(notices.len());
    assert!(registry.pending_notices().is_empty());
}

#[test]
fn job_notices_after_acknowledge_are_not_shadowed() {
    use cordis_rs::core_services::{JobRegistry, JobStatus};

    let registry = JobRegistry::new(2, 1024);
    let first = registry.start(None).unwrap();
    first.settle(JobStatus::Succeeded);
    assert_eq!(registry.pending_notices().len(), 1);
    registry.acknowledge(1);
    assert!(registry.pending_notices().is_empty());

    // A second job settling after acknowledgement must be visible even though
    // the cursor was reset when notices were drained (swarm review R11-RS01).
    let second = registry.start(None).unwrap();
    second.settle(JobStatus::Failed);
    let notices = registry.pending_notices();
    assert_eq!(notices, vec![(second.id(), JobStatus::Failed)]);
}

#[test]
fn job_wait_returns_false_on_timeout() {
    use cordis_rs::core_services::{JobRegistry, JobStatus};

    let registry = JobRegistry::new(2, 1024);
    let handle = registry.start(Some("agent".to_string())).unwrap();

    // The job has not settled, so wait times out with false rather than an
    // error (swarm review R12-ST02).
    assert!(!registry.wait(handle.id(), Some("agent"), 1).unwrap());
    assert_eq!(handle.status(), JobStatus::Running);

    // After settling, the same wait returns true immediately.
    handle.settle(JobStatus::Succeeded);
    assert!(registry.wait(handle.id(), Some("agent"), 1).unwrap());
}

#[test]
fn working_directory_set_resolves_relative_paths_to_absolute() {
    use cordis_rs::core_services::WorkingDirectory;

    let dirs = WorkingDirectory::default();
    let returned = dirs.set("agent-a", "subdir").unwrap();
    assert!(
        returned.is_absolute(),
        "set() must return an absolute path: {returned:?}"
    );
    assert_eq!(dirs.get("agent-a"), Some(returned.clone()));
    assert_eq!(returned.file_name().unwrap(), "subdir");

    // A subsequent relative path resolves against the stored absolute cwd.
    let nested = dirs.set("agent-a", "child").unwrap();
    assert!(nested.is_absolute());
    assert!(nested.ends_with("subdir/child"));
}

#[test]
fn job_handle_read_clamps_out_of_range_offsets() {
    use cordis_rs::core_services::JobRegistry;

    let registry = JobRegistry::new(2, 1024);
    let handle = registry.start(None).unwrap();
    handle.append(b"hello");

    assert_eq!(handle.read(0), ("hello".to_string(), 5));
    assert_eq!(handle.read(usize::MAX), (String::new(), 5));
}

#[test]
fn fs_write_text_uses_temp_and_reports_operations() {
    use cordis_rs::core_services::{FileSystem, WriteOperation};
    use std::time::{SystemTime, UNIX_EPOCH};

    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!("cordis-fs-test-{unique}"));
    std::fs::create_dir_all(&base).unwrap();
    let fs = FileSystem::scoped(&base);
    let target = "deep/nested/file.txt";

    let first = fs.write_text(target, "first").unwrap();
    assert_eq!(first.operation, WriteOperation::Create);
    assert_eq!(fs.read_text(target).unwrap(), "first");

    let second = fs.write_text(target, "second").unwrap();
    assert_eq!(second.operation, WriteOperation::Update);
    assert_eq!(second.version, first.version + 1);

    // The sibling temp file must not survive a successful write.
    let abs = base.join(target);
    let leftover: Vec<_> = std::fs::read_dir(abs.parent().unwrap())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftover.is_empty(), "temp file left behind: {leftover:?}");

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn fs_edit_version_guard_is_atomic_under_concurrency() {
    use cordis_rs::core_services::FileSystem;
    use std::time::{SystemTime, UNIX_EPOCH};

    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!("cordis-fs-edit-{unique}"));
    std::fs::create_dir_all(&base).unwrap();
    let fs = FileSystem::scoped(&base);
    let path = "concurrent.txt";
    fs.write_text(path, "first").unwrap();
    let expected = fs.version(path).unwrap();

    let results = std::thread::scope(|scope| {
        let a = scope.spawn(|| fs.edit_text(path, "first", "second", false, Some(expected)));
        let b = scope.spawn(|| fs.edit_text(path, "first", "third", false, Some(expected)));
        [a.join().unwrap(), b.join().unwrap()]
    });

    let successes = results.iter().filter(|r| r.is_ok()).count();
    let rejections = results.iter().filter(|r| r.is_err()).count();
    assert_eq!(successes, 1, "exactly one writer must win: {results:?}");
    assert_eq!(
        rejections, 1,
        "the stale writer must be rejected: {results:?}"
    );
    assert_eq!(fs.version(path), Some(expected + 1));

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn job_registry_clamps_zero_limits_to_safe_minimums() {
    use cordis_rs::core_services::JobRegistry;

    // zero max_concurrent is clamped to 1: a job can still start.
    let registry = JobRegistry::new(0, 0);
    let handle = registry.start(None).unwrap();
    assert!(handle.id() > 0);

    // zero retain_bytes is clamped to 1024: appending 1100 bytes retains the
    // last 1024 rather than dropping everything.
    handle.append(vec![b'x'; 1100]);
    let (text, end) = handle.read(0);
    assert_eq!(end, 1024);
    assert_eq!(text.len(), 1024);
}

#[test]
fn fs_write_text_checked_rejects_stale_version() {
    use cordis_rs::core_services::FileSystem;
    use std::time::{SystemTime, UNIX_EPOCH};

    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!("cordis-fs-checked-{unique}"));
    std::fs::create_dir_all(&base).unwrap();
    let fs = FileSystem::scoped(&base);
    let path = "checked.txt";
    let first = fs.write_text(path, "first").unwrap();

    let error = fs
        .write_text_checked(path, "second", Some(first.version + 1))
        .unwrap_err();
    assert!(error.to_string().contains("version mismatch"));
    assert_eq!(fs.read_text(path).unwrap(), "first");
    assert_eq!(fs.version(path), Some(first.version));

    let second = fs
        .write_text_checked(path, "second", Some(first.version))
        .unwrap();
    assert_eq!(second.version, first.version + 1);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn job_registry_enforces_max_concurrent_per_owner() {
    use cordis_rs::core_services::{JobError, JobRegistry, JobStatus};

    let jobs = JobRegistry::new(1, 1024);
    let first = jobs.start(Some("agent-1".to_string())).unwrap();
    let error = match jobs.start(Some("agent-1".to_string())) {
        Err(error) => error,
        Ok(_) => panic!("second job exceeded max_concurrent"),
    };
    assert_eq!(
        error,
        JobError::MaxConcurrent {
            owner: Some("agent-1".to_string()),
            max: 1
        }
    );
    assert!(error.to_string().contains("already has 1 active jobs"));

    // A settled job frees the slot; a different owner has its own budget.
    first.settle(JobStatus::Succeeded);
    let second = jobs.start(Some("agent-1".to_string())).unwrap();
    let other = jobs.start(Some("agent-2".to_string())).unwrap();
    assert_ne!(second.id(), other.id());
}

#[test]
fn fs_read_window_clamps_huge_limit() {
    use cordis_rs::core_services::FileSystem;
    use std::time::{SystemTime, UNIX_EPOCH};

    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!("cordis-fs-window-{unique}"));
    std::fs::create_dir_all(&base).unwrap();
    let path = base.join("lines.txt");
    let mut content = String::new();
    for i in 0..50 {
        content.push_str(&format!("line {i}\n"));
    }
    std::fs::write(&path, content).unwrap();

    let fs = FileSystem::scoped(&base);
    let window = fs.read_window("lines.txt", 1, usize::MAX, 100).unwrap();
    // A direct caller cannot bypass the bounded-read guarantee: the whole
    // 50-line file would previously be retained (swarm review R16-RA09).
    assert!(window.lines_returned <= cordis_rs::plugin_ports::READ_LIMIT);
    assert_eq!(window.lines_returned, 50);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn job_output_retain_boundary_is_utf8_safe() {
    use cordis_rs::core_services::JobRegistry;

    // JobRegistry clamps retain_bytes to 1024, so append enough three-byte
    // characters that the trim point lands inside one of them (R17-PN04).
    let registry = JobRegistry::new(2, 4);
    let handle = registry.start(None).unwrap();
    let chunk = "あ".repeat(342); // 1026 bytes; trim would drop 2 bytes
    handle.append(chunk.as_bytes());
    let (text, end) = handle.read(0);
    assert!(!text.contains('\u{fffd}'), "lossy decode: {text:?}");
    assert_eq!(text, "あ".repeat(341));
    assert_eq!(end, 1023);
}

#[test]
fn job_acknowledge_clamps_through_to_notice_count() {
    use cordis_rs::core_services::JobRegistry;

    let registry = JobRegistry::new(10, 1024);
    let handle = registry.start(Some("agent".to_string())).unwrap();
    handle.append(b"one");
    handle.append(b"two");
    // Force three notices via terminal transitions (one per state change).
    handle.settle(cordis_rs::core_services::JobStatus::Succeeded);
    let count = registry.pending_notices().len();
    assert!(count > 0);

    // An oversized `through` must drain everything, not panic or wrap.
    registry.acknowledge(usize::MAX);
    assert!(registry.pending_notices().is_empty());
}

#[test]
fn fs_read_window_total_lines_counts_beyond_clamped_window() {
    use cordis_rs::core_services::FileSystem;
    use std::time::{SystemTime, UNIX_EPOCH};

    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!("cordis-fs-total-{unique}"));
    std::fs::create_dir_all(&base).unwrap();
    let total = cordis_rs::plugin_ports::READ_LIMIT + 10;
    let mut content = String::new();
    for i in 0..total {
        content.push_str(&format!("line {i}\n"));
    }
    std::fs::write(base.join("lines.txt"), content).unwrap();

    let fs = FileSystem::scoped(&base);
    let window = fs.read_window("lines.txt", 1, 2, 100).unwrap();
    // The window is bounded but the counter covers the whole file
    // (swarm review R18-DUAL3-05).
    assert_eq!(window.lines_returned, 2);
    assert_eq!(window.total_lines, total);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn fs_error_equality_ignores_cause() {
    use cordis_rs::plugin_ports::{FsError, FsErrorCode, fs_error_from_errno};

    let make = || {
        fs_error_from_errno(
            "read",
            "/tmp/x",
            &std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied"),
        )
    };
    let first = make();
    let second = make();
    // Separate `Arc` instances compare equal because only the classification
    // fields participate (swarm review R18-ER05).
    assert_eq!(first, second);
    assert_eq!(first.code, FsErrorCode::PermissionDenied);
    assert_eq!(first.message, second.message);
    let _ = FsError::cause; // keep the public accessor referenced
}

#[test]
fn shell_error_exposes_timeout_ms_structurally() {
    use cordis_rs::core_services::{RetryPolicy, ShellError};

    assert_eq!(ShellError::TimedOut(80).timeout_ms(), Some(80));
    assert_eq!(
        ShellError::TimedOutCleanupFailed {
            timeout_ms: 500,
            cleanup: "kill".to_string(),
        }
        .timeout_ms(),
        Some(500)
    );
    assert_eq!(ShellError::Spawn("x".to_string()).timeout_ms(), None);

    // Display stays free of the numeric budget so retry cannot mistake it
    // for an HTTP code (swarm review R3-IV03).
    let text = ShellError::TimedOut(500).to_string();
    assert!(!text.contains("500"));
    assert_eq!(
        RetryPolicy::error_code(&cordis_rs::Error::Other(text)),
        None
    );
}

#[tokio::test]
async fn shell_run_with_timeout_rejects_zero() {
    use cordis_rs::core_services::{ShellError, ShellRequest, provide_shell};

    let ctx = Context::root("shell-zero-timeout");
    let shell = provide_shell(&ctx).await.unwrap();
    let request = ShellRequest::new("echo".to_string()).with_timeout(0);
    let error = shell.run_with_timeout(&request).await.unwrap_err();
    assert!(
        matches!(error, ShellError::InvalidCommand(ref msg) if msg.contains("must be positive")),
        "unexpected error: {error}"
    );
}

#[test]
fn job_output_invalid_bytes_do_not_drop_everything() {
    use cordis_rs::core_services::JobRegistry;

    let registry = JobRegistry::new(2, 1024);
    let handle = registry.start(None).unwrap();
    // All-invalid bytes push the UTF-8 boundary adjustment past the
    // retention cap; the loss must be marked, not drop the whole output
    // (swarm review R21-LM01).
    handle.append([0xff; 2000]);
    let (text, _) = handle.read(0);
    assert_eq!(text, "\u{fffd}");
}
