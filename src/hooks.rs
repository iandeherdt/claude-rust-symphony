//! Workspace hook execution (§9.4).
//!
//! Hooks are arbitrary shell scripts run inside the workspace cwd via `bash -lc`. The
//! caller decides whether a hook's failure is fatal or best-effort.

use crate::error::WorkspaceError;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::time::timeout;
use tracing::warn;

const STDERR_LOG_LIMIT: usize = 4096;

#[derive(Debug)]
pub struct HookOutcome {
    pub status: Option<i32>,
    pub stderr_truncated: String,
}

/// Run `script` with `cwd=workspace_path` under `bash -lc`, killing the child if it
/// outlives `timeout_ms`. The hook name is only used for logging/error context.
pub async fn run_hook(
    name: &'static str,
    script: &str,
    workspace_path: &Path,
    timeout_ms: u64,
) -> Result<HookOutcome, WorkspaceError> {
    let mut cmd = Command::new("bash");
    cmd.arg("-lc")
        .arg(script)
        .current_dir(workspace_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = cmd.spawn().map_err(|e| WorkspaceError::HookFailed {
        hook: name,
        status: None,
        stderr: format!("spawn: {}", e),
    })?;

    // Concurrently drain stdout/stderr so the child process never blocks on a full pipe.
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let drain_stdout = tokio::spawn(async move {
        if let Some(mut s) = stdout {
            let mut buf = Vec::new();
            let _ = s.read_to_end(&mut buf).await;
        }
    });
    let drain_stderr = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(mut s) = stderr {
            let _ = s.read_to_end(&mut buf).await;
        }
        buf
    });

    let wait_fut = child.wait();
    let result = timeout(Duration::from_millis(timeout_ms), wait_fut).await;

    let _ = drain_stdout.await;
    let stderr_buf = drain_stderr.await.unwrap_or_default();
    let mut stderr_str = String::from_utf8_lossy(&stderr_buf).into_owned();
    if stderr_str.len() > STDERR_LOG_LIMIT {
        stderr_str.truncate(STDERR_LOG_LIMIT);
        stderr_str.push_str("…<truncated>");
    }

    match result {
        Err(_) => {
            warn!(hook = name, ms = timeout_ms, "hook timed out");
            Err(WorkspaceError::HookTimeout { hook: name, ms: timeout_ms })
        }
        Ok(Err(e)) => Err(WorkspaceError::Io(e)),
        Ok(Ok(status)) => {
            if status.success() {
                Ok(HookOutcome {
                    status: status.code(),
                    stderr_truncated: stderr_str,
                })
            } else {
                Err(WorkspaceError::HookFailed {
                    hook: name,
                    status: status.code(),
                    stderr: stderr_str,
                })
            }
        }
    }
}

/// Run a hook and downgrade any failure to a warning (used for `after_run` and
/// `before_remove` per §9.4 failure semantics).
pub async fn run_hook_best_effort(
    name: &'static str,
    script: &str,
    workspace_path: &Path,
    timeout_ms: u64,
) {
    if let Err(e) = run_hook(name, script, workspace_path, timeout_ms).await {
        warn!(hook = name, error = %e, "hook failed (best-effort, continuing)");
    }
}
