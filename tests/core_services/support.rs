//! Shared helpers for core service integration tests.

use std::sync::Arc;

use cordis_rs::core_services::{ToolDefinition, ToolOutput};

/// Auto-cleaning temp directory for tests (swarm review R5-TS03). Uses a
/// PID + nanosecond suffix so repeated runs never collide; cleanup errors are
/// ignored in Drop so a test failure is not masked by a cleanup panic.
pub(crate) struct TempDirGuard(std::path::PathBuf);

impl TempDirGuard {
    pub(crate) fn new(prefix: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
        let _ = std::fs::create_dir_all(&path);
        Self(path)
    }

    pub(crate) fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl std::ops::Deref for TempDirGuard {
    type Target = std::path::Path;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<std::path::Path> for TempDirGuard {
    fn as_ref(&self) -> &std::path::Path {
        &self.0
    }
}

pub(crate) fn echo_tool() -> ToolDefinition {
    ToolDefinition::new(
        "echo",
        "echo the input",
        Arc::new(|args, _exec| {
            Box::pin(async move {
                let text = args
                    .get("text")
                    .and_then(|value| value.as_str())
                    .unwrap_or("")
                    .to_string();
                Ok(ToolOutput {
                    content: serde_json::json!({ "echo": text }),
                    rendered: vec![text],
                })
            })
        }),
    )
}

pub(crate) fn registry_register<F>(
    registry: &cordis_rs::core_services::ToolRegistry,
    name: &str,
    factory: F,
) -> cordis_rs::Disposer
where
    F: Fn() -> cordis_rs::events::BoxFuture<
            'static,
            std::result::Result<
                cordis_rs::core_services::ToolOutput,
                cordis_rs::core_services::ToolError,
            >,
        > + Send
        + Sync
        + 'static,
{
    use std::sync::Arc;
    registry.register(ToolDefinition::new(
        name,
        name,
        Arc::new(move |_args, _exec| factory()),
    ))
}

pub(crate) fn d_alpha_handler() -> cordis_rs::core_services::ToolHandler {
    Arc::new(|_args, _exec| {
        Box::pin(async { Ok(cordis_rs::core_services::ToolOutput::text("ok")) })
    })
}
