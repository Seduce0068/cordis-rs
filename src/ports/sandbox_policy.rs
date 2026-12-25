//! Reusable Rust port of `@deepseek-ai/dsh-sandbox-policy` (phase 1).
//!
//! Source: `packages/sandbox/sandbox-policy/src/index.ts` in
//! deepseek-ai/deepseek-harness (MIT), read as untrusted reference data.
//! Phase 1 provides the policy service only; enforcement (runner chain) is
//! deferred. Starts `read-only` (fail-safe), unlike local PermissionPresets.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::services::permission_presets::SandboxMode;

/// Why a sandbox escalation was denied (swarm review R2-FG03).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscalationDenial {
    NotWider {
        current: SandboxMode,
        requested: SandboxMode,
    },
    NoJustification,
}

impl std::fmt::Display for EscalationDenial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotWider { current, requested } => write!(
                f,
                "SANDBOX_ESCALATION_DENIED: not wider than current {current:?} (requested {requested:?})"
            ),
            Self::NoJustification => {
                f.write_str("SANDBOX_ESCALATION_DENIED: justification required")
            }
        }
    }
}

/// Rank used for strictly-wider checks. Kept private so `SandboxMode`'s public
/// comparison contract is unchanged (no `Ord` derive).
fn rank(mode: SandboxMode) -> u8 {
    match mode {
        SandboxMode::ReadOnly => 0,
        SandboxMode::WorkspaceWrite => 1,
        SandboxMode::DangerFullAccess => 2,
    }
}

/// Validate a `sandbox_permissions` + `justification` escalation pair. Pure:
/// returns the requested mode on success with no side effects (swarm review
/// R2-FG03).
pub fn escalate(
    current: SandboxMode,
    requested: SandboxMode,
    justification: &str,
) -> std::result::Result<SandboxMode, EscalationDenial> {
    if justification.trim().is_empty() {
        return Err(EscalationDenial::NoJustification);
    }
    if rank(requested) <= rank(current) {
        return Err(EscalationDenial::NotWider { current, requested });
    }
    Ok(requested)
}
use crate::services::sessions::{Session, SessionEvent, SessionProjectionRegistry};
use crate::{Context, Disposer, Error, Result};

pub const PROJECTION_KEY: &str = "sandboxMode";
pub const SANDBOX_INVALID_ROOT: &str = "SANDBOX_INVALID_ROOT";

/// Configuration for the sandbox policy.
#[derive(Debug, Clone, PartialEq)]
pub struct SandboxPolicyConfig {
    pub mode: SandboxMode,
    pub workspace_root: PathBuf,
    pub additional_writable_roots: Vec<PathBuf>,
}

impl Default for SandboxPolicyConfig {
    fn default() -> Self {
        Self {
            mode: SandboxMode::ReadOnly,
            workspace_root: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            additional_writable_roots: Vec::new(),
        }
    }
}

/// A resolved policy for one session and optional explicit override.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedPolicy {
    pub mode: SandboxMode,
    pub workspace_root: PathBuf,
    pub additional_writable_roots: Vec<PathBuf>,
    pub session_id: Option<String>,
}

/// The sandbox policy service.
#[derive(Clone)]
pub struct SandboxPolicyService {
    config: SandboxPolicyConfig,
    projections: SessionProjectionRegistry,
    writable_roots: Arc<std::sync::RwLock<BTreeMap<PathBuf, usize>>>,
}

fn parse_mode(raw: &str) -> Option<SandboxMode> {
    match raw {
        "read-only" => Some(SandboxMode::ReadOnly),
        "workspace-write" => Some(SandboxMode::WorkspaceWrite),
        "danger-full-access" => Some(SandboxMode::DangerFullAccess),
        _ => None,
    }
}

/// Projection fold: last `sandbox/mode` event wins; other events are ignored.
pub fn sandbox_mode_fold(state: serde_json::Value, event: &SessionEvent) -> serde_json::Value {
    if event.event_type == "sandbox/mode"
        && let Some(raw) = event.data.get("mode").and_then(|value| value.as_str())
        && let Some(mode) = parse_mode(raw)
    {
        return serde_json::json!(mode.as_str());
    }
    state
}

/// Validate an absolute, NUL-free path.
pub fn is_valid_path(path: &Path) -> bool {
    path.is_absolute() && !path.to_string_lossy().contains('\0')
}

impl SandboxPolicyService {
    /// Mode override recorded on the session (if any).
    pub fn override_of(&self, session: &Session) -> Option<SandboxMode> {
        self.projections
            .view(PROJECTION_KEY, session)
            .and_then(|value| value.as_str().and_then(parse_mode))
    }

    /// Resolve with precedence: explicit > session override > config default.
    pub fn resolve(
        &self,
        session: Option<&Session>,
        explicit: Option<SandboxMode>,
    ) -> ResolvedPolicy {
        let session_mode = session.and_then(|session| self.override_of(session));
        let mode = explicit.or(session_mode).unwrap_or(self.config.mode);
        let workspace_root = session
            .and_then(|session| session.cwd())
            .map(PathBuf::from)
            .filter(|path| is_valid_path(path))
            .unwrap_or_else(|| self.config.workspace_root.clone());
        let mut roots = self.config.additional_writable_roots.clone();
        let registered: Vec<PathBuf> = self
            .writable_roots
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .cloned()
            .collect();
        for root in registered {
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
        ResolvedPolicy {
            mode,
            workspace_root,
            additional_writable_roots: roots,
            session_id: session.map(|session| session.id().to_string()),
        }
    }

    /// Register an additional writable root for the service lifetime.
    pub fn register_writable_root(&self, root: PathBuf) -> std::result::Result<Disposer, Error> {
        if !is_valid_path(&root) {
            return Err(Error::Other(format!(
                "{SANDBOX_INVALID_ROOT}: {}",
                root.display()
            )));
        }
        {
            let mut guard = self
                .writable_roots
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *guard.entry(root.clone()).or_insert(0) += 1;
        }
        let roots = self.writable_roots.clone();
        let disposed = Arc::new(AtomicBool::new(false));
        Ok(Disposer::new(move || {
            let roots = roots.clone();
            let root = root.clone();
            let disposed = disposed.clone();
            async move {
                if !disposed.swap(true, Ordering::SeqCst) {
                    let mut guard = roots
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(count) = guard.get_mut(&root) {
                        *count -= 1;
                        if *count == 0 {
                            guard.remove(&root);
                        }
                    }
                }
                Ok(())
            }
        }))
    }
}

/// Tool names that mutate the filesystem or execute commands. A `ReadOnly`
/// policy blocks these at the pre-execute point.
const WRITE_TOOLS: [&str; 6] = [
    "bash",
    "fs",
    "str_replace_editor",
    "apply_patch",
    "edit",
    "write",
];

/// Whether a tool name mutates state (fail-safe: unknown names are read-only).
pub fn is_write_tool(name: &str) -> bool {
    WRITE_TOOLS.contains(&name)
}

/// Marker for workspace-write boundary denials, shared with hosts so they can
/// match the error without duplicating the message text.
pub const WORKSPACE_WRITE_PATH_MARKER: &str = "SANDBOX_PATH_DENIED";

/// Canonical writable roots for a resolved `workspace-write` policy. Roots that
/// cannot be canonicalized are dropped, so the check fails closed instead of
/// trusting an unresolvable path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SandboxRoots {
    roots: Vec<PathBuf>,
}

impl SandboxRoots {
    /// Canonicalize the workspace root plus additional writable roots.
    pub fn from_policy(policy: &ResolvedPolicy) -> Self {
        let mut roots = Vec::new();
        for root in
            std::iter::once(&policy.workspace_root).chain(policy.additional_writable_roots.iter())
        {
            match std::fs::canonicalize(root) {
                Ok(canonical) if !roots.contains(&canonical) => roots.push(canonical),
                _ => {}
            }
        }
        Self { roots }
    }

    /// True when the (already canonical) path is at or under any writable root.
    fn contains(&self, path: &Path) -> bool {
        self.roots.iter().any(|root| path.starts_with(root))
    }
}

/// Why a write path was rejected under `workspace-write`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxWriteDenial {
    /// The path traverses `..` rather than a canonical location.
    ParentTraversal,
    /// The path resolves outside every writable root, or no root is usable.
    OutsideRoot,
    /// The path could not be resolved (for example, an inaccessible prefix).
    Unresolvable,
}

impl std::fmt::Display for SandboxWriteDenial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let reason = match self {
            Self::ParentTraversal => "parent traversal is not allowed",
            Self::OutsideRoot => "path is outside the writable roots",
            Self::Unresolvable => "path could not be resolved",
        };
        write!(f, "{WORKSPACE_WRITE_PATH_MARKER}: {reason}")
    }
}

/// Canonicalize `path`, resolving symlinks in the existing prefix and keeping
/// the not-yet-existing tail lexical. Fails closed when no prefix resolves
/// (swarm review R2-ER pattern, shared with `fs::resolve`).
fn canonicalize_allow_missing(path: &Path) -> std::result::Result<PathBuf, SandboxWriteDenial> {
    if path
        .components()
        .any(|c| c == std::path::Component::ParentDir)
    {
        return Err(SandboxWriteDenial::ParentTraversal);
    }
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return Ok(canonical);
    }
    let mut ancestor = path;
    let mut tail = Vec::new();
    while !ancestor.exists() {
        if std::fs::symlink_metadata(ancestor).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Err(SandboxWriteDenial::Unresolvable);
        }
        let Some(name) = ancestor.file_name() else {
            return Err(SandboxWriteDenial::Unresolvable);
        };
        tail.push(name.to_os_string());
        let Some(parent) = ancestor.parent() else {
            return Err(SandboxWriteDenial::Unresolvable);
        };
        ancestor = parent;
    }
    let mut resolved =
        std::fs::canonicalize(ancestor).map_err(|_| SandboxWriteDenial::Unresolvable)?;
    for component in tail.iter().rev() {
        resolved.push(component);
    }
    Ok(resolved)
}

/// Validate that `path` stays inside the canonical writable roots. Relative
/// paths are resolved against `workspace_root`; `..`, absolute escapes and
/// symlinks that leave the roots are rejected.
pub fn check_write_path(
    roots: &SandboxRoots,
    workspace_root: &Path,
    path: &Path,
) -> std::result::Result<PathBuf, SandboxWriteDenial> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace_root.join(path)
    };
    let canonical = canonicalize_allow_missing(&joined)?;
    if roots.contains(&canonical) {
        Ok(canonical)
    } else {
        Err(SandboxWriteDenial::OutsideRoot)
    }
}

/// Argument keys that carry a write destination or working directory. These
/// are the tool-facing path fields (`fs`/`edit`/`write` use `file_path`,
/// `str_replace_editor` uses `path`, `bash` uses `workdir`).
const WRITE_PATH_ARGS: [&str; 3] = ["file_path", "path", "workdir"];

/// Build a pre-execute middleware that enforces a resolved sandbox policy.
/// `ReadOnly` blocks every tool. `WorkspaceWrite` additionally confines explicit
/// path arguments (`file_path`, `path`, `workdir`) to the canonical writable
/// roots; because the pipeline middleware does not receive a tool name, this is
/// intentionally coarse and also confines read targets of the file tools
/// (fail-closed). Tools without a path argument and shell bodies still rely on
/// the backend/approval layers (phase 1, no runner-level confinement). Opt-in:
/// register via `ToolPipeline::use_middleware`.
pub fn sandbox_policy_middleware(
    resolved: ResolvedPolicy,
) -> crate::services::tools::ToolMiddleware {
    let roots = SandboxRoots::from_policy(&resolved);
    std::sync::Arc::new(move |_args, _exec, next| {
        let blocked = resolved.mode == SandboxMode::ReadOnly;
        let restricted = resolved.mode == SandboxMode::WorkspaceWrite;
        let roots = roots.clone();
        let workspace_root = resolved.workspace_root.clone();
        Box::pin(async move {
            if blocked {
                return Err(crate::services::tools::ToolError::Execution(
                    "blocked by sandbox policy: read-only mode".to_string(),
                ));
            }
            if restricted {
                for key in WRITE_PATH_ARGS {
                    if let Some(path) = _args.get(key).and_then(|value| value.as_str())
                        && let Err(denial) =
                            check_write_path(&roots, &workspace_root, Path::new(path))
                    {
                        return Err(crate::services::tools::ToolError::Execution(format!(
                            "blocked by sandbox policy: {denial}: {key}={path}"
                        )));
                    }
                }
            }
            next(_args, _exec).await
        })
    })
}

/// Render the model-facing policy context (upstream wording).
pub fn render_policy_context(policy: &ResolvedPolicy) -> String {
    match policy.mode {
        SandboxMode::ReadOnly => {
            "## Sandbox\n- Mode: read-only\n- Only read operations are permitted.".to_string()
        }
        SandboxMode::WorkspaceWrite => format!(
            "## Sandbox\n- Mode: workspace-write\n- Writable roots: {}",
            policy
                .additional_writable_roots
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        SandboxMode::DangerFullAccess => {
            "## Sandbox\n- Mode: danger-full-access\n- All operations are permitted.".to_string()
        }
    }
}

/// A sandbox-policy plugin injecting `sessionProjections`.
pub struct SandboxPolicyPlugin {
    pub config: SandboxPolicyConfig,
}

#[async_trait::async_trait]
impl crate::Plugin for SandboxPolicyPlugin {
    fn name(&self) -> &str {
        "sandbox-policy"
    }

    fn inject(&self) -> &[&str] {
        &["sessionProjections"]
    }

    async fn apply(&self, _ctx: &Context) -> Result<()> {
        Ok(())
    }
}

/// Mount the policy service, registering its projection fold as an effect.
pub async fn mount(ctx: &Context, config: SandboxPolicyConfig) -> Result<SandboxPolicyService> {
    let projections = ctx
        .require::<SessionProjectionRegistry>("sessionProjections")
        .await?;
    if projections.has(PROJECTION_KEY) {
        return Err(Error::Other(format!(
            "sandbox-policy: projection `{PROJECTION_KEY}` already registered"
        )));
    }
    let disposer = projections.register(PROJECTION_KEY, Arc::new(sandbox_mode_fold));
    let service = SandboxPolicyService {
        config,
        projections: (*projections).clone(),
        writable_roots: Arc::new(std::sync::RwLock::new(BTreeMap::new())),
    };
    ctx.provide("sandboxPolicy", service.clone()).await?;
    let fiber = crate::Fiber::mount_retained(
        ctx,
        Box::new(SandboxPolicyPlugin {
            config: service.config.clone(),
        }),
    )
    .await?;
    ctx.effect(move |scope| {
        let disposer = disposer.clone();
        let fiber = fiber.clone();
        async move {
            scope.on_dispose(move || async move {
                disposer.dispose().await?;
                fiber.unload().await?;
                Ok(())
            });
            Ok(())
        }
    })
    .await?;
    Ok(service)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_service() -> SandboxPolicyService {
        SandboxPolicyService {
            config: SandboxPolicyConfig {
                mode: SandboxMode::WorkspaceWrite,
                workspace_root: PathBuf::from("/workspace"),
                additional_writable_roots: Vec::new(),
            },
            projections: SessionProjectionRegistry::default(),
            writable_roots: Arc::new(std::sync::RwLock::new(BTreeMap::new())),
        }
    }

    #[tokio::test]
    async fn resolve_orders_registered_writable_roots_deterministically() {
        let service = make_service();
        let _d1 = service
            .register_writable_root(PathBuf::from("/tmp/z-root"))
            .expect("valid root");
        let _d2 = service
            .register_writable_root(PathBuf::from("/tmp/a-root"))
            .expect("valid root");
        let _d3 = service
            .register_writable_root(PathBuf::from("/tmp/m-root"))
            .expect("valid root");

        let resolved = service.resolve(None, None);
        assert_eq!(
            resolved.additional_writable_roots,
            vec![
                PathBuf::from("/tmp/a-root"),
                PathBuf::from("/tmp/m-root"),
                PathBuf::from("/tmp/z-root"),
            ]
        );
    }

    #[tokio::test]
    async fn duplicate_writable_root_registration_is_reference_counted() {
        let service = make_service();
        let path = PathBuf::from("/tmp/shared-root");
        let d1 = service
            .register_writable_root(path.clone())
            .expect("valid root");
        let d2 = service
            .register_writable_root(path.clone())
            .expect("valid root");

        d1.dispose().await.expect("first dispose");
        // Disposing d1 a second time must not decrement d2's reference.
        d1.dispose().await.expect("idempotent dispose");
        assert_eq!(
            service.resolve(None, None).additional_writable_roots,
            vec![path.clone()]
        );

        d2.dispose().await.expect("second dispose");
        assert!(
            service
                .resolve(None, None)
                .additional_writable_roots
                .is_empty()
        );
    }
}
