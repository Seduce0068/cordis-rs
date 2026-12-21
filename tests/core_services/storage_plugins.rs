//! Storage, credentials, skills, feedback, and helper boundary tests.

use std::sync::Arc;

use crate::support::TempDirGuard;
use cordis_rs::Context;

#[tokio::test]
async fn skill_filesystem_discovers_and_registers_a_provider() {
    use cordis_rs::plugin_ports::{SkillFsConfig, mount_skill_filesystem};

    let dir = TempDirGuard::new("cordis-skills");
    let skill_dir = dir.join("demo-skill");
    let _ = std::fs::create_dir_all(&skill_dir);
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: demo-skill\n---\n# Demo\nA demo skill for tests.\n",
    )
    .unwrap();

    let ctx = Context::root("skill-fs");
    let config = SkillFsConfig {
        roots: vec![dir.to_path_buf()],
        rank: 10,
    };
    let registry = mount_skill_filesystem(&ctx, config).await.unwrap();

    let catalog = registry.catalog();
    assert_eq!(catalog.skills.len(), 1);
    assert_eq!(catalog.skills[0].name, "demo-skill");
    assert_eq!(catalog.skills[0].description, "A demo skill for tests.");
    assert_eq!(catalog.skills[0].source, "filesystem");
    assert_eq!(registry.names(), ["demo-skill"]);

    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn message_feedback_validates_notes_and_records_events() {
    use cordis_rs::plugin_ports::{
        FeedbackError, FeedbackItem, MessageFeedbackConfig, Rating, mount_message_feedback,
    };

    let ctx = Context::root("message-feedback");
    let feedback = mount_message_feedback(&ctx, MessageFeedbackConfig { max_note_bytes: 16 })
        .await
        .unwrap();

    let session = cordis_rs::core_services::Session::new("fb-session", None);
    feedback.register_session(session.clone());

    let item = |version: &str, note: Option<&str>| FeedbackItem {
        message_id: "msg-1".to_string(),
        rating: Rating::Positive,
        note: note.map(str::to_string),
        version: version.to_string(),
    };

    // Too-large note is rejected before any event is appended.
    assert!(matches!(
        feedback.put("fb-session", item("v1", Some("this note is way too long"))),
        Err(FeedbackError::NoteTooLarge { .. })
    ));
    assert!(feedback.put_events("fb-session").is_empty());

    feedback
        .put("fb-session", item("v1", Some("good")))
        .unwrap();
    assert_eq!(feedback.put_events("fb-session").len(), 1);
    let event = &feedback.put_events("fb-session")[0];
    assert_eq!(event.data["rating"], "positive");
    assert_eq!(event.data["note"], "good");

    // An older/equal version is a conflict.
    assert!(matches!(
        feedback.put("fb-session", item("v1", Some("again"))),
        Err(FeedbackError::VersionConflict { .. })
    ));
    feedback.put("fb-session", item("v2", None)).unwrap();
    assert_eq!(feedback.put_events("fb-session").len(), 2);

    // Unknown session fails.
    assert!(matches!(
        feedback.put("missing", item("v1", None)),
        Err(FeedbackError::SessionNotFound(_))
    ));
}

#[tokio::test]
async fn feedback_producer_records_log_only_feedback() {
    use cordis_rs::core_services::{
        CommandDefinition, CommandInvocation, CommandResult, provide_commands,
    };
    use cordis_rs::plugin_ports::{MessageFeedback, MessageFeedbackConfig, TurnStopping, produce};

    let ctx = Context::root("feedback-producer");
    let commands = provide_commands(&ctx).await.unwrap();
    let _d = commands.register(CommandDefinition::new(
        "/feedback",
        "record feedback",
        std::sync::Arc::new(|_inv: CommandInvocation| {
            Box::pin(async { CommandResult::success("recorded") })
        }),
    ));

    let session = cordis_rs::core_services::Session::new("producer-session", None);
    let feedback = MessageFeedback::new(MessageFeedbackConfig::default()).unwrap();
    feedback.register_session(session.clone());

    let root = TurnStopping {
        session_id: "producer-session".to_string(),
        is_root: true,
        has_assistant_message: true,
    };
    let outcome = produce(&root, &commands, &session, &feedback)
        .await
        .unwrap();
    assert!(outcome.command_success);
    assert!(outcome.session_recorded);
    assert!(outcome.message_rated);

    // A non-root agent is skipped without side effects.
    let child = TurnStopping {
        session_id: "producer-session".to_string(),
        is_root: false,
        has_assistant_message: true,
    };
    let skipped = produce(&child, &commands, &session, &feedback)
        .await
        .unwrap();
    assert!(!skipped.session_recorded);

    // A root turn without an assistant message fails loudly.
    let no_assistant = TurnStopping {
        session_id: "producer-session".to_string(),
        is_root: true,
        has_assistant_message: false,
    };
    assert!(
        produce(&no_assistant, &commands, &session, &feedback)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn storage_hub_validates_domains_and_routes_backends() {
    use cordis_rs::core_services::{DomainSpec, MemoryBackend, StorageError, provide_storage};

    let ctx = Context::root("storage");
    let hub = provide_storage(&ctx).await.unwrap();
    hub.register_backend("mem", MemoryBackend::new());
    hub.define_domain(DomainSpec::new("prefs", vec!["theme".to_string()]));

    // Valid record writes and reads back.
    hub.write(
        "prefs",
        "mem",
        "user-1",
        serde_json::json!({ "theme": "dark", "lang": "ja" }),
    )
    .unwrap();
    let value = hub.read("prefs", "mem", "user-1").unwrap();
    assert_eq!(value["theme"], "dark");

    // Missing required field is rejected before any write.
    assert!(matches!(
        hub.write(
            "prefs",
            "mem",
            "user-2",
            serde_json::json!({ "lang": "en" })
        ),
        Err(StorageError::InvalidRecord { .. })
    ));
    assert!(matches!(
        hub.read("prefs", "mem", "user-2"),
        Err(StorageError::NotFound(_))
    ));

    // A scalar record must not skip required-field validation
    // (swarm review R8-IV02).
    assert!(matches!(
        hub.write("prefs", "mem", "user-3", serde_json::json!("not-an-object")),
        Err(StorageError::InvalidRecord { .. })
    ));

    assert!(matches!(
        hub.read("unknown", "mem", "k"),
        Err(StorageError::UnknownDomain(_))
    ));
    assert!(matches!(
        hub.read("prefs", "missing", "k"),
        Err(StorageError::UnknownBackend(_))
    ));
}

#[tokio::test]
async fn credentials_resolve_store_then_env_without_exposing_values() {
    use cordis_rs::core_services::{credential_ref, provide_credentials};
    use std::collections::BTreeMap;

    let ctx = Context::root("credentials");
    let mut env = BTreeMap::new();
    env.insert("DEEPSEEK_API_KEY".to_string(), "env-secret".to_string());
    let mut provider = provide_credentials(&ctx).await.unwrap();
    provider = provider.with_env(env);

    // Grammar: only uppercase/digit/underscore segments after `$`.
    assert!(credential_ref("$DEEPSEEK_API_KEY").is_some());
    assert!(credential_ref("DEEPSEEK_API_KEY").is_none());
    assert!(credential_ref("$lower").is_none());

    let reference = credential_ref("$DEEPSEEK_API_KEY").unwrap();
    let resolved = provider.resolve(&reference).unwrap();
    assert_eq!(resolved.value, "env-secret");
    assert_eq!(resolved.source, "env");

    // Stored value takes precedence; describe never exposes it.
    assert!(provider.set("DEEPSEEK_API_KEY", "stored-secret"));
    let resolved = provider.resolve(&reference).unwrap();
    assert_eq!(resolved.value, "stored-secret");
    assert_eq!(resolved.source, "store");
    let info = provider.describe(&reference);
    assert!(info.configured);
    assert_eq!(info.source.as_deref(), Some("store"));

    // Empty writes are rejected and unset falls back to env.
    assert!(!provider.set("DEEPSEEK_API_KEY", ""));
    provider.unset("DEEPSEEK_API_KEY");
    assert_eq!(provider.resolve(&reference).unwrap().source, "env");

    let missing = credential_ref("$MISSING").unwrap();
    assert!(!provider.describe(&missing).configured);
}

#[tokio::test]
async fn agent_instructions_register_baseline_sections() {
    use cordis_rs::core_services::provide_system_prompt;
    use cordis_rs::plugin_ports::register_baseline;

    let ctx = Context::root("agent-instructions");
    let prompt = provide_system_prompt(&ctx).await.unwrap();

    let dir = TempDirGuard::new("agent-instructions");
    let _ = std::fs::create_dir_all(&dir);
    std::fs::write(dir.join("AGENTS.md"), "# Agent rules\nuse bash").unwrap();
    std::fs::write(dir.join("GEMINI.md"), "# Gemini rules").unwrap();

    let names = register_baseline(&prompt, &dir).unwrap();
    assert_eq!(names.len(), 2);
    // Unknown section names get the default order of 500.
    assert_eq!(
        prompt.get_section_order("agent-instructions:AGENTS.md"),
        500
    );

    // Duplicate registration is rejected by the prompt registry.
    assert!(register_baseline(&prompt, &dir).is_err());

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn js_expression_recursion_is_bounded() {
    use cordis_rs::{Composition, LoaderError};

    // A deeply nested `!` chain must be rejected with TooDeep, not stack overflow.
    let deep = "!".repeat(400) + "true";
    let yaml = format!(
        "entries:\n  - id: deep\n    plugin: test\n    config:\n      value: !!js '{deep}'\n"
    );
    let result = Composition::parse(&yaml);
    assert!(
        matches!(result, Err(LoaderError::TooDeep { .. })),
        "expected TooDeep, got {result:?}"
    );
}

#[test]
fn skill_catalog_reports_provider_failures_without_losing_other_skills() {
    use cordis_rs::core_services::{Skill, SkillRegistry};

    let registry = SkillRegistry::default();
    let good = Skill {
        name: "good".to_string(),
        description: String::new(),
        path: String::new(),
        source: "test".to_string(),
    };
    registry.register_provider(1, Arc::new(move || Ok(vec![good.clone()])));
    registry.register_provider(2, Arc::new(|| Err("boom\ninjected".to_string())));

    let catalog = registry.catalog();
    assert_eq!(catalog.skills.len(), 1);
    assert_eq!(catalog.skills[0].name, "good");
    assert_eq!(catalog.failures.len(), 1);
    assert!(catalog.failures[0].message.contains("boom"));
    assert!(!catalog.failures[0].message.contains('\n'));
    assert_eq!(registry.names(), vec!["good".to_string()]);

    // Equality ignores failures (backward compatibility).
    let mut other = catalog.clone();
    other.failures.clear();
    assert_eq!(catalog, other);
}

#[test]
fn credential_provider_set_rejects_unresolvable_names() {
    use cordis_rs::core_services::CredentialProvider;

    let provider = CredentialProvider::new();
    assert!(provider.set("API_KEY", "secret-value"));
    // Lowercase names cannot be referenced via `$NAME` (swarm review R2-IV01).
    assert!(!provider.set("api_key", "secret-value"));
    assert!(!provider.set("", "secret-value"));
    assert!(!provider.set("BAD-NAME", "secret-value"));
    assert!(!provider.set("API_KEY", ""));
}

#[test]
fn skill_catalog_provider_may_reenter_registry_without_deadlock() {
    use cordis_rs::core_services::{Skill, SkillProvider, SkillRegistry};
    use std::sync::{Arc, Weak};

    let registry = Arc::new(SkillRegistry::default());
    let weak: Weak<SkillRegistry> = Arc::downgrade(&registry);
    let reentrant: SkillProvider = Arc::new(move || {
        if let Some(reg) = weak.upgrade() {
            // Re-entering the registry while catalog() invokes this callback
            // used to deadlock on the held read guard (swarm review R8-AP03).
            let _extra = reg.register_provider(0, Arc::new(|| Ok(vec![])));
        }
        Ok(vec![Skill {
            name: "reentrant".to_string(),
            description: String::new(),
            path: String::new(),
            source: String::new(),
        }])
    });
    registry.register_provider(0, reentrant);

    let catalog = registry.catalog();
    assert_eq!(catalog.skills.len(), 1);
    assert_eq!(catalog.skills[0].name, "reentrant");
}

#[tokio::test]
async fn feedback_numeric_versions_compare_numerically() {
    use cordis_rs::plugin_ports::{
        FeedbackItem, MessageFeedbackConfig, Rating, mount_message_feedback,
    };

    let ctx = Context::root("feedback-numeric");
    let feedback = mount_message_feedback(&ctx, MessageFeedbackConfig::default())
        .await
        .unwrap();
    feedback.register_session(cordis_rs::core_services::Session::new("numeric", None));

    let put = |version: &str| FeedbackItem {
        message_id: "m1".to_string(),
        rating: Rating::Positive,
        note: None,
        version: version.to_string(),
    };

    feedback.put("numeric", put("9")).unwrap();
    assert!(
        feedback.put("numeric", put("10")).is_ok(),
        "numeric 10 must be accepted after 9 (swarm review R8-IV03)"
    );
    assert!(
        feedback.put("numeric", put("9")).is_err(),
        "a lower numeric version must still conflict"
    );
}

#[test]
fn storage_write_error_order_is_config_before_record() {
    use cordis_rs::core_services::{DomainSpec, StorageError, StorageHub};

    let hub = StorageHub::new();
    hub.define_domain(DomainSpec::new("prefs", vec!["theme".to_string()]));

    // Backend missing + required_fields non-empty + invalid record:
    // configuration error wins (R10-EC02).
    assert!(matches!(
        hub.write("prefs", "missing", "k", serde_json::json!("bad")),
        Err(StorageError::UnknownBackend(_))
    ));
    // Unknown domain still wins over unknown backend.
    assert!(matches!(
        hub.write("unknown", "missing", "k", serde_json::json!({})),
        Err(StorageError::UnknownDomain(_))
    ));

    // Once the backend exists, record validation applies as before.
    hub.register_backend("mem", cordis_rs::core_services::MemoryBackend::new());
    assert!(matches!(
        hub.write("prefs", "mem", "k", serde_json::json!("bad")),
        Err(StorageError::InvalidRecord { .. })
    ));
}

#[test]
fn credential_names_reject_digit_prefix() {
    use cordis_rs::core_services::{CredentialProvider, credential_ref};

    // Digit-leading references are rejected; digits later in the name are OK
    // (swarm review R10-IV04).
    assert!(credential_ref("$1FOO").is_none());
    assert!(credential_ref("$A1").is_some());
    assert!(credential_ref("$_FOO").is_some());

    let provider = CredentialProvider::default();
    assert!(!provider.set("1FOO", "value"));
    assert!(provider.set("A1", "value"));
}

#[test]
fn storage_try_registration_validates_names_and_duplicates() {
    use cordis_rs::core_services::{DomainSpec, MemoryBackend, StorageError, StorageHub};

    let hub = StorageHub::new();

    // Empty names and empty required_fields are rejected by the validating
    // APIs (swarm review R10-IV01).
    assert!(matches!(
        hub.try_define_domain(DomainSpec::new("", vec![])),
        Err(StorageError::InvalidDomain { .. })
    ));
    assert!(matches!(
        hub.try_define_domain(DomainSpec::new("prefs", vec![])),
        Err(StorageError::InvalidDomain { .. })
    ));
    assert!(matches!(
        hub.try_register_backend("", MemoryBackend::new()),
        Err(StorageError::InvalidBackend { .. })
    ));

    // Valid registration succeeds; a duplicate is rejected.
    assert!(
        hub.try_define_domain(DomainSpec::new("prefs", vec!["theme".to_string()]))
            .is_ok()
    );
    assert!(matches!(
        hub.try_define_domain(DomainSpec::new("prefs", vec!["theme".to_string()])),
        Err(StorageError::InvalidDomain { .. })
    ));
    assert!(
        hub.try_register_backend("mem", MemoryBackend::new())
            .is_ok()
    );
    assert!(matches!(
        hub.try_register_backend("mem", MemoryBackend::new()),
        Err(StorageError::InvalidBackend { .. })
    ));

    // The legacy adapters keep their overwrite behaviour: define_domain
    // with an empty spec still replaces the existing domain (no validation).
    hub.define_domain(DomainSpec::new("prefs", vec![]));
    assert!(
        matches!(
            hub.write("prefs", "mem", "k", serde_json::json!("scalar")),
            Ok(())
        ),
        "overwritten domain with no required fields accepts scalars"
    );
}

#[test]
fn message_feedback_observer_can_reenter_service() {
    use cordis_rs::plugin_ports::{FeedbackItem, MessageFeedback, MessageFeedbackConfig, Rating};
    use std::time::Duration;

    let feedback = Arc::new(MessageFeedback::new(MessageFeedbackConfig::default()).unwrap());
    let session = cordis_rs::core_services::Session::new("fb-reentry", None);
    feedback.register_session(session.clone());

    let feedback_for_observer = feedback.clone();
    session.observe(Arc::new(move |_id, _event| {
        // Re-enter the feedback service from inside an observer; this used to
        // deadlock while put held the state read guard (swarm review R11-LC02).
        let _ = feedback_for_observer.put_events("fb-reentry");
    }));

    let feedback_for_thread = feedback.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let result = feedback_for_thread.put(
            "fb-reentry",
            FeedbackItem {
                message_id: "m1".to_string(),
                rating: Rating::Positive,
                note: None,
                version: "1".to_string(),
            },
        );
        let _ = tx.send(result);
    });
    let result = rx
        .recv_timeout(Duration::from_secs(3))
        .expect("put deadlocked");
    assert!(result.is_ok());
}

#[test]
fn base64_limited_enforces_decoded_byte_boundary() {
    use cordis_rs::plugin_ports::{AttachmentErrorCode, decode_canonical_base64_limited};

    let code = AttachmentErrorCode::InvalidFileBase64;

    // max_bytes=3: exactly three decoded bytes are accepted.
    assert_eq!(
        decode_canonical_base64_limited("eHh4", true, code, 3).unwrap(),
        b"xxx"
    );
    // Four decoded bytes exceed the limit even though the encoded length fits
    // the old off-by-one bound (swarm review R12-IV04).
    let error = decode_canonical_base64_limited("eHh4eA==", true, code, 3).unwrap_err();
    assert!(error.message.contains("exceeds maximum size"));

    // max_bytes=0 rejects any non-empty input.
    assert!(decode_canonical_base64_limited("eA==", true, code, 0).is_err());
    // Padding boundary: one byte fits max_bytes=1.
    assert_eq!(
        decode_canonical_base64_limited("eA==", true, code, 1).unwrap(),
        b"x"
    );
}

#[test]
fn duration_decompose_keeps_from_millis_range_policy() {
    use cordis_rs::plugin_ports::Duration;

    // from_millis accepts the full i64 range and decompose does not re-check
    // the safe-integer ceiling (swarm review R12-IV09).
    let safe_max = 9_007_199_254_740_991i64;
    assert!(Duration::try_from_millis(safe_max).is_ok());
    assert!(Duration::try_from_millis(safe_max + 1).is_err());
    let wide = Duration::from_millis(safe_max + 1);
    assert!(wide.decompose().is_ok());
    assert!(wide.render().is_ok());
}

#[test]
fn credential_env_is_shared_between_clones() {
    use cordis_rs::core_services::{CredentialProvider, credential_ref};
    use std::collections::BTreeMap;

    let provider = CredentialProvider::new();
    let clone = provider.clone();

    let mut env = BTreeMap::new();
    env.insert("SHARED_KEY".to_string(), "shared-value".to_string());
    clone.with_env(env);

    let reference = credential_ref("$SHARED_KEY").unwrap();
    // The original handle sees the env set through the clone (swarm review
    // R13-OW06).
    assert_eq!(provider.resolve(&reference).unwrap().value, "shared-value");
}

#[test]
fn message_feedback_rejects_zero_note_bytes() {
    use cordis_rs::plugin_ports::{MessageFeedback, MessageFeedbackConfig};

    let config = MessageFeedbackConfig { max_note_bytes: 0 };
    match MessageFeedback::new(config) {
        Err(error) => assert!(error.to_string().contains("maxNoteBytes")),
        Ok(_) => panic!("zero max_note_bytes must be rejected"),
    }
    assert!(MessageFeedback::new(MessageFeedbackConfig::default()).is_ok());
}

#[test]
fn credential_set_env_updates_existing_clones() {
    use cordis_rs::core_services::{CredentialProvider, credential_ref};
    use std::collections::BTreeMap;

    let original = CredentialProvider::new();
    let clone = original.clone();
    let reference = credential_ref("$SHARED_KEY").unwrap();

    let mut env = BTreeMap::new();
    env.insert("SHARED_KEY".to_string(), "first".to_string());
    let original = original.with_env(env);
    assert_eq!(clone.resolve(&reference).unwrap().value, "first");

    // set_env works through a shared reference, so a provider already stored
    // in a context can be updated without moving its owner (R16-RA05).
    let mut env = BTreeMap::new();
    env.insert("SHARED_KEY".to_string(), "second".to_string());
    original.set_env(env);
    assert_eq!(clone.resolve(&reference).unwrap().value, "second");
}

#[test]
fn storage_rejects_whitespace_only_names() {
    use cordis_rs::core_services::{DomainSpec, MemoryBackend, StorageError, StorageHub};

    let hub = StorageHub::default();
    assert!(matches!(
        hub.try_register_backend("   ", MemoryBackend::default()),
        Err(StorageError::InvalidBackend { .. })
    ));
    assert!(matches!(
        hub.try_define_domain(DomainSpec {
            name: "   ".to_string(),
            required_fields: vec!["id".to_string()],
        }),
        Err(StorageError::InvalidDomain { .. })
    ));
}

#[test]
fn credential_provider_treats_whitespace_value_as_unset() {
    use cordis_rs::core_services::{CredentialProvider, credential_ref};

    let provider = CredentialProvider::new();
    let reference = credential_ref("$KEY").unwrap();
    assert!(!provider.set("KEY", "   "));
    assert!(provider.resolve(&reference).is_none());

    assert!(provider.set("KEY", " real "));
    assert_eq!(provider.resolve(&reference).unwrap().value, " real ");
}

#[tokio::test]
async fn skill_registry_same_rank_uses_latest_provider() {
    use cordis_rs::core_services::{Skill, SkillRegistry};

    let registry = SkillRegistry::default();
    let make = |source: &'static str| Skill {
        name: "dup".to_string(),
        description: String::new(),
        path: String::new(),
        source: source.to_string(),
    };
    let first = make("first");
    let second = make("second");
    registry.register_provider(1, Arc::new(move || Ok(vec![first.clone()])));
    let latest = registry.register_provider(1, Arc::new(move || Ok(vec![second.clone()])));

    // Same rank must be last-write-wins, matching ToolRegistry/CommandRegistry
    // (swarm review R20-ID03).
    assert_eq!(registry.catalog().skills[0].source, "second");
    latest.dispose().await.unwrap();
    assert_eq!(registry.catalog().skills[0].source, "first");
}
