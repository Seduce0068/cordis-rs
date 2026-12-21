//! Approval flow, permissions, sandbox policy, hooks, and user-question tests.

use crate::support::TempDirGuard;
use cordis_rs::Context;
use cordis_rs::core_services::{ToolDefinition, ToolExecContext, ToolOutput, provide_tools};
use std::sync::Arc;

#[tokio::test]
async fn approval_fails_closed_and_honors_answerers() {
    use std::sync::Arc as StdArc;

    use cordis_rs::core_services::{
        ApprovalDecision, ApprovalError, ApprovalRequest, ApprovalService, provide_approval,
    };

    let ctx = Context::root("approval");
    let approval: ApprovalService = provide_approval(&ctx).await.unwrap();
    let req = ApprovalRequest::new("sandbox escalate", "allow danger-full-access?");

    // No answerer -> fail closed.
    assert!(matches!(
        approval.request(&req),
        Err(ApprovalError::Unavailable)
    ));

    let _d = approval.add_answerer(
        "test-answerer",
        StdArc::new(|req: &ApprovalRequest| {
            if req.action == "sandbox escalate" {
                Some(ApprovalDecision::Deny)
            } else {
                None
            }
        }),
    );
    let outcome = approval.request(&req).unwrap();
    assert_eq!(outcome.decision, ApprovalDecision::Deny);
    assert_eq!(outcome.answerer.as_deref(), Some("test-answerer"));
    assert_eq!(approval.answerer_names(), ["test-answerer"]);

    // A different action that no answerer handles fails closed again.
    let other = ApprovalRequest::new("other", "unhandled");
    assert!(matches!(
        approval.request(&other),
        Err(ApprovalError::Unavailable)
    ));
}

#[tokio::test]
async fn permission_presets_switch_both_knobs() {
    use cordis_rs::core_services::{
        ApprovalPolicy, PermissionPresets, Preset, SandboxMode, provide_permission_presets,
    };

    let ctx = Context::root("permission-presets");
    let presets: PermissionPresets = provide_permission_presets(&ctx).await.unwrap();
    assert_eq!(presets.names().len(), 3);

    let state = presets.switch("read-only").unwrap();
    assert_eq!(state.preset, Some(Preset::ReadOnly));
    assert_eq!(state.sandbox, SandboxMode::ReadOnly);
    assert_eq!(state.approval, ApprovalPolicy::Never);

    let state = presets.switch("danger-full-access").unwrap();
    assert_eq!(state.sandbox, SandboxMode::DangerFullAccess);
    assert_eq!(state.approval, ApprovalPolicy::Ask); // Auto-style preset asks

    assert!(presets.switch("unknown").is_err());
    assert_eq!(presets.current().sandbox, SandboxMode::DangerFullAccess);
}

#[tokio::test]
async fn approval_mode_never_denies_even_with_answerer() {
    use std::sync::Arc as StdArc;

    use cordis_rs::core_services::{
        ApprovalDecision, ApprovalMode, ApprovalRequest, provide_approval,
    };

    let ctx = Context::root("approval-mode");
    let approval = provide_approval(&ctx).await.unwrap();

    let _d = approval.add_answerer(
        "allow",
        StdArc::new(|_request| Some(ApprovalDecision::Allow)),
    );
    let request = ApprovalRequest::new("tool:bash", "run command");

    // Ask -> answerer allows.
    assert_eq!(approval.policy(), ApprovalMode::Ask);
    assert_eq!(
        approval.request(&request).unwrap().decision,
        ApprovalDecision::Allow
    );

    // Never -> answerer is bypassed and the request is denied.
    approval.set_policy(ApprovalMode::Never);
    let outcome = approval.request(&request).unwrap();
    assert_eq!(outcome.decision, ApprovalDecision::Deny);
    assert_eq!(outcome.answerer.as_deref(), Some("policy:never"));
}

#[tokio::test]
async fn hook_protocol_merges_most_restrictive_outcome() {
    use cordis_rs::core_services::{
        HookOutput, MergedDecision, is_match_all, matches, merge_hook_outputs,
    };

    let outputs = vec![
        HookOutput {
            decision: MergedDecision::Allow,
            reason: Some("looks fine".to_string()),
            stop: false,
            context: Some("ctx-a".to_string()),
        },
        HookOutput {
            decision: MergedDecision::Deny,
            reason: Some("blocked by policy".to_string()),
            stop: true,
            context: None,
        },
        HookOutput {
            decision: MergedDecision::Ask,
            reason: Some("please confirm".to_string()),
            stop: false,
            context: None,
        },
    ];
    let merged = merge_hook_outputs(&outputs);
    assert_eq!(merged.decision, MergedDecision::Deny);
    assert_eq!(merged.reasons, ["blocked by policy"]);
    assert!(merged.stop);
    assert_eq!(merged.contexts, ["ctx-a"]);

    assert!(merge_hook_outputs(&[]).decision == MergedDecision::None);
    assert!(is_match_all(None));
    assert!(is_match_all(Some("*")));
    assert!(matches(Some("*"), "anything", false));
    assert!(matches(Some("a|b"), "b", true));
    assert!(!matches(Some("a|b"), "c", true));
}

#[tokio::test]
async fn hook_protocol_regex_matcher_and_diagnostics() {
    use cordis_rs::core_services::{matcher_diagnostic, matches};

    // Unanchored regex matching.
    assert!(matches(Some("PreToolUse|Bash"), "tool:Bash", false));
    assert!(!matches(Some("^Bash$"), "tool:Bash", false));
    assert!(matches(Some("^tool:Bash$"), "tool:Bash", false));

    // Invalid regexes are non-matches at runtime but diagnosed at config load.
    assert!(!matches(Some("["), "anything", false));
    assert!(matcher_diagnostic(Some("["), false).is_some());
    assert!(matcher_diagnostic(Some("^tool:.*$"), false).is_none());
    assert!(matcher_diagnostic(None, false).is_none());
    assert!(matcher_diagnostic(Some("*"), false).is_none());

    // Literal mode accepts any pattern without regex validation.
    assert!(matcher_diagnostic(Some("["), true).is_none());
}

#[tokio::test]
async fn security_hardening_for_credentials_and_loader_paths() {
    use cordis_rs::core_services::{ResolvedCredential, credential_ref, provide_credentials};
    use cordis_rs::loader::{Composition, VarTable};

    // Debug output must never expose the secret value.
    let resolved = ResolvedCredential {
        value: "super-secret-key".to_string(),
        source: "env".to_string(),
    };
    let debug = format!("{resolved:?}");
    assert!(!debug.contains("super-secret-key"));
    assert!(debug.contains("<redacted>"));

    let ctx = Context::root("security-hardening");
    let provider = provide_credentials(&ctx).await.unwrap();
    assert!(
        provider
            .resolve(&credential_ref("$MISSING").unwrap())
            .is_none()
    );

    // dshHomePath rejects traversal and absolute paths.
    let vars = VarTable::new().with_home_path("/home/dsh");
    let bad = r#"
entries:
  - id: t
    plugin: demo/x
    config:
      p: !!js dshHomePath('../../etc/passwd')
"#;
    assert!(Composition::parse_with_vars(bad, &vars).is_err());
    let absolute = r#"
entries:
  - id: t
    plugin: demo/x
    config:
      p: !!js dshHomePath('/etc/passwd')
"#;
    assert!(Composition::parse_with_vars(absolute, &vars).is_err());
}

#[tokio::test]
async fn sandbox_policy_resolves_explicit_session_and_default_modes() {
    use cordis_rs::core_services::{SandboxMode, Session, provide_sessions};
    use cordis_rs::plugin_ports::{
        SANDBOX_INVALID_ROOT, SandboxPolicyConfig, mount_sandbox_policy, render_policy_context,
    };
    use std::path::PathBuf;

    let ctx = Context::root("sandbox-policy");
    provide_sessions(&ctx).await.unwrap();
    let config = SandboxPolicyConfig {
        mode: SandboxMode::ReadOnly,
        workspace_root: PathBuf::from("/work"),
        additional_writable_roots: vec![PathBuf::from("/tmp")],
    };
    let service = mount_sandbox_policy(&ctx, config).await.unwrap();
    assert!(
        ctx.get::<cordis_rs::plugin_ports::SandboxPolicyService>("sandboxPolicy")
            .is_some()
    );

    // Default is read-only (fail-safe).
    let resolved = service.resolve(None, None);
    assert_eq!(resolved.mode, SandboxMode::ReadOnly);
    assert_eq!(resolved.workspace_root, PathBuf::from("/work"));

    // Explicit override wins over the session projection.
    let session = Session::new("s1", Some("/work/repo".to_string()));
    session.append(
        "sandbox/mode",
        serde_json::json!({ "mode": "workspace-write" }),
    );
    assert_eq!(
        service.override_of(&session),
        Some(SandboxMode::WorkspaceWrite)
    );
    assert_eq!(
        service.resolve(Some(&session), None).mode,
        SandboxMode::WorkspaceWrite
    );
    assert_eq!(
        service
            .resolve(Some(&session), Some(SandboxMode::DangerFullAccess))
            .mode,
        SandboxMode::DangerFullAccess
    );
    assert_eq!(
        service.resolve(Some(&session), None).workspace_root,
        PathBuf::from("/work/repo")
    );

    // Writable root registration and disposal.
    let d = service
        .register_writable_root(PathBuf::from("/extra"))
        .unwrap();
    assert_eq!(
        service.resolve(None, None).additional_writable_roots.len(),
        2
    );
    assert!(
        service
            .register_writable_root(PathBuf::from("relative"))
            .is_err()
    );
    d.dispose().await.unwrap();
    assert_eq!(
        service.resolve(None, None).additional_writable_roots.len(),
        1
    );

    // Context rendering covers all three modes.
    assert!(render_policy_context(&resolved).contains("read-only"));
    assert!(
        render_policy_context(&service.resolve(Some(&session), None)).contains("workspace-write")
    );
    assert_eq!(SANDBOX_INVALID_ROOT, "SANDBOX_INVALID_ROOT");
}

#[tokio::test]
async fn user_questions_phase1_validates_and_routes_answers() {
    use cordis_rs::core_services::{provide_sessions, provide_tools};
    use cordis_rs::plugin_ports::{
        Answer, AskQuestion, AskRequest, UserQuestionError, mount_user_questions,
    };

    let ctx = Context::root("user-questions");
    provide_sessions(&ctx).await.unwrap();
    provide_tools(&ctx).await.unwrap();
    let service = mount_user_questions(&ctx).await.unwrap();

    // An empty question list is rejected before dispatch.
    assert_eq!(
        service
            .ask(
                AskRequest {
                    questions: Vec::new(),
                    agent: None
                },
                false
            )
            .await,
        Err(UserQuestionError::EmptyQuestions)
    );
    assert_eq!(
        service
            .ask(
                AskRequest {
                    questions: vec![],
                    agent: None
                },
                true
            )
            .await,
        Err(UserQuestionError::AskAborted)
    );

    let request = AskRequest {
        questions: vec![AskQuestion {
            id: "q1".to_string(),
            question: "Proceed?".to_string(),
            header: None,
            options: Vec::new(),
            multi_select: false,
        }],
        agent: None,
    };

    // No answerer -> NO_PROVIDER.
    assert_eq!(
        service.ask(request.clone(), false).await,
        Err(UserQuestionError::NoProvider)
    );

    // A registered answerer supplies the answer through the waterfall seam.
    let _disposer = service.on_answerer(|shared, _next| {
        let shared = shared.clone();
        Box::pin(async move {
            let agent = shared.lock().expect("ask request poisoned").agent.clone();
            Ok(Answer {
                answers: vec![cordis_rs::plugin_ports::AnswerItem {
                    id: "q1".to_string(),
                    selected: vec![agent.unwrap_or_else(|| String::from("anonymous"))],
                    custom: None,
                }],
            })
        })
    });
    let answer = service.ask(request, false).await.unwrap();
    assert_eq!(answer.answers[0].id, "q1");

    // Phase 2 APIs are intentionally absent; projection fold still tracks state.
    let session = cordis_rs::core_services::Session::new("uq", None);
    session.append(
        "user/question-asked",
        serde_json::json!({ "call_id": "c1" }),
    );
    let folded =
        cordis_rs::plugin_ports::user_questions_fold(serde_json::Value::Null, &session.events()[0]);
    assert_eq!(folded["c1"], "open");
}

#[tokio::test]
async fn hook_deny_middleware_blocks_tool_execution() {
    use cordis_rs::core_services::{
        ToolDefinition, ToolError, hook_deny_middleware, provide_tools,
    };
    use cordis_rs::plugin_ports::HookEffect;
    use std::sync::Arc;

    let (registry, pipeline) = provide_tools(&Context::root("hook-deny")).await.unwrap();
    pipeline.allow_unapproved();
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

    // No middleware: tool runs.
    assert!(
        pipeline
            .run(&registry, "guarded", serde_json::json!({}), context.clone())
            .await
            .is_ok()
    );

    // Opt-in hook deny blocks execution with a "blocked" diagnostic.
    let deny_disposer =
        pipeline.use_middleware(hook_deny_middleware(HookEffect::Reject("policy".into())));
    let error = pipeline
        .run(&registry, "guarded", serde_json::json!({}), context.clone())
        .await
        .unwrap_err();
    assert!(matches!(error, ToolError::Execution(_)));
    assert!(error.to_string().contains("blocked by hook"));

    // Proceed delegates to the inner tool once the deny middleware is removed.
    deny_disposer.dispose().await.unwrap();
    let _disposer2 = pipeline.use_middleware(hook_deny_middleware(HookEffect::Proceed));
    assert!(
        pipeline
            .run(&registry, "guarded", serde_json::json!({}), context)
            .await
            .is_ok()
    );
}

#[test]
fn user_approval_normalization_is_fail_closed() {
    use cordis_rs::core_services::{ApprovalDecision, ApprovalError, ApprovalOutcome};
    use cordis_rs::plugin_ports::{normalize_approval_outcome, outcome_label};

    let allow = ApprovalOutcome {
        decision: ApprovalDecision::Allow,
        answerer: None,
    };
    let deny = ApprovalOutcome {
        decision: ApprovalDecision::Deny,
        answerer: None,
    };

    assert_eq!(
        normalize_approval_outcome(Ok(allow)),
        ApprovalDecision::Allow
    );
    // Explicit deny, unavailable and cancelled all collapse to Deny.
    assert_eq!(normalize_approval_outcome(Ok(deny)), ApprovalDecision::Deny);
    assert_eq!(
        normalize_approval_outcome(Err(ApprovalError::Unavailable)),
        ApprovalDecision::Deny
    );
    assert_eq!(
        normalize_approval_outcome(Err(ApprovalError::Cancelled)),
        ApprovalDecision::Deny
    );
    assert_eq!(outcome_label(ApprovalDecision::Allow), "allowed-once");
    assert_eq!(outcome_label(ApprovalDecision::Deny), "rejected");
}

#[tokio::test]
async fn sandbox_policy_middleware_blocks_writes_in_read_only() {
    use cordis_rs::core_services::{
        SandboxMode, ToolDefinition, ToolError, ToolOutput, provide_sessions, provide_tools,
    };
    use cordis_rs::plugin_ports::{
        SandboxPolicyConfig, is_write_tool, mount_sandbox_policy, sandbox_policy_middleware,
    };
    use std::sync::Arc;

    let ok_output = || ToolOutput {
        content: serde_json::json!({"ok": true}),
        rendered: vec!["ok".to_string()],
    };

    let ctx = Context::root("sandbox-gate");
    provide_sessions(&ctx).await.unwrap();
    let (registry, pipeline) = provide_tools(&ctx).await.unwrap();
    pipeline.allow_unapproved();
    for name in ["bash", "read"] {
        let handler_output = ok_output();
        registry.register(ToolDefinition::new(
            name,
            "tool",
            Arc::new(move |_args, _exec| {
                let output = handler_output.clone();
                Box::pin(async move { Ok(output) })
            }),
        ));
    }
    let exec = cordis_rs::core_services::ToolExecContext::agent("a");

    // No gate installed: both tools run (approval explicitly opted out above).
    assert!(
        pipeline
            .run(&registry, "bash", serde_json::json!({}), exec.clone())
            .await
            .is_ok()
    );

    // ReadOnly policy blocks the write tool, allows the read tool.
    let config = SandboxPolicyConfig {
        mode: SandboxMode::ReadOnly,
        ..Default::default()
    };
    let config_ctx = Context::root("sandbox-config");
    provide_sessions(&config_ctx).await.unwrap();
    let service = mount_sandbox_policy(&config_ctx, config).await.unwrap();
    let resolved = service.resolve(None, None);
    let _write_gate = pipeline.use_middleware(sandbox_policy_middleware(resolved.clone()));
    let error = pipeline
        .run(&registry, "bash", serde_json::json!({}), exec.clone())
        .await
        .unwrap_err();
    assert!(matches!(error, ToolError::Execution(_)));
    assert!(error.to_string().contains("blocked"));
    // ReadOnly blocks every tool at the pipeline level (phase-1 fail-safe).
    assert!(
        pipeline
            .run(&registry, "read", serde_json::json!({}), exec)
            .await
            .is_err()
    );

    // WorkspaceWrite allows writes; is_write_tool is fail-safe.
    assert!(is_write_tool("bash"));
    assert!(!is_write_tool("read"));
    let writable = service.resolve(None, Some(SandboxMode::WorkspaceWrite));
    let (_, pipeline2) = provide_tools(&Context::root("sandbox-allow"))
        .await
        .unwrap();
    pipeline2.allow_unapproved();
    let _gate2 = pipeline2.use_middleware(sandbox_policy_middleware(writable));
    assert!(
        pipeline2
            .run(
                &registry,
                "bash",
                serde_json::json!({}),
                cordis_rs::core_services::ToolExecContext::agent("a")
            )
            .await
            .is_ok()
    );
}

#[test]
fn sandbox_write_path_check_confines_to_workspace() {
    use cordis_rs::core_services::SandboxMode;
    use cordis_rs::plugin_ports::{
        ResolvedPolicy, SandboxRoots, SandboxWriteDenial, check_write_path,
    };
    use std::path::Path;

    let guard = TempDirGuard::new("sandbox-write-check");
    let workspace = guard.path().join("workspace");
    let outside = guard.path().join("outside");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret.txt"), "x").unwrap();

    let policy = ResolvedPolicy {
        mode: SandboxMode::WorkspaceWrite,
        workspace_root: workspace.clone(),
        additional_writable_roots: Vec::new(),
        session_id: None,
    };
    let roots = SandboxRoots::from_policy(&policy);

    // Normal case: existing and not-yet-created files under the root, plus the
    // workspace root itself.
    assert!(check_write_path(&roots, &workspace, &workspace.join("ok.txt")).is_ok());
    assert!(check_write_path(&roots, &workspace, Path::new("nested/new.txt")).is_ok());
    assert!(check_write_path(&roots, &workspace, &workspace).is_ok());

    // `..` traversal is rejected even when it would lexically stay inside.
    assert_eq!(
        check_write_path(&roots, &workspace, Path::new("../outside/secret.txt")),
        Err(SandboxWriteDenial::ParentTraversal)
    );
    assert_eq!(
        check_write_path(&roots, &workspace, Path::new("a/../../outside/secret.txt")),
        Err(SandboxWriteDenial::ParentTraversal)
    );

    // An absolute path outside the workspace root is rejected.
    assert_eq!(
        check_write_path(&roots, &workspace, &outside.join("secret.txt")),
        Err(SandboxWriteDenial::OutsideRoot)
    );

    // Symlinks that resolve outside the root are rejected, both for a directory
    // and a single file.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, workspace.join("link-dir")).unwrap();
        std::os::unix::fs::symlink(outside.join("secret.txt"), workspace.join("link-file"))
            .unwrap();
        assert_eq!(
            check_write_path(&roots, &workspace, Path::new("link-dir/secret.txt")),
            Err(SandboxWriteDenial::OutsideRoot)
        );
        assert_eq!(
            check_write_path(&roots, &workspace, Path::new("link-file")),
            Err(SandboxWriteDenial::OutsideRoot)
        );
        // Dangling symlinks pointing to not-yet-existing targets outside the root
        // must fail closed rather than lexically resolving inside the workspace.
        std::os::unix::fs::symlink(outside.join("new.txt"), workspace.join("dangling-file"))
            .unwrap();
        std::os::unix::fs::symlink(outside.join("new-dir"), workspace.join("dangling-dir"))
            .unwrap();
        assert_eq!(
            check_write_path(&roots, &workspace, Path::new("dangling-file")),
            Err(SandboxWriteDenial::Unresolvable)
        );
        assert_eq!(
            check_write_path(&roots, &workspace, Path::new("dangling-dir/pwned.txt")),
            Err(SandboxWriteDenial::Unresolvable)
        );
    }

    // Additional registrable roots widen the boundary explicitly.
    let widened = ResolvedPolicy {
        additional_writable_roots: vec![outside.clone()],
        ..policy
    };
    let roots = SandboxRoots::from_policy(&widened);
    assert!(check_write_path(&roots, &workspace, &outside.join("secret.txt")).is_ok());
}

#[tokio::test]
async fn sandbox_workspace_write_middleware_blocks_escaping_paths() {
    use cordis_rs::core_services::{SandboxMode, provide_sessions};
    use cordis_rs::plugin_ports::{
        SandboxPolicyConfig, WORKSPACE_WRITE_PATH_MARKER, mount_sandbox_policy,
        sandbox_policy_middleware,
    };

    let guard = TempDirGuard::new("sandbox-write-mw");
    let workspace = guard.path().join("workspace");
    let outside = guard.path().join("outside");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret.txt"), "x").unwrap();

    let ctx = Context::root("sandbox-write-mw");
    provide_sessions(&ctx).await.unwrap();
    let (registry, pipeline) = provide_tools(&ctx).await.unwrap();
    pipeline.allow_unapproved();
    registry.register(ToolDefinition::new(
        "write",
        "write a file",
        Arc::new(|_args, _exec| Box::pin(async { Ok(ToolOutput::text("written")) })),
    ));

    let config_ctx = Context::root("sandbox-write-mw-config");
    provide_sessions(&config_ctx).await.unwrap();
    let service = mount_sandbox_policy(
        &config_ctx,
        SandboxPolicyConfig {
            mode: SandboxMode::WorkspaceWrite,
            workspace_root: workspace.clone(),
            additional_writable_roots: Vec::new(),
        },
    )
    .await
    .unwrap();
    let _gate = pipeline.use_middleware(sandbox_policy_middleware(service.resolve(None, None)));
    let exec = ToolExecContext::agent("a");

    // In-workspace writes pass, including the workspace root itself.
    for target in [
        workspace.join("ok.txt").display().to_string(),
        workspace.display().to_string(),
    ] {
        assert!(
            pipeline
                .run(
                    &registry,
                    "write",
                    serde_json::json!({ "file_path": target }),
                    exec.clone()
                )
                .await
                .is_ok()
        );
    }

    // `..`, absolute escapes and symlinked escapes are rejected fail-closed.
    let mut escapes = vec![
        "../outside/secret.txt".to_string(),
        outside.join("secret.txt").display().to_string(),
    ];
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, workspace.join("link-dir")).unwrap();
        escapes.push("link-dir/secret.txt".to_string());
    }
    for target in escapes {
        let error = pipeline
            .run(
                &registry,
                "write",
                serde_json::json!({ "file_path": target }),
                exec.clone(),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains(WORKSPACE_WRITE_PATH_MARKER));
    }

    // The bash `workdir` argument is checked the same way.
    registry.register(ToolDefinition::new(
        "bash",
        "run a command",
        Arc::new(|_args, _exec| Box::pin(async { Ok(ToolOutput::text("ran")) })),
    ));
    let error = pipeline
        .run(
            &registry,
            "bash",
            serde_json::json!({ "command": "true", "workdir": outside.display().to_string() }),
            exec,
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains(WORKSPACE_WRITE_PATH_MARKER));
}

#[tokio::test]
async fn install_default_controls_enables_fail_closed_and_sandbox_gate() {
    use cordis_rs::core_services::{
        SandboxMode, ToolDefinition, ToolError, provide_sessions, provide_tools,
    };
    use cordis_rs::plugin_ports::{SandboxPolicyConfig, mount_sandbox_policy};
    use std::sync::Arc;

    let ctx = Context::root("default-controls");
    provide_sessions(&ctx).await.unwrap();
    let (registry, pipeline) = provide_tools(&ctx).await.unwrap();
    pipeline.allow_unapproved();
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
    let exec = cordis_rs::core_services::ToolExecContext::agent("a");

    // Before installing controls the tool runs (fail-open default).
    assert!(
        pipeline
            .run(&registry, "guarded", serde_json::json!({}), exec.clone())
            .await
            .is_ok()
    );

    let policy_ctx = Context::root("control-policy");
    provide_sessions(&policy_ctx).await.unwrap();
    let policy_service = mount_sandbox_policy(
        &policy_ctx,
        SandboxPolicyConfig {
            mode: SandboxMode::WorkspaceWrite,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let policy = policy_service.resolve(None, None);
    let _disposers = pipeline.install_default_controls(None, policy);

    // With controls installed and no approval answerer, execution is denied.
    let error = pipeline
        .run(&registry, "guarded", serde_json::json!({}), exec)
        .await
        .unwrap_err();
    assert!(matches!(error, ToolError::Execution(_)));
    assert!(error.to_string().contains("blocked"));
}

#[test]
fn emit_errors_keeps_message_and_exposes_details_and_source() {
    use cordis_rs::EmitErrors;
    use std::error::Error as _;

    let errors = EmitErrors(vec![
        cordis_rs::Error::Other("first".to_string()),
        cordis_rs::Error::Other("second".to_string()),
    ]);
    // Established Display message is unchanged.
    assert_eq!(errors.to_string(), "2 listener error(s)");
    // Details expose per-listener failures for diagnostics.
    let details = errors.details();
    assert!(details.contains("1:") && details.contains("first"));
    assert!(details.contains("2:") && details.contains("second"));
    // source() returns the first failure (Rust's source() is single-valued).
    assert_eq!(errors.source().unwrap().to_string(), "first");
}

#[test]
fn deepseek_base_url_validation_blocks_credential_exfiltration() {
    use cordis_rs::core_services::StreamChunk;
    use cordis_rs::plugin_ports::{
        DeepSeekConfig, FakeTransport, HttpResponse, handler_with_transport,
    };
    use futures::StreamExt;

    let request = cordis_rs::core_services::LlmRequest {
        model: "deepseek-chat".to_string(),
        messages: vec![cordis_rs::core_services::ChatMessage::user("hello")],
    };

    // Default official URL still works.
    let transport = FakeTransport::new();
    transport.push_response(HttpResponse::ok("ok"));
    let config = DeepSeekConfig::default();
    assert!(
        config
            .validated_endpoint()
            .unwrap()
            .starts_with("https://api.deepseek.com/")
    );
    let handler = handler_with_transport(&config, "secret", std::sync::Arc::new(transport.clone()));
    let chunks: Vec<_> =
        futures::executor::block_on(async { handler(request.clone()).collect().await });
    assert!(
        chunks
            .iter()
            .any(|c| matches!(c, StreamChunk::Text(t) if t == "ok"))
    );
    assert_eq!(transport.requests().len(), 1);

    // Hostile URLs are rejected before the key is attached: no transport call.
    for base in [
        "http://api.deepseek.com",
        "https://evil.com",
        "https://api.deepseek.com@evil.com",
        "https://api.deepseek.com.evil.com",
        "https://api.deepseek.com\r\nX-Injected: 1",
        " https://api.deepseek.com",
    ] {
        let config = DeepSeekConfig {
            base_url: base.to_string(),
            ..Default::default()
        };
        assert!(config.validated_endpoint().is_err(), "must reject {base}");
        let transport = FakeTransport::new();
        transport.push_response(HttpResponse::ok("should not be used"));
        let handler =
            handler_with_transport(&config, "secret", std::sync::Arc::new(transport.clone()));
        let chunks: Vec<_> =
            futures::executor::block_on(async { handler(request.clone()).collect().await });
        assert!(chunks.iter().any(|c| matches!(c, StreamChunk::Error(_))));
        assert!(transport.requests().is_empty(), "no request to {base}");
    }

    // Empty, whitespace, or CRLF-injected API keys are rejected before transport dispatch.
    for bad_key in [
        "",
        "   ",
        "sk-test\r\nX-Injected: 1",
        "sk-test\n",
        "sk test",
    ] {
        let transport = FakeTransport::new();
        transport.push_response(HttpResponse::ok("should not be used"));
        let handler = handler_with_transport(
            &DeepSeekConfig::default(),
            bad_key,
            std::sync::Arc::new(transport.clone()),
        );
        let chunks: Vec<_> =
            futures::executor::block_on(async { handler(request.clone()).collect().await });
        assert!(
            chunks.iter().any(|c| matches!(c, StreamChunk::Error(_))),
            "must reject bad api_key {bad_key:?}"
        );
        assert!(
            transport.requests().is_empty(),
            "no request for bad api_key {bad_key:?}"
        );
    }
}

#[test]
fn approval_request_details_reach_answerer() {
    use cordis_rs::core_services::{ApprovalDecision, ApprovalRequest};
    use std::sync::Arc as StdArc;

    // details is builder-only; existing new() callers stay unchanged (ADR-012).
    let plain = ApprovalRequest::new("tool:bash", "Execute tool bash");
    assert_eq!(plain.details(), None);
    let with =
        ApprovalRequest::new("tool:bash", "Execute tool bash").with_details("echo 'hello\\nworld'");
    assert_eq!(with.details(), Some("echo 'hello\\nworld'"));

    // An answerer can inspect the command text to decide.
    let seen = StdArc::new(std::sync::Mutex::new(String::new()));
    let seen_clone = seen.clone();
    let answerer = move |request: &ApprovalRequest| {
        if let Some(command) = request.details() {
            *seen_clone.lock().unwrap() = command.to_string();
            if command.contains("rm -rf") {
                return Some(ApprovalDecision::Deny);
            }
        }
        Some(ApprovalDecision::Allow)
    };
    assert_eq!(answerer(&with), Some(ApprovalDecision::Allow));
    assert_eq!(seen.lock().unwrap().as_str(), "echo 'hello\\nworld'");
    let dangerous = ApprovalRequest::new("tool:bash", "s").with_details("rm -rf /");
    assert_eq!(answerer(&dangerous), Some(ApprovalDecision::Deny));
}

#[test]
fn user_question_error_codes_cover_all_reserved_variants() {
    use cordis_rs::plugin_ports::UserQuestionError;

    // Reserved phase-2 variants must keep their upstream code strings for
    // public API stability (swarm review R2-ER06).
    let codes = [
        UserQuestionError::NoProvider,
        UserQuestionError::AskAborted,
        UserQuestionError::CallerNotLive,
        UserQuestionError::DelegatedCaller,
        UserQuestionError::BadIntent,
        UserQuestionError::EmptyQuestions,
        UserQuestionError::BadAnswer,
        UserQuestionError::ReplyQueued,
        UserQuestionError::ProviderError,
    ]
    .map(|variant| variant.code());
    assert_eq!(codes.len(), 9);
    assert!(codes.iter().all(|code| !code.is_empty()));
    assert!(codes.iter().all(|code| *code == code.trim()));
}

#[test]
fn permission_presets_try_register_rejects_builtin_names() {
    use cordis_rs::core_services::{ApprovalPolicy, PermissionPresets, PresetSpec, SandboxMode};

    let registry = PermissionPresets::default();
    let spec = PresetSpec {
        sandbox: SandboxMode::DangerFullAccess,
        approval: ApprovalPolicy::Never,
        label: None,
        description: None,
    };

    assert!(registry.try_register("read-only", spec.clone()).is_err());
    assert!(registry.try_register("auto", spec).is_ok());

    // Legacy register still overwrites (backward compatibility).
    registry.register(
        "read-only",
        PresetSpec {
            sandbox: SandboxMode::DangerFullAccess,
            approval: ApprovalPolicy::Never,
            label: None,
            description: None,
        },
    );
    assert!(registry.current().preset.is_none());
}

#[test]
fn approval_request_carries_agent_and_call_id_without_changing_defaults() {
    use cordis_rs::core_services::ApprovalRequest;

    let plain = ApprovalRequest::new("run", "description");
    assert!(plain.agent().is_none());
    assert!(plain.call_id().is_none());

    let correlated = ApprovalRequest::new("run", "description")
        .with_details("ls -la")
        .with_agent("agent-1")
        .with_call_id("call-42");
    assert_eq!(correlated.agent(), Some("agent-1"));
    assert_eq!(correlated.call_id(), Some("call-42"));
    assert_eq!(correlated.details(), Some("ls -la"));
}

#[test]
fn sandbox_escalation_helper_enforces_strictly_wider_and_justification() {
    use cordis_rs::core_services::SandboxMode;
    use cordis_rs::plugin_ports::{EscalationDenial, escalate};

    assert_eq!(
        escalate(
            SandboxMode::ReadOnly,
            SandboxMode::WorkspaceWrite,
            "needs repo edits"
        ),
        Ok(SandboxMode::WorkspaceWrite)
    );
    assert_eq!(
        escalate(SandboxMode::ReadOnly, SandboxMode::ReadOnly, "same level"),
        Err(EscalationDenial::NotWider {
            current: SandboxMode::ReadOnly,
            requested: SandboxMode::ReadOnly,
        })
    );
    assert_eq!(
        escalate(
            SandboxMode::DangerFullAccess,
            SandboxMode::ReadOnly,
            "narrower"
        ),
        Err(EscalationDenial::NotWider {
            current: SandboxMode::DangerFullAccess,
            requested: SandboxMode::ReadOnly,
        })
    );
    assert_eq!(
        escalate(SandboxMode::ReadOnly, SandboxMode::DangerFullAccess, "   "),
        Err(EscalationDenial::NoJustification)
    );
    let denial = EscalationDenial::NoJustification.to_string();
    assert!(denial.starts_with("SANDBOX_ESCALATION_DENIED:"));
    assert!(!denial.chars().any(|c| c.is_ascii_digit()));
}

#[test]
fn domain_errors_expose_stable_category_without_breaking_other() {
    use cordis_rs::Error;
    use cordis_rs::core_services::{RetryPolicy, ShellError};

    // Existing Other construction remains intact.
    assert_eq!(Error::Other("boom".to_string()).to_string(), "boom");

    let shell: Error = ShellError::InvalidCommand("rm -rf /".to_string()).into();
    match &shell {
        Error::Domain(domain, _) => assert_eq!(*domain, "shell"),
        other => panic!("expected Domain, got {other:?}"),
    }
    assert!(shell.to_string().starts_with("shell: "));

    // Domain errors must not be misread as HTTP codes by retry.
    assert_eq!(RetryPolicy::error_code(&shell), None);
}

#[tokio::test]
async fn approval_with_session_records_audit_pair() {
    use cordis_rs::core_services::{ApprovalDecision, ApprovalRequest, ApprovalService, Session};

    let session = Session::new("approval-audit", None);
    let approval = ApprovalService::new().with_session(session.clone());
    let _answerer = approval.add_answerer(
        "tester",
        std::sync::Arc::new(|_req: &ApprovalRequest| Some(ApprovalDecision::Allow)),
    );

    let outcome = approval.request(&ApprovalRequest::new("run", "allow command?"));
    assert!(outcome.is_ok());

    let events = session.events();
    let asked = events
        .iter()
        .find(|event| event.event_type == "approval/asked")
        .expect("asked audit event");
    let decided = events
        .iter()
        .find(|event| event.event_type == "approval/decided")
        .expect("decided audit event");
    assert_eq!(decided.data["asked_seq"], asked.seq);

    // Hosts using the plain service still get no audit (backward compat).
    let plain = ApprovalService::new();
    let _plain_answerer = plain.add_answerer(
        "tester",
        std::sync::Arc::new(|_req: &ApprovalRequest| Some(ApprovalDecision::Allow)),
    );
    plain
        .request(&ApprovalRequest::new("run", "no audit"))
        .unwrap();
    // No session attached means no audit path; request still succeeds.
}

#[test]
fn domain_errors_implement_std_error() {
    fn assert_std_error<T: std::error::Error>() {}

    assert_std_error::<cordis_rs::core_services::StorageError>();
    assert_std_error::<cordis_rs::core_services::GoalError>();
    assert_std_error::<cordis_rs::core_services::AgentError>();
    assert_std_error::<cordis_rs::core_services::SubagentError>();
    assert_std_error::<cordis_rs::core_services::WorkspaceError>();
    assert_std_error::<cordis_rs::core_services::ScheduleError>();
}

#[test]
fn preset_spec_optional_metadata_is_accepted() {
    use cordis_rs::core_services::{ApprovalPolicy, PermissionPresets, PresetSpec, SandboxMode};

    let presets = PermissionPresets::default();
    let spec = PresetSpec {
        sandbox: SandboxMode::ReadOnly,
        approval: ApprovalPolicy::Never,
        label: None,
        description: None,
    };
    // `label`/`description` are optional metadata; no content validation is
    // needed because the enums already guarantee their value domain
    // (swarm review R18-BD03).
    assert!(presets.try_register("custom", spec).is_ok());
}

#[test]
fn user_question_wire_fields_are_required_unless_optional() {
    use cordis_rs::plugin_ports::Answer;

    // `answers` is required; omitting it must fail rather than default.
    let missing = serde_json::json!({});
    assert!(serde_json::from_value::<Answer>(missing).is_err());
    let valid = serde_json::json!({ "answers": [] });
    assert!(serde_json::from_value::<Answer>(valid).is_ok());
}

#[test]
fn ask_question_accepts_minimal_wire_payload() {
    use cordis_rs::plugin_ports::AskRequest;

    // The minimal payload defaults `options` to [] and `multi_select` to
    // false, so it reaches the provider waterfall instead of failing decode
    // (swarm review R20-DUAL5-02).
    let request: AskRequest = serde_json::from_value(serde_json::json!({
        "questions": [{ "id": "q1", "question": "Pick one" }]
    }))
    .unwrap();
    assert_eq!(request.questions.len(), 1);
    assert!(request.questions[0].options.is_empty());
    assert!(!request.questions[0].multi_select);
}

#[tokio::test]
async fn approval_duplicate_answerer_names_are_allowed() {
    use cordis_rs::core_services::{
        ApprovalDecision, ApprovalMode, ApprovalRequest, ApprovalService,
    };
    use std::sync::Arc;

    let approval = ApprovalService::default();
    approval.set_policy(ApprovalMode::Ask);
    let first = approval.add_answerer("dup", Arc::new(|_| Some(ApprovalDecision::Deny)));
    let second = approval.add_answerer("dup", Arc::new(|_| Some(ApprovalDecision::Allow)));
    // Later registration is asked first regardless of the shared name
    // (swarm review R20-ID07).
    let outcome = approval
        .request(&ApprovalRequest::new("test", "description"))
        .unwrap();
    assert_eq!(outcome.decision, ApprovalDecision::Allow);
    second.dispose().await.unwrap();
    let outcome = approval
        .request(&ApprovalRequest::new("test", "description"))
        .unwrap();
    assert_eq!(outcome.decision, ApprovalDecision::Deny);
    first.dispose().await.unwrap();
}

#[test]
fn user_question_wire_structs_ignore_unknown_fields() {
    use cordis_rs::plugin_ports::Answer;

    let with_extra = serde_json::json!({
        "answers": [{ "id": "q1", "selected": [], "custom": null, "debug": 1 }],
        "extra_top_level": "ignored"
    });
    let answer: Answer = serde_json::from_value(with_extra).unwrap();
    assert_eq!(answer.answers.len(), 1);
    assert_eq!(answer.answers[0].id, "q1");
}

#[tokio::test]
async fn approval_audit_sanitizes_answerer_name() {
    use cordis_rs::core_services::{ApprovalDecision, ApprovalRequest, ApprovalService, Session};

    let session = Session::new("approval-audit-control", None);
    let approval = ApprovalService::new().with_session(session.clone());
    let _answerer = approval.add_answerer(
        "ev\nil\u{1b}[31m",
        std::sync::Arc::new(|_req: &ApprovalRequest| Some(ApprovalDecision::Allow)),
    );
    approval
        .request(&ApprovalRequest::new("run", "allow command?"))
        .unwrap();

    let decided = session
        .events()
        .into_iter()
        .find(|event| event.event_type == "approval/decided")
        .expect("decided audit event");
    let name = decided.data["answerer"].as_str().unwrap();
    // Control characters are stripped so one audit event stays on one line
    // (swarm review R21-CTL01).
    assert!(!name.chars().any(|ch| ch.is_control()));
    assert_eq!(name, "evil[31m");
}
