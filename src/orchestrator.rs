//! Orchestrator (§7, §8, §16). Single-authority state machine.
//!
//! Architecture:
//!   * One `Orchestrator` task owns mutable `OrchestratorState` and processes commands
//!     received over an mpsc channel. No other task ever touches that state.
//!   * Workers (one per dispatched issue) report progress back as `Command::CodexUpdate`
//!     and exit reasons via `Command::WorkerExit`.
//!   * The poll tick (`Command::PollTick`) runs reconcile + dispatch sequentially.
//!   * Retry timers (`Command::RetryFire`) push themselves through the same channel so
//!     all mutations remain serialised.

use crate::agent::{AgentEvent, AgentRunInput, AgentRunner, TrackerCheckResult, TrackerStateCheck};
use crate::config::{HooksConfig, RuntimeConfig};
use crate::error::AgentError;
use crate::hooks::{run_hook, run_hook_best_effort};
use crate::model::{
    dispatch_cmp, next_attempt_after, state_in, Issue, LiveSession, OrchestratorState,
    RetryEntry, RetryKind, RunningEntry,
};
use crate::template::render_prompt;
use crate::tracker::Tracker;
use crate::workspace::{validate_agent_cwd, WorkspaceManager};
use chrono::Utc;
use futures::FutureExt;
use parking_lot::RwLock;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

const CONTINUATION_RETRY_DELAY_MS: u64 = 1_000;

/// Shared, hot-swappable typed config — updated by the file watcher.
pub type SharedConfig = Arc<RwLock<RuntimeConfig>>;

#[derive(Debug)]
pub enum Command {
    PollTick,
    RetryFire(String),
    WorkerExit { issue_id: String, reason: ExitReason },
    CodexUpdate { issue_id: String, event: AgentEvent },
    /// Replace tracked config (workflow file changed). Prompt template is also passed.
    ConfigReload {
        new_config: RuntimeConfig,
        new_prompt: String,
    },
    Shutdown,
}

#[derive(Debug, Clone)]
pub enum ExitReason {
    Normal,
    Failure(String),
    Stalled,
    CancelledByReconciliation,
}

pub struct Orchestrator {
    pub config: SharedConfig,
    pub prompt_template: Arc<RwLock<String>>,
    pub tracker: Arc<dyn Tracker>,
    pub agent: Arc<dyn AgentRunner>,
    pub workspace: WorkspaceManager,
    pub state: OrchestratorState,
    pub cmd_tx: mpsc::UnboundedSender<Command>,
    pub cmd_rx: mpsc::UnboundedReceiver<Command>,
}

impl Orchestrator {
    pub fn new(
        config: RuntimeConfig,
        prompt_template: String,
        tracker: Arc<dyn Tracker>,
        agent: Arc<dyn AgentRunner>,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let workspace = WorkspaceManager::new(&config.workspace);
        let state = OrchestratorState {
            poll_interval_ms: config.polling.interval_ms,
            max_concurrent_agents: config.agent.max_concurrent_agents,
            ..Default::default()
        };
        Self {
            config: Arc::new(RwLock::new(config)),
            prompt_template: Arc::new(RwLock::new(prompt_template)),
            tracker,
            agent,
            workspace,
            state,
            cmd_tx,
            cmd_rx,
        }
    }

    pub fn handle(&self) -> mpsc::UnboundedSender<Command> {
        self.cmd_tx.clone()
    }

    /// §16.1 startup: validate, terminal cleanup, schedule immediate tick, then loop.
    pub async fn run(mut self) {
        // Startup terminal cleanup (§8.6).
        self.startup_terminal_cleanup().await;

        // Kick off the first tick + recurring ticks.
        let tx = self.cmd_tx.clone();
        let interval_ms = self.state.poll_interval_ms.max(1);
        tokio::spawn(async move {
            // Immediate tick.
            let _ = tx.send(Command::PollTick);
            let mut interval = tokio::time::interval(Duration::from_millis(interval_ms));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // Skip the immediate first tick the interval emits (we already sent one).
            interval.tick().await;
            loop {
                interval.tick().await;
                if tx.send(Command::PollTick).is_err() {
                    break;
                }
            }
        });

        info!("orchestrator started");
        while let Some(cmd) = self.cmd_rx.recv().await {
            match cmd {
                Command::PollTick => {
                    self.on_poll_tick().await;
                }
                Command::RetryFire(issue_id) => {
                    self.on_retry_fire(&issue_id).await;
                }
                Command::WorkerExit { issue_id, reason } => {
                    self.on_worker_exit(&issue_id, reason);
                }
                Command::CodexUpdate { issue_id, event } => {
                    self.on_codex_update(&issue_id, event);
                }
                Command::ConfigReload {
                    new_config,
                    new_prompt,
                } => {
                    self.on_config_reload(new_config, new_prompt);
                }
                Command::Shutdown => {
                    info!("orchestrator shutting down");
                    self.shutdown().await;
                    break;
                }
            }
        }
    }

    async fn shutdown(&mut self) {
        // Cancel all running workers; drop will not run hooks.
        for entry in self.state.running.values() {
            entry.cancel.cancel();
        }
        // Best-effort wait — workers send WorkerExit which we no longer process here.
    }

    // -------------------------------------------------------------------- ticks --

    async fn on_poll_tick(&mut self) {
        // §16.2 — reconcile first.
        self.reconcile_running().await;

        let cfg_snapshot = self.config.read().clone();
        if let Err(e) = cfg_snapshot.validate_for_dispatch() {
            error!(error = %e, "dispatch_validation_failed; skipping dispatch this tick");
            return;
        }

        let candidates = match self.tracker.fetch_candidate_issues().await {
            Ok(v) => v,
            Err(e) => {
                error!(error = %e, "candidate_fetch_failed; skipping dispatch this tick");
                return;
            }
        };

        let mut sorted = candidates;
        sorted.sort_by(dispatch_cmp);

        for issue in sorted {
            if !self.has_global_slot() {
                break;
            }
            if !self.is_eligible(&issue, &cfg_snapshot) {
                continue;
            }
            if !self.has_state_slot(&issue.state, &cfg_snapshot) {
                continue;
            }
            self.dispatch(issue, None);
        }
    }

    async fn reconcile_running(&mut self) {
        // Part A: stall detection (§8.5).
        let cfg = self.config.read().clone();
        let stall_ms = cfg.codex.stall_timeout_ms;
        if stall_ms > 0 {
            let now = Utc::now();
            let stall_threshold = chrono::Duration::milliseconds(stall_ms);
            let stalled: Vec<String> = self
                .state
                .running
                .iter()
                .filter_map(|(id, entry)| {
                    let baseline = entry
                        .session
                        .last_codex_timestamp
                        .unwrap_or(entry.started_at);
                    if now - baseline > stall_threshold {
                        Some(id.clone())
                    } else {
                        None
                    }
                })
                .collect();
            for id in stalled {
                if let Some(entry) = self.state.running.get(&id) {
                    warn!(
                        issue_id = %id,
                        issue_identifier = %entry.identifier,
                        "stall_timeout: terminating worker"
                    );
                    entry.cancel.cancel();
                }
            }
        }

        // Part B: tracker state refresh (§8.5).
        let running_ids: Vec<String> = self.state.running.keys().cloned().collect();
        if running_ids.is_empty() {
            return;
        }
        let refreshed = match self.tracker.fetch_issue_states_by_ids(&running_ids).await {
            Ok(v) => v,
            Err(e) => {
                debug!(error = %e, "state_refresh_failed; keep workers running");
                return;
            }
        };
        let active = cfg.tracker.active_states.clone();
        let terminal = cfg.tracker.terminal_states.clone();
        for refreshed_issue in refreshed {
            let id = refreshed_issue.id.clone();
            let in_terminal = state_in(&refreshed_issue.state, &terminal);
            let in_active = state_in(&refreshed_issue.state, &active);
            if in_terminal {
                self.terminate_running(&id, true).await;
            } else if in_active {
                if let Some(entry) = self.state.running.get_mut(&id) {
                    entry.issue.state = refreshed_issue.state;
                    entry.issue.title = if !refreshed_issue.title.is_empty() {
                        refreshed_issue.title
                    } else {
                        entry.issue.title.clone()
                    };
                }
            } else {
                self.terminate_running(&id, false).await;
            }
        }
    }

    async fn terminate_running(&mut self, issue_id: &str, cleanup_workspace: bool) {
        if let Some(entry) = self.state.running.get(issue_id) {
            entry.cancel.cancel();
            if cleanup_workspace {
                let cfg = self.config.read().clone();
                self.workspace
                    .remove_for_issue(&entry.identifier, &cfg.hooks)
                    .await;
            }
        }
    }

    // --------------------------------------------------------------- dispatch --

    fn has_global_slot(&self) -> bool {
        self.state.running_count() < self.state.max_concurrent_agents
    }

    fn has_state_slot(&self, state: &str, cfg: &RuntimeConfig) -> bool {
        let key = state.to_lowercase();
        match cfg.agent.max_concurrent_agents_by_state.get(&key) {
            Some(cap) => self.state.running_in_state(state) < *cap,
            None => self.state.running_count() < cfg.agent.max_concurrent_agents,
        }
    }

    fn is_eligible(&self, issue: &Issue, cfg: &RuntimeConfig) -> bool {
        if issue.id.is_empty() || issue.identifier.is_empty() || issue.title.is_empty() {
            return false;
        }
        if !state_in(&issue.state, &cfg.tracker.active_states) {
            return false;
        }
        if state_in(&issue.state, &cfg.tracker.terminal_states) {
            return false;
        }
        if self.state.running.contains_key(&issue.id) {
            return false;
        }
        if self.state.claimed.contains(&issue.id) {
            return false;
        }
        // Blocker rule for Todo (§8.2).
        if issue.state.eq_ignore_ascii_case("Todo") && !issue.blocked_by.is_empty() {
            let any_non_terminal = issue
                .blocked_by
                .iter()
                .any(|b| !b.is_terminal(&cfg.tracker.terminal_states));
            if any_non_terminal {
                return false;
            }
        }
        true
    }

    fn dispatch(&mut self, issue: Issue, attempt: Option<u32>) {
        let cancel = CancellationToken::new();
        let entry = RunningEntry {
            identifier: issue.identifier.clone(),
            issue: issue.clone(),
            attempt,
            started_at: Utc::now(),
            session: LiveSession::default(),
            cancel: cancel.clone(),
        };
        let issue_id = issue.id.clone();
        self.state.running.insert(issue_id.clone(), entry);
        self.state.claimed.insert(issue_id.clone());
        self.state.retry_attempts.remove(&issue_id);

        info!(
            issue_id = %issue.id,
            issue_identifier = %issue.identifier,
            state = %issue.state,
            attempt = ?attempt,
            "dispatching"
        );

        // Spawn the worker. The worker holds its own clones of everything it needs.
        let cmd_tx = self.cmd_tx.clone();
        let agent = self.agent.clone();
        let tracker = self.tracker.clone();
        let cfg = self.config.clone();
        let prompt_template = self.prompt_template.clone();
        let hooks_cfg = cfg.read().hooks.clone();
        let workspace_mgr = self.workspace.clone();

        tokio::spawn(async move {
            let reason = run_worker(
                cfg,
                prompt_template,
                tracker,
                agent,
                workspace_mgr,
                hooks_cfg,
                issue.clone(),
                attempt,
                cancel,
                cmd_tx.clone(),
            )
            .await;
            let _ = cmd_tx.send(Command::WorkerExit {
                issue_id: issue.id,
                reason,
            });
        });
    }

    // ---------------------------------------------------------------- retries --

    fn on_worker_exit(&mut self, issue_id: &str, reason: ExitReason) {
        let entry = match self.state.running.remove(issue_id) {
            Some(e) => e,
            None => return,
        };
        let elapsed = Utc::now() - entry.started_at;
        self.state.codex_totals.seconds_running +=
            elapsed.num_milliseconds().max(0) as f64 / 1000.0;

        match reason {
            ExitReason::Normal => {
                self.state.completed.insert(issue_id.to_string());
                self.schedule_retry(
                    issue_id,
                    &entry.identifier,
                    1,
                    RetryKind::Continuation,
                    None,
                );
            }
            ExitReason::Failure(err) => {
                let attempt = next_attempt_after(entry.attempt);
                self.schedule_retry(
                    issue_id,
                    &entry.identifier,
                    attempt,
                    RetryKind::Failure,
                    Some(err),
                );
            }
            ExitReason::Stalled => {
                let attempt = next_attempt_after(entry.attempt);
                self.schedule_retry(
                    issue_id,
                    &entry.identifier,
                    attempt,
                    RetryKind::Failure,
                    Some("stalled".into()),
                );
            }
            ExitReason::CancelledByReconciliation => {
                // Don't retry — reconcile already decided this run is no longer eligible.
                self.state.claimed.remove(issue_id);
            }
        }
    }

    fn schedule_retry(
        &mut self,
        issue_id: &str,
        identifier: &str,
        attempt: u32,
        kind: RetryKind,
        error: Option<String>,
    ) {
        let cfg = self.config.read().clone();
        let delay_ms = match kind {
            RetryKind::Continuation => CONTINUATION_RETRY_DELAY_MS,
            RetryKind::Failure => exp_backoff_ms(attempt, cfg.agent.max_retry_backoff_ms),
        };
        let due_at_ms = Instant::now()
            .checked_add(Duration::from_millis(delay_ms))
            .map(|i| i.elapsed().as_millis())
            .unwrap_or(0)
            + delay_ms as u128;
        let entry = RetryEntry {
            issue_id: issue_id.to_string(),
            identifier: identifier.to_string(),
            attempt,
            due_at_ms,
            error,
            kind,
        };
        // Cancel existing timer by replacing the entry; the old fire will be a no-op
        // because we look up by id and skip if absent.
        self.state.retry_attempts.insert(issue_id.to_string(), entry);
        let id = issue_id.to_string();
        let tx = self.cmd_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            let _ = tx.send(Command::RetryFire(id));
        });
    }

    async fn on_retry_fire(&mut self, issue_id: &str) {
        let retry = match self.state.retry_attempts.remove(issue_id) {
            Some(r) => r,
            None => return,
        };
        let candidates = match self.tracker.fetch_candidate_issues().await {
            Ok(v) => v,
            Err(e) => {
                warn!(error = %e, "retry poll failed; rescheduling");
                self.schedule_retry(
                    issue_id,
                    &retry.identifier,
                    retry.attempt + 1,
                    RetryKind::Failure,
                    Some("retry poll failed".into()),
                );
                return;
            }
        };
        let issue = candidates.into_iter().find(|i| i.id == issue_id);
        let issue = match issue {
            Some(i) => i,
            None => {
                self.state.claimed.remove(issue_id);
                return;
            }
        };
        let cfg = self.config.read().clone();
        if !state_in(&issue.state, &cfg.tracker.active_states) {
            self.state.claimed.remove(issue_id);
            return;
        }
        if !self.has_global_slot() || !self.has_state_slot(&issue.state, &cfg) {
            self.schedule_retry(
                issue_id,
                &retry.identifier,
                retry.attempt + 1,
                RetryKind::Failure,
                Some("no available orchestrator slots".into()),
            );
            return;
        }
        let attempt = Some(retry.attempt);
        self.dispatch(issue, attempt);
    }

    // ------------------------------------------------------------- updates -----

    fn on_codex_update(&mut self, issue_id: &str, event: AgentEvent) {
        let totals_delta = self.compute_token_delta(issue_id, &event);
        if let Some(entry) = self.state.running.get_mut(issue_id) {
            entry.session.last_codex_event = Some(event.event.clone());
            entry.session.last_codex_timestamp = Some(event.timestamp);
            entry.session.last_codex_message = event.message.clone();
            entry.session.codex_app_server_pid = event.codex_app_server_pid.clone();
            if let Some(thread_id) = &event.thread_id {
                entry.session.thread_id = Some(thread_id.clone());
            }
            if let Some(turn_id) = &event.turn_id {
                entry.session.turn_id = Some(turn_id.clone());
                if let Some(thread) = &entry.session.thread_id {
                    entry.session.session_id = Some(format!("{}-{}", thread, turn_id));
                }
            }
            if event.event == "turn_completed" || event.event == "session_started" {
                entry.session.turn_count = entry.session.turn_count.saturating_add(
                    if event.event == "turn_completed" { 1 } else { 0 },
                );
            }
            if let Some(usage) = event.usage {
                entry.session.codex_input_tokens = usage.input_tokens;
                entry.session.codex_output_tokens = usage.output_tokens;
                entry.session.codex_total_tokens = usage.total_tokens;
                entry.session.last_reported_input_tokens = usage.input_tokens;
                entry.session.last_reported_output_tokens = usage.output_tokens;
                entry.session.last_reported_total_tokens = usage.total_tokens;
            }
        }
        // Apply absolute-totals delta to aggregate counters (§13.5).
        let CodexTotalsDelta { input, output, total } = totals_delta;
        self.state.codex_totals.input_tokens = self
            .state
            .codex_totals
            .input_tokens
            .saturating_add(input);
        self.state.codex_totals.output_tokens = self
            .state
            .codex_totals
            .output_tokens
            .saturating_add(output);
        self.state.codex_totals.total_tokens = self
            .state
            .codex_totals
            .total_tokens
            .saturating_add(total);
        if let Some(rl) = event.rate_limits {
            self.state.codex_rate_limits = Some(rl);
        }
    }

    fn compute_token_delta(&self, issue_id: &str, event: &AgentEvent) -> CodexTotalsDelta {
        let usage = match &event.usage {
            Some(u) => u,
            None => return CodexTotalsDelta::default(),
        };
        let prev = self
            .state
            .running
            .get(issue_id)
            .map(|e| {
                (
                    e.session.last_reported_input_tokens,
                    e.session.last_reported_output_tokens,
                    e.session.last_reported_total_tokens,
                )
            })
            .unwrap_or((0, 0, 0));
        CodexTotalsDelta {
            input: usage.input_tokens.saturating_sub(prev.0),
            output: usage.output_tokens.saturating_sub(prev.1),
            total: usage.total_tokens.saturating_sub(prev.2),
        }
    }

    fn on_config_reload(&mut self, new_config: RuntimeConfig, new_prompt: String) {
        info!("workflow.md reload — re-applying config");
        self.state.poll_interval_ms = new_config.polling.interval_ms;
        self.state.max_concurrent_agents = new_config.agent.max_concurrent_agents;
        self.workspace = WorkspaceManager::new(&new_config.workspace);
        *self.prompt_template.write() = new_prompt;
        *self.config.write() = new_config;
    }

    async fn startup_terminal_cleanup(&self) {
        let cfg = self.config.read().clone();
        let res = self
            .tracker
            .fetch_issues_by_states(&cfg.tracker.terminal_states)
            .await;
        match res {
            Ok(issues) => {
                for issue in issues {
                    self.workspace
                        .remove_for_issue(&issue.identifier, &cfg.hooks)
                        .await;
                }
            }
            Err(e) => {
                warn!(error = %e, "startup_terminal_fetch_failed (continuing)");
            }
        }
    }
}

#[derive(Debug, Default)]
struct CodexTotalsDelta {
    input: u64,
    output: u64,
    total: u64,
}

/// §8.4: failure backoff = min(10s * 2^(attempt-1), max_retry_backoff_ms).
pub fn exp_backoff_ms(attempt: u32, cap_ms: u64) -> u64 {
    let attempt = attempt.max(1);
    let factor: u64 = 1u64.checked_shl((attempt - 1).min(20)).unwrap_or(u64::MAX);
    let raw = 10_000u64.saturating_mul(factor);
    raw.min(cap_ms)
}

// ---------------------------------------------------------------- worker ---------

async fn run_worker(
    cfg: SharedConfig,
    prompt_template: Arc<RwLock<String>>,
    tracker: Arc<dyn Tracker>,
    agent: Arc<dyn AgentRunner>,
    workspace_mgr: WorkspaceManager,
    hooks: HooksConfig,
    issue: Issue,
    attempt: Option<u32>,
    cancel: CancellationToken,
    cmd_tx: mpsc::UnboundedSender<Command>,
) -> ExitReason {
    // Workspace.
    let ws = match workspace_mgr.ensure_for_issue(&issue.identifier, &hooks).await {
        Ok(w) => w,
        Err(e) => return ExitReason::Failure(format!("workspace error: {}", e)),
    };
    if let Err(e) = validate_agent_cwd(&ws.path, &workspace_mgr.root) {
        return ExitReason::Failure(format!("invalid_workspace_cwd: {}", e));
    }
    // before_run hook.
    if let Some(script) = hooks.before_run.clone() {
        if let Err(e) = run_hook("before_run", &script, &ws.path, hooks.timeout_ms).await {
            run_hook_best_effort_after(&hooks, &ws.path).await;
            return ExitReason::Failure(format!("before_run hook failed: {}", e));
        }
    }
    // Render prompt.
    let template = prompt_template.read().clone();
    let prompt = match render_prompt(&template, &issue, attempt) {
        Ok(p) => p,
        Err(e) => {
            run_hook_best_effort_after(&hooks, &ws.path).await;
            return ExitReason::Failure(format!("prompt error: {}", e));
        }
    };

    // Build agent input from a config snapshot (so config reloads mid-run don't trip us).
    let cfg_snap = cfg.read().clone();
    let input = AgentRunInput {
        issue: &issue,
        attempt,
        workspace_path: ws.path.clone(),
        prompt,
        max_turns: cfg_snap.agent.max_turns,
        turn_timeout_ms: cfg_snap.codex.turn_timeout_ms,
        read_timeout_ms: cfg_snap.codex.read_timeout_ms,
        codex_command: cfg_snap.codex.command.clone(),
        approval_policy: cfg_snap.codex.approval_policy.clone(),
        thread_sandbox: cfg_snap.codex.thread_sandbox.clone(),
        turn_sandbox_policy: cfg_snap.codex.turn_sandbox_policy.clone(),
    };

    // Channel for forwarding agent events into the orchestrator command channel.
    let (evt_tx, mut evt_rx) = mpsc::unbounded_channel::<AgentEvent>();
    let issue_id_for_forward = issue.id.clone();
    let cmd_tx_for_forward = cmd_tx.clone();
    tokio::spawn(async move {
        while let Some(evt) = evt_rx.recv().await {
            let _ = cmd_tx_for_forward.send(Command::CodexUpdate {
                issue_id: issue_id_for_forward.clone(),
                event: evt,
            });
        }
    });

    // Tracker check used between continuation turns.
    let tracker_for_check = tracker.clone();
    let active_states = cfg_snap.tracker.active_states.clone();
    let tracker_check: TrackerStateCheck<'_> = Box::new(move |id: &str| {
        let id = id.to_string();
        let tracker = tracker_for_check.clone();
        let active = active_states.clone();
        async move {
            let refreshed = tracker
                .fetch_issue_states_by_ids(&[id])
                .await
                .map_err(|e| AgentError::Response(format!("state refresh: {}", e)))?;
            match refreshed.into_iter().next() {
                Some(i) => Ok(TrackerCheckResult {
                    still_active: state_in(&i.state, &active),
                    state: i.state,
                }),
                None => Ok(TrackerCheckResult {
                    state: String::new(),
                    still_active: false,
                }),
            }
        }
        .boxed()
    });

    let agent_result = agent.run(input, evt_tx, cancel.clone(), tracker_check).await;
    run_hook_best_effort_after(&hooks, &ws.path).await;

    match agent_result {
        Ok(()) => ExitReason::Normal,
        Err(AgentError::TurnCancelled) if cancel.is_cancelled() => {
            ExitReason::CancelledByReconciliation
        }
        Err(e) => ExitReason::Failure(format!("{}", e)),
    }
}

async fn run_hook_best_effort_after(hooks: &HooksConfig, ws_path: &std::path::Path) {
    if let Some(script) = &hooks.after_run {
        run_hook_best_effort("after_run", script, ws_path, hooks.timeout_ms).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_caps_at_max() {
        assert_eq!(exp_backoff_ms(1, 300_000), 10_000);
        assert_eq!(exp_backoff_ms(2, 300_000), 20_000);
        assert_eq!(exp_backoff_ms(3, 300_000), 40_000);
        assert_eq!(exp_backoff_ms(4, 300_000), 80_000);
        assert_eq!(exp_backoff_ms(5, 300_000), 160_000);
        assert_eq!(exp_backoff_ms(6, 300_000), 300_000);
        assert_eq!(exp_backoff_ms(20, 300_000), 300_000);
    }

    #[test]
    fn backoff_respects_smaller_cap() {
        assert_eq!(exp_backoff_ms(3, 25_000), 25_000);
        assert_eq!(exp_backoff_ms(1, 5_000), 5_000);
    }
}
