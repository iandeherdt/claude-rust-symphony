//! Agent-runner contract (§10).
//!
//! `AgentRunner` wraps {workspace, prompt, app-server client}. The orchestrator dispatches
//! a worker which calls `AgentRunner::run` and forwards `AgentEvent`s back over an mpsc
//! channel so the orchestrator can update live-session metrics and detect stalls.

pub mod codex;

use crate::error::AgentError;
use crate::model::Issue;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Single update emitted by the agent runner during a worker run. The shape mirrors
/// §10.4 — token totals are absolute thread totals when the underlying protocol exposes
/// them; the orchestrator deltas them against `last_reported_*` to avoid double counting.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentEvent {
    pub event: String,
    pub timestamp: DateTime<Utc>,
    pub codex_app_server_pid: Option<String>,
    pub thread_id: Option<String>,
    pub turn_id: Option<String>,
    pub message: Option<String>,
    pub usage: Option<UsageTotals>,
    pub rate_limits: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageTotals {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
}

/// Inputs to one worker run.
#[derive(Debug)]
pub struct AgentRunInput<'a> {
    pub issue: &'a Issue,
    pub attempt: Option<u32>,
    pub workspace_path: PathBuf,
    pub prompt: String,
    pub max_turns: u32,
    pub turn_timeout_ms: u64,
    pub read_timeout_ms: u64,
    pub codex_command: String,
    pub approval_policy: Option<serde_json::Value>,
    pub thread_sandbox: Option<serde_json::Value>,
    pub turn_sandbox_policy: Option<serde_json::Value>,
}

#[async_trait]
pub trait AgentRunner: Send + Sync {
    /// Run a worker session for `issue`. The runner is expected to:
    ///   * spawn the agent subprocess in `workspace_path`
    ///   * start a session, run the first turn with the rendered prompt, and continue
    ///     additional turns up to `max_turns` while the issue stays in an active state
    ///     (re-checking via `tracker_check`).
    ///   * push events into `tx`. Token counts SHOULD be absolute thread totals.
    /// On normal completion return `Ok(())`. On any failure return `Err`.
    /// Cancellation requested via `cancel` MUST stop the run promptly.
    async fn run(
        &self,
        input: AgentRunInput<'_>,
        tx: mpsc::UnboundedSender<AgentEvent>,
        cancel: CancellationToken,
        tracker_check: TrackerStateCheck<'_>,
    ) -> Result<(), AgentError>;
}

/// Callback used by the runner between continuation turns to refresh issue state via the
/// orchestrator's tracker (§16.5). Returning `Ok(false)` means "no longer active —
/// stop". Returning `Err` is treated as failure.
pub type TrackerStateCheck<'a> = Box<
    dyn Fn(&str) -> futures::future::BoxFuture<'a, Result<TrackerCheckResult, AgentError>>
        + Send
        + Sync
        + 'a,
>;

#[derive(Debug, Clone)]
pub struct TrackerCheckResult {
    /// Most-recent tracker state (case as returned by tracker).
    pub state: String,
    /// True iff `state` is in `active_states`.
    pub still_active: bool,
}
