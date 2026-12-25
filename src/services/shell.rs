//! `ctx.shell`: subprocess execution seam.
//!
//! Upstream: `packages/shell/shell/src/index.ts` in
//! deepseek-ai/deepseek-harness (MIT), read as untrusted reference data.
//! This port resolves a request into a concrete argv and runs it through
//! `std::process::Command`, returning stdout/stderr and an exit status.
//! Sandbox policy is left to the host.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, RwLock};

use crate::Result;

#[derive(Debug, Clone, PartialEq)]
pub struct ShellRequest {
    pub command: String,
    pub cwd: Option<PathBuf>,
    pub timeout_ms: Option<u64>,
    /// Optional per-stream output cap (R3-IV05). None keeps legacy behaviour.
    pub max_output_bytes: Option<usize>,
}

impl ShellRequest {
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            cwd: None,
            timeout_ms: None,
            max_output_bytes: None,
        }
    }

    pub fn in_dir(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn with_timeout(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }

    pub fn with_max_output_bytes(mut self, limit: usize) -> Self {
        self.max_output_bytes = Some(limit);
        self
    }
}

/// Truncate a stream to `limit` bytes without breaking UTF-8, appending a
/// marker (included in the budget) so callers can see the output was cut.
/// Drain a child stdio pipe to EOF while capping retained bytes when
/// `max_output_bytes` is set. Excess bytes are still read and discarded so the
/// child never blocks on a full OS pipe or receives SIGPIPE.
async fn drain_pipe_bounded<R>(
    mut pipe: R,
    max_output_bytes: Option<usize>,
) -> std::io::Result<Vec<u8>>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    // Keep up to `limit + 4` bytes so `truncate_output` can detect overflow
    // (`len > limit`) without splitting a trailing multi-byte UTF-8 sequence.
    let retain_cap = max_output_bytes.map(|limit| limit.saturating_add(4));
    let mut retained = Vec::new();
    let mut scratch = [0u8; 8192];
    loop {
        let read = pipe.read(&mut scratch).await?;
        if read == 0 {
            break;
        }
        match retain_cap {
            None => retained.extend_from_slice(&scratch[..read]),
            Some(cap) => {
                if retained.len() < cap {
                    let take = (cap - retained.len()).min(read);
                    retained.extend_from_slice(&scratch[..take]);
                }
            }
        }
    }
    Ok(retained)
}

async fn join_pipe_task(
    task: Option<tokio::task::JoinHandle<std::io::Result<Vec<u8>>>>,
    stream: &str,
) -> std::result::Result<Vec<u8>, ShellError> {
    let Some(task) = task else {
        return Ok(Vec::new());
    };
    task.await
        .map_err(|error| ShellError::Spawn(format!("{stream} reader task failed: {error}")))?
        .map_err(|error| ShellError::Spawn(format!("{stream} read failed: {error}")))
}

fn truncate_output(text: &mut String, limit: Option<usize>) {
    let Some(limit) = limit else {
        return;
    };
    const MARKER: &str = "…[truncated]";
    if text.len() <= limit {
        return;
    }
    if limit < MARKER.len() {
        let mut cut = limit.min(text.len());
        while cut > 0 && !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
        return;
    }
    let budget = limit - MARKER.len();
    let mut cut = budget.min(text.len());
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    text.truncate(cut);
    text.push_str(MARKER);
}

#[derive(Debug, Clone, PartialEq)]
pub struct ShellSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ShellResult {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
    pub success: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ShellError {
    InvalidCommand(String),
    Spawn(String),
    TimedOut(u64),
    /// A timeout fired but kill/reap of the child failed. The timeout fact is
    /// preserved structurally; `cleanup` names the failing step (swarm review
    /// R7-ER09).
    TimedOutCleanupFailed {
        timeout_ms: u64,
        cleanup: String,
    },
}

impl ShellError {
    /// The configured timeout budget, when this is a timeout error. Kept out
    /// of `Display` to avoid retry misdetection on 3-digit values; read it
    /// structurally instead (swarm review R18-ER04).
    pub fn timeout_ms(&self) -> Option<u64> {
        match self {
            Self::TimedOut(ms) => Some(*ms),
            Self::TimedOutCleanupFailed { timeout_ms, .. } => Some(*timeout_ms),
            _ => None,
        }
    }
}

impl std::fmt::Display for ShellError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidCommand(message) => write!(f, "invalid command: {message}"),
            Self::Spawn(message) => write!(f, "failed to spawn: {message}"),
            Self::TimedOut(_ms) => write!(f, "command timed out"),
            Self::TimedOutCleanupFailed { cleanup, .. } => {
                // Do not embed the 3-digit ms value (retry misdetection).
                write!(f, "command timed out; cleanup failed: {cleanup}")
            }
        }
    }
}

impl std::error::Error for ShellError {}

#[derive(Default)]
struct ShellState {
    default_cwd: Option<PathBuf>,
}

/// The shell execution seam.
#[derive(Default, Clone)]
pub struct Shell {
    state: Arc<RwLock<ShellState>>,
}

impl Shell {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_default_cwd(&self, cwd: impl Into<PathBuf>) {
        self.state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .default_cwd = Some(cwd.into());
    }

    /// Resolve a request into a concrete program + argv. Uses `sh -c` on
    /// Unix and `cmd /C` on Windows, matching a typical shell executor.
    pub fn resolve(&self, request: &ShellRequest) -> std::result::Result<ShellSpec, ShellError> {
        if request.command.trim().is_empty() {
            return Err(ShellError::InvalidCommand(
                "command must not be empty".to_string(),
            ));
        }
        let cwd = request.cwd.clone().or_else(|| {
            self.state
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .default_cwd
                .clone()
        });
        #[cfg(windows)]
        let spec = ShellSpec {
            program: "cmd".to_string(),
            args: vec!["/C".to_string(), request.command.clone()],
            cwd,
        };
        #[cfg(not(windows))]
        let spec = ShellSpec {
            program: "sh".to_string(),
            args: vec!["-c".to_string(), request.command.clone()],
            cwd,
        };
        Ok(spec)
    }

    /// Execute a resolved spec synchronously.
    pub fn execute(&self, spec: &ShellSpec) -> std::result::Result<ShellResult, ShellError> {
        let mut command = Command::new(&spec.program);
        command.args(&spec.args);
        if let Some(cwd) = &spec.cwd {
            command.current_dir(cwd);
        }
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let output = command
            .output()
            .map_err(|error| ShellError::Spawn(error.to_string()))?;
        Ok(ShellResult {
            stdout: String::from_utf8_lossy(&output.stdout).to_string(),
            stderr: String::from_utf8_lossy(&output.stderr).to_string(),
            exit_code: output.status.code().unwrap_or(-1),
            success: output.status.success(),
        })
    }

    /// Convenience: resolve and execute in one call.
    pub fn run(&self, request: &ShellRequest) -> std::result::Result<ShellResult, ShellError> {
        let spec = self.resolve(request)?;
        let mut result = self.execute(&spec)?;
        truncate_output(&mut result.stdout, request.max_output_bytes);
        truncate_output(&mut result.stderr, request.max_output_bytes);
        Ok(result)
    }

    /// Resolve and execute with the request's timeout applied. The child is
    /// spawned via `tokio::process` so it can be killed (and reaped) when the
    /// deadline expires — `Command::output()` offers no cancellation (R3-IV02).
    /// `timeout_ms = None` keeps the legacy synchronous path.
    pub async fn run_with_timeout(
        &self,
        request: &ShellRequest,
    ) -> std::result::Result<ShellResult, ShellError> {
        let Some(timeout_ms) = request.timeout_ms else {
            return self.run(request);
        };
        if timeout_ms == 0 {
            return Err(ShellError::InvalidCommand(
                "timeout_ms must be positive".to_string(),
            ));
        }
        let spec = self.resolve(request)?;
        let mut command = tokio::process::Command::new(&spec.program);
        command.args(&spec.args);
        if let Some(cwd) = &spec.cwd {
            command.current_dir(cwd);
        }
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|error| ShellError::Spawn(error.to_string()))?;
        // Drain stdout and stderr concurrently with `child.wait()` so a child
        // producing more than the OS pipe buffer (~64 KiB on Linux) cannot
        // deadlock waiting for the parent to read, and cap retained bytes
        // during reading when `max_output_bytes` is set.
        let max_bytes = request.max_output_bytes;
        let stdout_task = child
            .stdout
            .take()
            .map(|pipe| tokio::spawn(drain_pipe_bounded(pipe, max_bytes)));
        let stderr_task = child
            .stderr
            .take()
            .map(|pipe| tokio::spawn(drain_pipe_bounded(pipe, max_bytes)));
        match tokio::time::timeout(std::time::Duration::from_millis(timeout_ms), child.wait()).await
        {
            Ok(Ok(status)) => {
                // Propagate a pipe read failure instead of returning a
                // partially captured output as if it were complete (swarm
                // review R4-ER07).
                let out = join_pipe_task(stdout_task, "stdout").await?;
                let err = join_pipe_task(stderr_task, "stderr").await?;
                let mut stdout_text = String::from_utf8_lossy(&out).to_string();
                let mut stderr_text = String::from_utf8_lossy(&err).to_string();
                truncate_output(&mut stdout_text, request.max_output_bytes);
                truncate_output(&mut stderr_text, request.max_output_bytes);
                Ok(ShellResult {
                    stdout: stdout_text,
                    stderr: stderr_text,
                    exit_code: status.code().unwrap_or(-1),
                    success: status.success(),
                })
            }
            Ok(Err(error)) => {
                if let Some(task) = stdout_task {
                    task.abort();
                }
                if let Some(task) = stderr_task {
                    task.abort();
                }
                Err(ShellError::Spawn(error.to_string()))
            }
            Err(_elapsed) => {
                // Fail closed: drop partial output, kill then reap the child.
                let kill_result = child.kill().await;
                let wait_result = child.wait().await;
                if let Some(task) = stdout_task {
                    task.abort();
                }
                if let Some(task) = stderr_task {
                    task.abort();
                }
                let mut cleanup = Vec::new();
                if let Err(error) = kill_result {
                    cleanup.push(format!("kill: {error}"));
                }
                if let Err(error) = wait_result {
                    cleanup.push(format!("wait: {error}"));
                }
                if cleanup.is_empty() {
                    Err(ShellError::TimedOut(timeout_ms))
                } else {
                    Err(ShellError::TimedOutCleanupFailed {
                        timeout_ms,
                        cleanup: cleanup.join("; "),
                    })
                }
            }
        }
    }
}

pub async fn provide(ctx: &crate::Context) -> Result<Shell> {
    let shell = Shell::new();
    ctx.provide("shell", shell.clone()).await?;
    Ok(shell)
}

#[cfg(test)]
mod tests {
    use super::truncate_output;

    #[test]
    fn truncate_output_none_and_within_limit_are_unchanged() {
        let mut s = "hello".to_string();
        truncate_output(&mut s, None);
        assert_eq!(s, "hello");

        truncate_output(&mut s, Some(5));
        assert_eq!(s, "hello");

        let mut empty = String::new();
        truncate_output(&mut empty, Some(0));
        assert_eq!(empty, "");
    }

    #[test]
    fn truncate_output_strictly_respects_limits_smaller_than_marker() {
        const MARKER_LEN: usize = "…[truncated]".len();
        assert_eq!(MARKER_LEN, 14);

        for limit in 0..MARKER_LEN {
            let mut ascii = "abcdefghijklmnopqrstuvwxyz".to_string();
            truncate_output(&mut ascii, Some(limit));
            assert!(
                ascii.len() <= limit,
                "ascii len {} exceeded limit {limit}",
                ascii.len()
            );
            assert_eq!(ascii, &"abcdefghijklmnopqrstuvwxyz"[..limit]);

            let mut jp = "あいうえおかきくけこ".to_string();
            truncate_output(&mut jp, Some(limit));
            assert!(
                jp.len() <= limit,
                "utf8 len {} exceeded limit {limit}",
                jp.len()
            );
            assert_eq!(jp.len() % 3, 0);

            let mut emoji = "🚀🔥🎉🌟".to_string();
            truncate_output(&mut emoji, Some(limit));
            assert!(
                emoji.len() <= limit,
                "emoji len {} exceeded limit {limit}",
                emoji.len()
            );
            assert_eq!(emoji.len() % 4, 0);
        }
    }

    #[test]
    fn truncate_output_appends_marker_when_limit_fits_marker() {
        let mut exact = "abcdefghijklmnopqrstuvwxyz".to_string();
        truncate_output(&mut exact, Some(14));
        assert_eq!(exact, "…[truncated]");
        assert_eq!(exact.len(), 14);

        let mut jp_exact = "あいうえおかきく".to_string();
        truncate_output(&mut jp_exact, Some(17));
        assert_eq!(jp_exact, "あ…[truncated]");
        assert_eq!(jp_exact.len(), 17);

        let mut jp_backoff = "あいうえおかきく".to_string();
        truncate_output(&mut jp_backoff, Some(16));
        assert_eq!(jp_backoff, "…[truncated]");
        assert!(jp_backoff.len() <= 16);
    }
}
