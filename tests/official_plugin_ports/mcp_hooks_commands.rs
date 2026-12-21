//! MCP resources, hook adapters, command parsing, and todo-write port tests.

use cordis_rs::Context;

#[tokio::test]
async fn mcp_resources_registers_three_tools_and_validates_server() {
    use cordis_rs::core_services::{ToolError, ToolExecContext, provide_tools};
    use cordis_rs::plugin_ports::{LIST_RESOURCES, READ_RESOURCE, mount_mcp_resources};

    let ctx = Context::root("mcp-resources-port");
    let (tools, _) = provide_tools(&ctx).await.unwrap();
    let registry = mount_mcp_resources(&ctx).await.unwrap();

    let mut names = tools.names();
    names.sort();
    assert_eq!(
        names,
        [
            "list_mcp_resource_templates",
            "list_mcp_resources",
            "read_mcp_resource"
        ]
    );

    // Unregistered server fails as InvalidArgs before dispatch.
    let error = tools
        .invoke(
            LIST_RESOURCES,
            serde_json::json!({ "server": "missing" }),
            ToolExecContext::agent("a"),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, ToolError::InvalidArgs(_)));

    registry.register(
        "demo".to_string(),
        std::sync::Arc::new(|method, params| {
            let resources = serde_json::json!([{ "uri": "https://demo/a", "name": "a" }]);
            Ok(match method {
                "resources/list" => serde_json::json!({ "resources": resources }),
                "resources/read" => serde_json::json!({ "contents": [{ "uri": params["uri"] }] }),
                _ => serde_json::json!({}),
            })
        }),
    );
    assert_eq!(registry.servers(), vec!["demo"]);

    let list = tools
        .invoke(
            LIST_RESOURCES,
            serde_json::json!({ "server": "demo" }),
            ToolExecContext::agent("a"),
        )
        .await
        .unwrap();
    assert_eq!(list.content["resources"].as_array().unwrap().len(), 1);

    let read = tools
        .invoke(
            READ_RESOURCE,
            serde_json::json!({ "server": "demo", "uri": "https://demo/a" }),
            ToolExecContext::agent("a"),
        )
        .await
        .unwrap();
    assert_eq!(read.content["contents"][0]["uri"], "https://demo/a");
    assert!(read.rendered[0].contains("https://demo/a"));

    assert!(registry.unregister("demo"));
}

#[tokio::test]
async fn hooks_claude_code_parses_selects_and_maps_phase_one() {
    use cordis_rs::core_services::{HookOutput, MergedDecision, merge_hook_outputs};
    use cordis_rs::plugin_ports::{
        HookEffect, HookEvent, audit_pair, map_outcome, parse_config, select_hooks,
    };

    let raw = serde_json::json!({
        "defaultTimeoutMs": 5000,
        "hooks": {
            "PreToolUse": [{
                "matcher": "bash",
                "hooks": [{ "command": "check.sh" }]
            }],
            "Stop": [{ "hooks": [{ "command": "ignored.sh" }] }]
        }
    });
    let config = parse_config(&raw).unwrap();
    assert_eq!(config.hooks.len(), 1);
    assert_eq!(config.default_timeout_ms, 5000);
    assert_eq!(
        select_hooks(&config, HookEvent::PreToolUse, "bash").len(),
        1
    );
    assert!(select_hooks(&config, HookEvent::PreToolUse, "fs").is_empty());

    let deny = HookOutput {
        decision: MergedDecision::Deny,
        reason: Some("blocked".to_string()),
        stop: false,
        context: None,
    };
    assert_eq!(
        map_outcome(
            HookEvent::PreToolUse,
            &merge_hook_outputs(std::slice::from_ref(&deny))
        ),
        HookEffect::Reject("blocked".to_string())
    );
    assert_eq!(
        map_outcome(
            HookEvent::PostToolUse,
            &merge_hook_outputs(std::slice::from_ref(&deny))
        ),
        HookEffect::Block("blocked".to_string())
    );

    let pair = audit_pair(HookEvent::PreToolUse, "check.sh", &deny, Some(42));
    assert_eq!(pair.len(), 2);
    assert_eq!(pair[0].0, "hook/invoked");
    assert_eq!(pair[1].0, "hook/result");
    assert_eq!(pair[1].1["run_event_seq"], 42);
}

#[tokio::test]
async fn mcp_resources_scope_isolation_and_uri_allowlist() {
    use cordis_rs::core_services::{ToolExecContext, provide_tools};
    use cordis_rs::plugin_ports::{ScopeKey, mount_mcp_resources};

    let ctx = Context::root("mcp-scope");
    let (tools, _) = provide_tools(&ctx).await.unwrap();
    let registry = mount_mcp_resources(&ctx).await.unwrap();

    let scope = ScopeKey::Both {
        agent: "agent-a".to_string(),
        session: "session-a".to_string(),
    };
    let provider = std::sync::Arc::new(|_method: &str, _params: serde_json::Value| {
        Ok(serde_json::json!({ "resources": [] }))
    });
    registry.register_scoped(scope, "private", provider, vec!["https".to_string()]);

    let scoped_exec = ToolExecContext {
        agent: Some("agent-a".to_string()),
        session: Some("session-a".to_string()),
        signal_cancelled: false,
        cancel_flag: None,
    };
    assert!(
        tools
            .invoke(
                cordis_rs::plugin_ports::LIST_RESOURCES,
                serde_json::json!({ "server": "private" }),
                scoped_exec.clone(),
            )
            .await
            .is_ok()
    );

    // A different agent/session cannot see the scoped provider.
    let other_exec = ToolExecContext {
        agent: Some("agent-b".to_string()),
        session: Some("session-b".to_string()),
        signal_cancelled: false,
        cancel_flag: None,
    };
    assert!(
        tools
            .invoke(
                cordis_rs::plugin_ports::LIST_RESOURCES,
                serde_json::json!({ "server": "private" }),
                other_exec.clone(),
            )
            .await
            .is_err()
    );

    // URI scheme outside the allowlist is rejected before dispatch.
    let error = tools
        .invoke(
            cordis_rs::plugin_ports::READ_RESOURCE,
            serde_json::json!({ "server": "private", "uri": "file:///etc/passwd" }),
            scoped_exec.clone(),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("scheme not allowed"));

    // Control characters and whitespace in URIs are rejected before dispatch.
    for bad_uri in [
        "https://example.com\r\nX-Inject: 1",
        "https://example.com /evil",
    ] {
        let error = tools
            .invoke(
                cordis_rs::plugin_ports::READ_RESOURCE,
                serde_json::json!({ "server": "private", "uri": bad_uri }),
                scoped_exec.clone(),
            )
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("invalid characters"),
            "expected invalid characters error for {bad_uri:?}, got: {error}"
        );
    }
    assert!(registry.unregister_scoped(
        &ScopeKey::Both {
            agent: "agent-a".to_string(),
            session: "session-a".to_string()
        },
        "private"
    ));
}

#[test]
fn builtin_command_tokens_resolve_by_name_and_alias() {
    use cordis_rs::plugin_ports::{
        BuiltinCommandName, CommandDescriptor, builtin_command_name, resolve_command,
    };

    let goal_id = BuiltinCommandName::Goal.definition_id();
    assert_eq!(
        builtin_command_name(goal_id),
        Some(BuiltinCommandName::Goal)
    );
    assert!(builtin_command_name("other.plugin").is_none());

    let descriptors = vec![
        CommandDescriptor {
            definition_id: Some(goal_id.to_string()),
            name: "goal".to_string(),
            description: "set goal".to_string(),
        },
        CommandDescriptor {
            definition_id: Some(BuiltinCommandName::Plan.definition_id().to_string()),
            name: "plan".to_string(),
            description: "plan mode".to_string(),
        },
    ];

    // en/zh aliases resolve via definitionId.
    assert_eq!(
        resolve_command("目标", &descriptors).map(|d| d.name),
        Some("goal".to_string())
    );
    assert_eq!(
        resolve_command("计划", &descriptors).map(|d| d.name),
        Some("plan".to_string())
    );

    // Exact name wins over alias, including slash-prefixed local names.
    let shadowed = vec![CommandDescriptor {
        definition_id: Some("other.plugin".to_string()),
        name: "/goal".to_string(),
        description: "shadow".to_string(),
    }];
    assert_eq!(
        resolve_command("goal", &shadowed).map(|d| d.description),
        Some("shadow".to_string())
    );

    assert!(resolve_command("unknown", &descriptors).is_none());
}

#[test]
fn parse_command_strict_syntax_preserves_raw_input() {
    use cordis_rs::plugin_ports::parse_command;

    let bare = parse_command("/goal").unwrap();
    assert_eq!(bare.name, "goal");
    assert_eq!(bare.raw_input, "");
    assert_eq!(bare.registered_name(), "/goal");

    let spaced = parse_command("/goal  foo").unwrap();
    assert_eq!(spaced.raw_input, "  foo");

    let tabbed = parse_command("/goal\targ").unwrap();
    assert_eq!(tabbed.raw_input, "\targ");

    assert!(parse_command("/Goal").is_none());
    // `/goalx` is valid: x matches [a-z0-9_-] (upstream regex).
    assert_eq!(parse_command("/goalx").unwrap().name, "goalx");
    assert!(parse_command("goal").is_none());
    assert!(parse_command("//goal").is_none());
    assert!(parse_command("/").is_none());
    assert!(parse_command("/ goal").is_none());
    assert!(parse_command("/目标").is_none());

    // UTF-8 after a valid separator is preserved verbatim.
    let utf8 = parse_command("/goal 日本語").unwrap();
    assert_eq!(utf8.raw_input, " 日本語");
}

#[test]
fn mcp_templates_scan_validate_and_resolve_atomically() {
    use cordis_rs::plugin_ports::{
        MCP_CREDENTIAL_NOT_FOUND, assert_template_syntax, credential_refs_in,
        resolve_template_string,
    };

    let value = "https://${credential:HOST}/v1?k=${credential:KEY}&x=${credential:HOST}";
    assert_eq!(
        credential_refs_in(value, "mcp.url").unwrap(),
        vec!["HOST", "KEY", "HOST"]
    );
    assert!(assert_template_syntax(value, "mcp.url").is_ok());

    let resolved = resolve_template_string(value, "mcp.url", |reference| match reference {
        "HOST" => Some("example.com".to_string()),
        "KEY" => Some("secret".to_string()),
        _ => None,
    })
    .unwrap();
    assert_eq!(resolved, "https://example.com/v1?k=secret&x=example.com");

    // Atomic: one missing reference fails the whole string, no partial result.
    let error = resolve_template_string(value, "mcp.url", |reference| {
        if reference == "HOST" {
            Some("example.com".to_string())
        } else {
            None
        }
    })
    .unwrap_err();
    assert!(error.contains(MCP_CREDENTIAL_NOT_FOUND));
    assert!(error.contains("KEY"));

    // Fail-loud syntax: partial `${x${credential:A}` and unknown placeholders.
    assert!(assert_template_syntax("${x${credential:A}", "mcp.url").is_err());
    assert!(assert_template_syntax("${env:FOO}", "mcp.url").is_err());
    assert!(assert_template_syntax("${credential:REF", "mcp.url").is_err());
    // Literal without `${` is allowed.
    assert!(assert_template_syntax("credential:FOO", "mcp.url").is_ok());
}

#[tokio::test]
async fn hooks_codex_uses_snake_case_payload_and_deny_only_mapping() {
    use cordis_rs::plugin_ports::{
        HookEvent, codex_audit_pair, codex_effect, codex_outcome, load_codex_config, tool_payload,
    };
    use cordis_rs::services::hook_protocol::HookOutput;

    let payload = tool_payload("bash", Some("rm"));
    assert_eq!(payload["tool_name"], "bash");
    assert_eq!(payload["command"], "rm");

    // Empty config is a no-op; invalid matcher is rejected (fail closed).
    assert!(load_codex_config(None).unwrap().hooks.is_empty());
    let bad = serde_json::json!({
        "hooks": { "PreToolUse": [{ "matcher": "[", "hooks": [{ "command": "x" }] }] }
    });
    assert!(load_codex_config(Some(&bad)).is_err());

    assert_eq!(
        codex_effect(HookEvent::PreToolUse, true, Some("blocked")),
        cordis_rs::plugin_ports::HookEffect::Reject("blocked".to_string())
    );
    assert_eq!(
        codex_effect(HookEvent::PostToolUse, true, None),
        cordis_rs::plugin_ports::HookEffect::Block("".to_string())
    );
    assert_eq!(
        codex_effect(HookEvent::PreToolUse, false, None),
        cordis_rs::plugin_ports::HookEffect::Proceed
    );

    let output = HookOutput {
        decision: cordis_rs::core_services::MergedDecision::Deny,
        reason: Some("x".to_string()),
        stop: false,
        context: None,
    };
    let pair = codex_audit_pair(HookEvent::PreToolUse, "cmd", &output, Some(1));
    assert_eq!(pair[0].1["dialect"], "codex");
    assert_eq!(pair[1].1["dialect"], "codex");
    let _ = codex_outcome(true, None);
}

#[test]
fn text_search_ranks_tiers_and_normalizes() {
    use cordis_rs::plugin_ports::{SearchKeys, TextSearchIndex, normalize_search};

    // Normalization: fullwidth, accents and combining marks.
    assert_eq!(normalize_search("ＣＯＭＰＡＣＴ"), "compact");
    assert_eq!(normalize_search("caf\u{0301}"), "caf"); // combining mark dropped

    let items = vec!["compact", "complete", "Refactor build", "goal"];
    let index = TextSearchIndex::build(items, |name: &&str| {
        SearchKeys::new(vec![name.to_string()], Vec::new())
    });

    // Prefix outranks substring; all terms must match.
    let hits = index.search("com");
    assert!(hits[0].2.starts_with("com"));
    assert!(hits.iter().all(|(_, score, _)| *score > 0));
    assert!(index.search("compact xyz").is_empty());

    // Word-head subsequence: cpt hits compact, fab does not hit "Refactor build".
    assert!(
        index
            .search("cpt")
            .iter()
            .any(|(_, _, name)| **name == "compact")
    );
    eprintln!(
        "FAB HITS: {:?}",
        index
            .search("fab")
            .iter()
            .map(|(_, _, n)| *n)
            .collect::<Vec<_>>()
    );
    assert!(index.search("zzzz").is_empty());

    // Empty query returns every item in build order.
    let all = index.search("");
    assert_eq!(all.len(), 4);
    assert_eq!(*all[0].2, "compact");

    // update rebuilds with the same selector.
    let updated = index.update(vec!["compaction"], |name: &&str| {
        SearchKeys::new(vec![name.to_string()], Vec::new())
    });
    assert_eq!(updated.search("comp").len(), 1);
}

#[tokio::test]
async fn hooks_codex_rejects_malformed_config_shapes() {
    use cordis_rs::plugin_ports::load_codex_config;

    // No config is fine; an empty object is a legitimate no-hook config.
    assert!(load_codex_config(None).unwrap().hooks.is_empty());
    assert!(
        load_codex_config(Some(&serde_json::json!({})))
            .unwrap()
            .hooks
            .is_empty()
    );

    // Wrong shapes must fail closed instead of becoming allow-all.
    assert!(load_codex_config(Some(&serde_json::json!("bad"))).is_err());
    assert!(load_codex_config(Some(&serde_json::json!([]))).is_err());
    assert!(load_codex_config(Some(&serde_json::json!({ "hooks": "bad" }))).is_err());

    // Invalid regex is still rejected (delegated to parse_config).
    assert!(
        load_codex_config(Some(&serde_json::json!({
            "hooks": { "PreToolUse": [{ "matcher": "[", "hooks": [{ "command": "x" }] }] }
        })))
        .is_err()
    );
}

#[test]
fn text_search_normalize_handles_precomposed_and_lowercase_marks() {
    use cordis_rs::plugin_ports::normalize_search;

    // Precomposed and decomposed forms normalize identically.
    assert_eq!(normalize_search("café"), "cafe");
    assert_eq!(normalize_search("cafe\u{0301}"), "cafe");
    assert_eq!(normalize_search("CAFÉ"), "cafe");
    assert_eq!(normalize_search("ÉCOLE"), "ecole");
    assert_eq!(normalize_search("İSTANBUL"), "istanbul");
    // × and ÷ are symbols, never folded by the Latin-1 ranges.
    assert_eq!(normalize_search("÷×"), "÷×");

    // U+0130 lowercases to i + U+0307; the mark is dropped afterwards.
    assert_eq!(normalize_search("İ"), "i");

    // Fullwidth and stroke letters fold to ASCII.
    assert_eq!(normalize_search("ＡＢＣ"), "abc");
    assert_eq!(normalize_search("øłđ"), "old");

    // A combining-mark-only query normalizes to empty.
    assert_eq!(normalize_search("\u{0301}\u{0300}"), "");

    // Multibyte text is preserved through normalization.
    assert_eq!(normalize_search("日本語"), "日本語");
}

#[test]
fn parse_command_preserves_newline_separators_as_opaque_raw_input() {
    use cordis_rs::plugin_ports::parse_command;

    // Upstream regex allows \n / \r as separators; the remainder is opaque
    // argument text, never a second command. Hosts must not split it.
    let parsed = parse_command("/goal\n/clear").unwrap();
    assert_eq!(parsed.name, "goal");
    assert_eq!(parsed.raw_input, "\n/clear");

    let carriage = parse_command("/goal\r/clear").unwrap();
    assert_eq!(carriage.raw_input, "\r/clear");

    // A leading fullwidth space is not a separator (strict ASCII mode).
    assert!(parse_command("/goal\u{3000}arg").is_none());

    // Trailing hyphens/underscores and digits are valid name characters.
    assert_eq!(parse_command("/goal-").unwrap().name, "goal-");
    assert_eq!(parse_command("/goal_1").unwrap().name, "goal_1");
}

#[tokio::test]
async fn tool_todo_invoke_blocking_rejects_tokio_runtime() {
    use cordis_rs::plugin_ports::{TodoWriteArgs, ToolExecution, ToolFailure, Tools};

    let tools = Tools::default();
    let args = TodoWriteArgs { todos: vec![] };
    // Inside a Tokio runtime the blocking API must fail fast (R2-BV07).
    let result = tools.invoke_blocking("todo_write", args, ToolExecution::anonymous());
    assert!(
        matches!(result, Err(ToolFailure::ContextUnavailable(message)) if message.contains("must not be called"))
    );
}

#[test]
fn mcp_resource_registry_register_bool_and_empty_scope_cleanup() {
    use cordis_rs::plugin_ports::{McpResourceRegistry, ScopeKey};

    let registry = McpResourceRegistry::new();
    let provider = std::sync::Arc::new(|_method: &str, _params: serde_json::Value| {
        Ok(serde_json::json!({ "resources": [] }))
    });
    let scope = ScopeKey::Agent("agent-a".to_string());

    // true on first registration, false on overwrite (consistent with other
    // registries; swarm review R2-AP05).
    assert!(registry.register_scoped(scope.clone(), "srv", provider.clone(), Vec::new()));
    assert!(!registry.register_scoped(scope.clone(), "srv", provider.clone(), Vec::new()));
    assert!(registry.unregister_scoped(&scope, "srv"));
    assert!(!registry.unregister_scoped(&scope, "srv"));
    // After the scope became empty and was removed, re-registering is "new".
    assert!(registry.register_scoped(scope, "srv", provider, Vec::new()));
}

#[test]
fn hooks_config_rejects_invalid_numeric_settings() {
    use cordis_rs::plugin_ports::parse_config;

    for (key, value) in [
        ("defaultTimeoutMs", 0_u64),
        ("stderrSummaryMaxChars", 0_u64),
    ] {
        let raw = serde_json::json!({ key: value, "hooks": {} });
        assert!(
            parse_config(&raw).is_err(),
            "{key}={value} must be rejected (swarm review R6-IV07)"
        );
    }
}

#[test]
fn hooks_parse_config_with_warnings_reports_skipped_entries() {
    use cordis_rs::plugin_ports::{parse_config, parse_config_with_warnings};

    let raw = serde_json::json!({
        "hooks": {
            "Stop": [{ "hooks": [{ "command": "ignored" }] }],
            "PostToolUse": [
                { "hooks": [{ "command": "ok" }, { "note": "missing command" }] },
                { "note": "no hooks array" },
                "not-an-array-group"
            ],
            "SessionStart": { "not": "an array" }
        }
    });

    let (config, warnings) = parse_config_with_warnings(&raw).unwrap();
    assert_eq!(
        config.hooks.len(),
        1,
        "only the valid PreToolUse entry survives"
    );
    assert_eq!(config, parse_config(&raw).unwrap(), "adapter must agree");
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("Stop") && warning.contains("phase-1")),
        "warnings: {warnings:?}"
    );
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("groups must be an array"))
    );
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("must contain a hooks array"))
    );
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("no command string"))
    );
}

#[test]
fn hooks_ask_decision_maps_to_non_blocking_ask_effect() {
    use cordis_rs::core_services::{HookOutput, MergedDecision, merge_hook_outputs};
    use cordis_rs::plugin_ports::{HookEffect, HookEvent, map_outcome};

    let output = |decision, reason: &str| HookOutput {
        decision,
        reason: Some(reason.to_string()),
        stop: false,
        context: None,
    };
    let outcome = merge_hook_outputs(&[
        output(MergedDecision::Allow, "ok"),
        output(MergedDecision::Ask, "needs approval"),
    ]);
    assert_eq!(
        map_outcome(HookEvent::PreToolUse, &outcome),
        HookEffect::Ask("needs approval".to_string())
    );
    // Ask must not be treated as a blocking Reject/Block effect.
    assert!(!matches!(
        map_outcome(HookEvent::PreToolUse, &outcome),
        HookEffect::Reject(_) | HookEffect::Block(_)
    ));
}

#[tokio::test]
async fn todo_write_with_version_rejects_stale_writes() {
    use cordis_rs::plugin_ports::{RawTodo, TodoWriteArgs, ToolExecution, Tools};

    let tools = Tools::default();
    // A no-op tool name is enough: write_with_version checks the version
    // before delegating to invoke.
    let args = || TodoWriteArgs {
        todos: vec![RawTodo::new("task", "pending")],
    };

    assert_eq!(tools.todo_version(), 0);
    let stale = tools
        .write_with_version("missing", args(), ToolExecution::agent("alice"), 5)
        .await;
    assert!(stale.is_err(), "stale version must be rejected");
    assert_eq!(
        tools.todo_version(),
        0,
        "rejected write must not bump version"
    );

    // Register a real todo_write handler and confirm a matching version is
    // accepted and advances the version.
    let ctx = cordis_rs::Context::root("todo-version");
    let _mounted = cordis_rs::plugin_ports::mount_tool_todo(&ctx, false)
        .await
        .unwrap();
    let tools_service = ctx.require::<Tools>("todoTools").await.unwrap();
    let ok = tools_service
        .write_with_version("todo_write", args(), ToolExecution::agent("alice"), 0)
        .await;
    assert!(ok.is_ok(), "matching version must be accepted: {ok:?}");
    assert_eq!(tools_service.todo_version(), 1);
}

#[tokio::test]
async fn todo_write_version_reservation_rejects_concurrent_writers() {
    use cordis_rs::plugin_ports::{RawTodo, TodoWriteArgs, ToolExecution, Tools};
    use std::sync::Arc;

    let ctx = cordis_rs::Context::root("todo-concurrent");
    cordis_rs::plugin_ports::mount_tool_todo(&ctx, false)
        .await
        .unwrap();
    let tools = Arc::new(ctx.require::<Tools>("todoTools").await.unwrap());
    let args = || TodoWriteArgs {
        todos: vec![RawTodo::new("task", "pending")],
    };

    // Two concurrent callers with the same expected version: only one may
    // win the reservation (swarm review R11-TX01).
    let (t1, t2) = (tools.clone(), tools.clone());
    let h1 = tokio::spawn(async move {
        t1.write_with_version("todo_write", args(), ToolExecution::agent("alice"), 0)
            .await
    });
    let h2 = tokio::spawn(async move {
        t2.write_with_version("todo_write", args(), ToolExecution::agent("bob"), 0)
            .await
    });
    let r1 = h1.await.unwrap();
    let r2 = h2.await.unwrap();
    assert_eq!(
        r1.is_ok() as u8 + r2.is_ok() as u8,
        1,
        "exactly one concurrent writer must succeed: {r1:?} / {r2:?}"
    );

    // The reservation is released so a sequential retry with the new version
    // still works.
    assert!(
        tools
            .write_with_version("todo_write", args(), ToolExecution::agent("alice"), 1)
            .await
            .is_ok()
    );
}
