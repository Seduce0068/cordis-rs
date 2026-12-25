//! `ctx.approval`: one-shot permission decisions over a waterfall.
//!
//! Upstream: `packages/interaction/user-approval/src/index.ts` in
//! deepseek-ai/deepseek-harness (MIT), read as untrusted reference data.
//! Answerers are registered as listeners; the first non-`None` decision wins.
//! With no answerer, requests fail closed (matching upstream's default).

use std::sync::{Arc, RwLock};

use crate::primitives::Disposer;
use crate::{Error, Result};

#[derive(Debug, Clone, PartialEq)]
pub struct ApprovalRequest {
    pub action: String,
    pub description: String,
    /// Optional untrusted command text for the answerer to inspect (ADR-012).
    details: Option<String>,
    /// Optional upstream agent/callId for audit correlation (swarm review
    /// R2-FG02, phase 1: carry the information only).
    agent: Option<String>,
    call_id: Option<String>,
}

impl ApprovalRequest {
    pub fn new(action: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            action: action.into(),
            description: description.into(),
            details: None,
            agent: None,
            call_id: None,
        }
    }

    /// Attach details (e.g. a model-supplied bash command). Builder-style so
    /// existing `ApprovalRequest::new` callers stay unchanged.
    pub fn with_details(mut self, details: impl Into<String>) -> Self {
        self.details = Some(details.into());
        self
    }

    pub fn details(&self) -> Option<&str> {
        self.details.as_deref()
    }

    pub fn with_agent(mut self, agent: impl Into<String>) -> Self {
        self.agent = Some(agent.into());
        self
    }

    pub fn with_call_id(mut self, call_id: impl Into<String>) -> Self {
        self.call_id = Some(call_id.into());
        self
    }

    pub fn agent(&self) -> Option<&str> {
        self.agent.as_deref()
    }

    pub fn call_id(&self) -> Option<&str> {
        self.call_id.as_deref()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalDecision {
    Allow,
    Deny,
}

impl ApprovalDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ApprovalOutcome {
    pub decision: ApprovalDecision,
    pub answerer: Option<String>,
}

pub type Answerer = Arc<dyn Fn(&ApprovalRequest) -> Option<ApprovalDecision> + Send + Sync>;

#[derive(Debug, Clone, PartialEq)]
pub enum ApprovalError {
    Unavailable,
    /// Reserved for a future cancellation path; the current answerer only
    /// yields `Unavailable`, so this variant is never emitted (swarm review
    /// R18-ER02).
    Cancelled,
}

impl std::fmt::Display for ApprovalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable => write!(f, "approval unavailable (fail-closed)"),
            Self::Cancelled => write!(f, "approval request cancelled"),
        }
    }
}

/// Deployment policy for approval prompts, mirroring the `approval/policy`
/// knob set by `ctx.permissionPresets`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ApprovalMode {
    /// Ask registered answerers; fail closed if none answers.
    #[default]
    Ask,
    /// Prompts are disabled: every request is denied.
    Never,
}

#[derive(Default)]
struct ApprovalState {
    answerers: Vec<(u64, String, Answerer)>,
    next_id: u64,
    policy: ApprovalMode,
    /// Optional session for approval audit events (swarm review R9-ST03).
    session: Option<crate::services::sessions::Session>,
}

/// Audit event names (log-only, no `user/message`), mirroring hooks audit.
pub const AUDIT_ASKED: &str = "approval/asked";
pub const AUDIT_DECIDED: &str = "approval/decided";
const MAX_AUDIT_TEXT: usize = 256;

fn audit_text(value: &str) -> String {
    value
        .chars()
        .filter(|ch| !ch.is_control())
        .take(MAX_AUDIT_TEXT)
        .collect()
}

/// The shared approval seam.
#[derive(Default, Clone)]
pub struct ApprovalService {
    state: Arc<RwLock<ApprovalState>>,
}

impl ApprovalService {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register an answerer. Higher-priority (larger id) answerers are asked
    /// first, mirroring the upstream waterfall's most-recent-listener order.
    /// `name` is informational only: duplicate names are allowed and do not
    /// affect waterfall order (swarm review R20-ID07).
    pub fn add_answerer(&self, name: impl Into<String>, answerer: Answerer) -> Disposer {
        let state = self.state.clone();
        let mut guard = state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let id = guard.next_id;
        guard.next_id += 1;
        guard.answerers.push((id, name.into(), answerer));
        drop(guard);

        Disposer::new(move || {
            let state = state.clone();
            async move {
                state
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .answerers
                    .retain(|(current, _, _)| *current != id);
                Ok(())
            }
        })
    }

    /// Set the approval policy (usually driven by permission presets).
    pub fn set_policy(&self, policy: ApprovalMode) {
        self.state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .policy = policy;
    }

    pub fn policy(&self) -> ApprovalMode {
        self.state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .policy
    }

    /// Ask the answerers to decide. Returns `Unavailable` when none answers,
    /// so callers fail closed by default. Under `Never` every request is denied
    /// without consulting an answerer.
    pub fn request(
        &self,
        req: &ApprovalRequest,
    ) -> std::result::Result<ApprovalOutcome, ApprovalError> {
        // Answerers are user callbacks (e.g. a UI prompt) and may re-enter this
        // service to call `add_answerer` or `set_policy`. Snapshot everything
        // needed under the read guard, then drop the guard before invoking any
        // callback: holding it would deadlock against those write-lock calls.
        let (policy, answerers, session) = {
            let guard = self
                .state
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (guard.policy, guard.answerers.clone(), guard.session.clone())
        };

        let asked_seq = session.as_ref().map(|session| {
            session
                .append(
                    AUDIT_ASKED,
                    serde_json::json!({
                        "action": audit_text(&req.action),
                        "description": audit_text(&req.description),
                        "details": req.details.as_deref().map(audit_text),
                        "agent": req.agent.as_deref().map(audit_text),
                        "call_id": req.call_id.as_deref().map(audit_text),
                    }),
                )
                .seq
        });

        let outcome = if policy == ApprovalMode::Never {
            Ok(ApprovalOutcome {
                decision: ApprovalDecision::Deny,
                answerer: Some("policy:never".to_string()),
            })
        } else {
            let mut decided = Err(ApprovalError::Unavailable);
            for (_, name, answerer) in answerers.iter().rev() {
                if let Some(decision) = answerer(req) {
                    decided = Ok(ApprovalOutcome {
                        decision,
                        answerer: Some(name.clone()),
                    });
                    break;
                }
            }
            decided
        };

        if let (Some(session), Some(asked_seq)) = (session.as_ref(), asked_seq) {
            let (decision, answerer) = match &outcome {
                Ok(value) => (
                    format!("{:?}", value.decision),
                    value.answerer.clone().unwrap_or_default(),
                ),
                Err(error) => ("unavailable".to_string(), error.to_string()),
            };
            session.append(
                AUDIT_DECIDED,
                serde_json::json!({
                    "action": audit_text(&req.action),
                    "decision": decision,
                    "answerer": audit_text(&answerer),
                    "asked_seq": asked_seq,
                }),
            );
        }
        outcome
    }

    /// Attach a session for approval audit events (swarm review R9-ST03).
    pub fn with_session(self, session: crate::services::sessions::Session) -> Self {
        self.state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .session = Some(session);
        self
    }

    pub fn answerer_names(&self) -> Vec<String> {
        self.state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .answerers
            .iter()
            .map(|(_, name, _)| name.clone())
            .collect()
    }
}

pub async fn provide(ctx: &crate::Context) -> Result<ApprovalService> {
    let service = ApprovalService::new();
    ctx.provide("approval", service.clone()).await?;
    Ok(service)
}

/// Provide an ApprovalService wired to a session for audit events. Existing
/// `provide` hosts keep the no-audit behaviour (swarm review R9-ST03).
pub async fn provide_with_session(
    ctx: &crate::Context,
    session: crate::services::sessions::Session,
) -> Result<ApprovalService> {
    let service = ApprovalService::new().with_session(session);
    ctx.provide("approval", service.clone()).await?;
    Ok(service)
}

/// Helper: convert an unavailable approval into a harness Error for tools.
pub fn require_approval(
    service: &ApprovalService,
    req: &ApprovalRequest,
) -> Result<ApprovalOutcome> {
    service
        .request(req)
        .map_err(|error| Error::Other(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    /// An answerer that registers another answerer and flips the policy takes
    /// write locks. It must not deadlock against `request()`'s read guard.
    /// The request runs on a worker thread with a receive timeout so a
    /// regression fails the test instead of hanging the suite.
    #[test]
    fn answerer_can_reenter_add_answerer_and_set_policy() {
        let service = ApprovalService::new();
        let reentrant = service.clone();
        let _outer = service.add_answerer(
            "reentrant",
            Arc::new(move |req: &ApprovalRequest| {
                assert_eq!(req.action, "escalate");
                // Both calls need the write lock; while `request()` held its
                // read guard this re-entrant path would deadlock.
                let _nested = reentrant.add_answerer("nested", Arc::new(|_| None));
                reentrant.set_policy(ApprovalMode::Never);
                Some(ApprovalDecision::Allow)
            }),
        );

        let req = ApprovalRequest::new("escalate", "reentrancy check");
        let (tx, rx) = mpsc::channel();
        let worker = service.clone();
        let handle = thread::spawn(move || {
            let result = worker.request(&req);
            let _ = tx.send(result);
        });

        let outcome = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("request() deadlocked: answerer re-entered the service");
        let outcome = outcome.expect("the reentrant answerer should have decided");
        assert_eq!(outcome.decision, ApprovalDecision::Allow);
        assert_eq!(outcome.answerer.as_deref(), Some("reentrant"));
        handle.join().expect("worker thread panicked");

        // The re-entrant mutations took effect, and the nested answerer added
        // mid-request was not part of the current request's snapshot.
        assert_eq!(service.policy(), ApprovalMode::Never);
        // `answerer_names()` reports insertion order (the request waterfall
        // asks in reverse), so the outer answerer comes first here.
        assert_eq!(service.answerer_names(), ["reentrant", "nested"]);
    }

    /// A `Never` policy is snapshotted too: it must still deny without ever
    /// consulting an answerer, even when one is registered.
    #[test]
    fn policy_never_still_denies_after_snapshot() {
        let service = ApprovalService::new();
        let _answerer = service.add_answerer(
            "never-called",
            Arc::new(|_| panic!("answerer must not be consulted under ApprovalMode::Never")),
        );
        service.set_policy(ApprovalMode::Never);

        let outcome = service
            .request(&ApprovalRequest::new("anything", "policy check"))
            .expect("Never produces a denial, not an error");
        assert_eq!(outcome.decision, ApprovalDecision::Deny);
        assert_eq!(outcome.answerer.as_deref(), Some("policy:never"));

        // Regression checks for audit_text, pruner, compaction, session_stats, and hooks_claude_code.
        let huge = format!("\x00\x1b{}\n", "a".repeat(MAX_AUDIT_TEXT * 4));
        let sanitized = audit_text(&huge);
        assert_eq!(sanitized.chars().count(), MAX_AUDIT_TEXT);
        assert!(!sanitized.chars().any(char::is_control));

        let pruner =
            crate::services::pruner::ToolResultPruner::new(crate::services::pruner::PrunerConfig {
                head_chars: 4,
                tail_chars: 3,
                threshold_chars: 50,
            })
            .expect("valid pruner config");
        assert!(pruner.prune_text("short").is_none());
        let long = format!("HEAD{}TAIL", "é".repeat(60));
        let pruned = pruner.prune_text(&long).expect("must prune over threshold");
        assert!(pruned.text.starts_with("HEAD"));
        assert!(pruned.text.ends_with("AIL"));
        assert_eq!(pruned.removed_chars, 61);

        assert!(
            crate::services::compaction::CompactionEngine::new(
                crate::services::compaction::CompactionConfig {
                    pressure_threshold: f64::NAN,
                    ..Default::default()
                },
                crate::services::token_meter::TokenMeter::new(100),
            )
            .is_err()
        );
        assert!(
            crate::services::compaction::CompactionEngine::new(
                crate::services::compaction::CompactionConfig {
                    pressure_threshold: -0.1,
                    ..Default::default()
                },
                crate::services::token_meter::TokenMeter::new(100),
            )
            .is_err()
        );

        let non_obj_state = crate::ports::session_stats::fold(
            serde_json::json!(42),
            &crate::services::sessions::SessionEvent {
                seq: 1,
                event_type: "step/start".to_string(),
                data: serde_json::json!({ "turn": 1, "step": 1 }),
            },
        );
        assert!(non_obj_state.is_object());
        assert_eq!(non_obj_state["openStep"]["turn"], 1);

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        rt.block_on(async {
            let ctx = crate::Context::root("hooks-claude-fail-closed");
            crate::services::shell::provide(&ctx).await.unwrap();
            crate::services::agents::provide(&ctx).await.unwrap();
            crate::services::working_directory::provide(&ctx)
                .await
                .unwrap();
            let bad_matcher_cfg = crate::ports::hooks_claude_code::HooksConfig {
                hooks: vec![crate::ports::hooks_claude_code::HookEntry {
                    event: crate::ports::hooks_claude_code::HookEvent::PreToolUse,
                    matcher: Some("[unclosed".to_string()),
                    command: "echo deny".to_string(),
                }],
                ..Default::default()
            };
            assert!(
                crate::ports::hooks_claude_code::mount(&ctx, bad_matcher_cfg)
                    .await
                    .is_err()
            );

            let c_ctx = crate::Context::root("compaction-retry-limit");
            let (sessions, _) = crate::services::sessions::provide(&c_ctx).await.unwrap();
            let meter = crate::services::token_meter::TokenMeter::new(1);
            crate::services::compaction::provide(&c_ctx, meter)
                .await
                .unwrap();
            let auto = crate::ports::compaction_automation::mount(
                &c_ctx,
                crate::ports::compaction_automation::CompactionAutomationConfig {
                    max_overflow_retries: 1,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            let sess = sessions.create(Some("s1".to_string()), None).unwrap();
            sess.append("user/message", serde_json::json!({ "text": "hello world" }));
            let first = auto
                .drive(
                    sess.id(),
                    crate::services::compaction::CompactionTrigger::ContextOverflow,
                )
                .unwrap();
            assert!(matches!(
                first,
                crate::ports::compaction_automation::AutomationOutcome::Compacted { .. }
            ));
            let events_before = sess.events().len();
            let second = auto
                .drive(
                    sess.id(),
                    crate::services::compaction::CompactionTrigger::ContextOverflow,
                )
                .unwrap();
            assert_eq!(
                second,
                crate::ports::compaction_automation::AutomationOutcome::RetryLimit
            );
            assert_eq!(
                sess.events().len(),
                events_before,
                "RetryLimit must not append a compaction/checkpoint event"
            );
        });
    }
}
