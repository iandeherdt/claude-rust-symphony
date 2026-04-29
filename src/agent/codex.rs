//! Codex app-server subprocess client (§10).
//!
//! Per §10 the wire protocol is the *targeted Codex app-server version's* protocol — the
//! spec explicitly forbids treating SPEC as the protocol schema. This implementation:
//!
//!   * Spawns `bash -lc <codex.command>` with `cwd=workspace_path` (§10.1).
//!   * Keeps stdout (protocol stream) separate from stderr (diagnostics) per §10.3.
//!   * Speaks a JSON-line request/response protocol that conforms to the *shape* the
//!     spec implies (start session, start turn, stream updates, end turn). Field names
//!     follow the Codex app-server convention and are kept narrow so they can be patched
//!     without touching the orchestrator.
//!   * Enforces `read_timeout_ms` on synchronous request/response and `turn_timeout_ms`
//!     on the streaming portion of a turn (§10.6).
//!
//! When wiring against a real Codex build, run
//!   codex app-server generate-json-schema --out <dir>
//! and update `methods` / payload field names below to match.

use super::{AgentEvent, AgentRunInput, AgentRunner, TrackerStateCheck, UsageTotals};
use crate::error::AgentError;
use async_trait::async_trait;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

const MAX_LINE_BYTES: usize = 10 * 1024 * 1024; // §10.1 RECOMMENDED max line size.

#[derive(Default)]
pub struct CodexAgentRunner;

impl CodexAgentRunner {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl AgentRunner for CodexAgentRunner {
    async fn run(
        &self,
        input: AgentRunInput<'_>,
        tx: mpsc::UnboundedSender<AgentEvent>,
        cancel: CancellationToken,
        tracker_check: TrackerStateCheck<'_>,
    ) -> Result<(), AgentError> {
        // Spawn the subprocess.
        let mut cmd = Command::new("bash");
        cmd.arg("-lc")
            .arg(&input.codex_command)
            .current_dir(&input.workspace_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => AgentError::CodexNotFound(input.codex_command.clone()),
            _ => AgentError::Io(e),
        })?;

        let pid = child.id().map(|p| p.to_string());
        let stdin = child.stdin.take().ok_or_else(|| AgentError::Response("no stdin".into()))?;
        let stdout = child.stdout.take().ok_or_else(|| AgentError::Response("no stdout".into()))?;
        let stderr = child.stderr.take();

        // Drain stderr to a tracing target so it stays out of the protocol stream.
        if let Some(mut s) = stderr {
            tokio::spawn(async move {
                use tokio::io::AsyncReadExt;
                let mut buf = [0u8; 4096];
                while let Ok(n) = s.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let chunk = String::from_utf8_lossy(&buf[..n]);
                    debug!(target: "codex.stderr", "{}", chunk.trim_end());
                }
            });
        }

        let mut session = CodexSession::new(child, stdin, stdout, pid.clone());

        // Initialize.
        let init_resp = session
            .request(
                "initialize",
                json!({
                    "client": { "name": "symphony", "version": env!("CARGO_PKG_VERSION") },
                    "approval_policy": input.approval_policy,
                    "thread_sandbox": input.thread_sandbox,
                }),
                Duration::from_millis(input.read_timeout_ms),
            )
            .await
            .map_err(|e| {
                let _ = tx.send(AgentEvent {
                    event: "startup_failed".into(),
                    timestamp: Utc::now(),
                    codex_app_server_pid: pid.clone(),
                    thread_id: None,
                    turn_id: None,
                    message: Some(e.to_string()),
                    usage: None,
                    rate_limits: None,
                });
                e
            })?;

        let thread_id = init_resp
            .get("thread_id")
            .and_then(Value::as_str)
            .map(str::to_string);

        // Run turns.
        let mut turn_idx: u32 = 1;
        let mut prompt = input.prompt.clone();
        loop {
            if cancel.is_cancelled() {
                let _ = session.notify("cancel", json!({ "reason": "orchestrator" })).await;
                return Err(AgentError::TurnCancelled);
            }

            let turn_resp = session
                .request(
                    "start_turn",
                    json!({
                        "thread_id": thread_id,
                        "prompt": prompt,
                        "title": format!("{}: {}", input.issue.identifier, input.issue.title),
                        "turn_sandbox_policy": input.turn_sandbox_policy,
                        "cwd": input.workspace_path,
                    }),
                    Duration::from_millis(input.read_timeout_ms),
                )
                .await?;
            let turn_id = turn_resp
                .get("turn_id")
                .and_then(Value::as_str)
                .map(str::to_string);

            if turn_idx == 1 {
                let _ = tx.send(AgentEvent {
                    event: "session_started".into(),
                    timestamp: Utc::now(),
                    codex_app_server_pid: pid.clone(),
                    thread_id: thread_id.clone(),
                    turn_id: turn_id.clone(),
                    message: None,
                    usage: None,
                    rate_limits: None,
                });
            }

            // Stream until the turn ends.
            let outcome = stream_turn(
                &mut session,
                &tx,
                pid.clone(),
                thread_id.clone(),
                turn_id.clone(),
                &cancel,
                Duration::from_millis(input.turn_timeout_ms),
            )
            .await?;

            match outcome {
                TurnOutcome::Completed => {}
                TurnOutcome::Failed(reason) => return Err(AgentError::TurnFailed(reason)),
                TurnOutcome::Cancelled => return Err(AgentError::TurnCancelled),
                TurnOutcome::InputRequired => return Err(AgentError::TurnInputRequired),
            }

            // Decide whether to continue.
            if turn_idx >= input.max_turns {
                break;
            }
            let check = (tracker_check)(&input.issue.id).await?;
            if !check.still_active {
                break;
            }

            // §7.1: continuation turns send continuation guidance, not the original prompt.
            prompt = format!(
                "Continue work on {} ({}). Issue state: {}. Use the existing context.",
                input.issue.identifier, input.issue.title, check.state
            );
            turn_idx += 1;
        }

        let _ = session.notify("shutdown", json!({})).await;
        let _ = session.child.kill().await;
        Ok(())
    }
}

// ---------------------------------------------------------------------- session ----

struct CodexSession {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    #[allow(dead_code)]
    pid: Option<String>,
    next_id: AtomicU64,
}

impl CodexSession {
    fn new(child: Child, stdin: ChildStdin, stdout: ChildStdout, pid: Option<String>) -> Self {
        Self {
            child,
            stdin,
            stdout: BufReader::with_capacity(64 * 1024, stdout),
            pid,
            next_id: AtomicU64::new(1),
        }
    }

    async fn request(
        &mut self,
        method: &str,
        params: Value,
        read_timeout: Duration,
    ) -> Result<Value, AgentError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        self.write_line(&frame).await?;
        // Wait for matching response, ignoring any notifications/streamed updates that
        // arrive before the response. (Streaming-only events are handled in stream_turn.)
        loop {
            let line = match timeout(read_timeout, self.read_line()).await {
                Err(_) => return Err(AgentError::ResponseTimeout),
                Ok(Err(e)) => return Err(e),
                Ok(Ok(None)) => return Err(AgentError::PortExit("eof during request".into())),
                Ok(Ok(Some(l))) => l,
            };
            let v: Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(e) => {
                    warn!(error = %e, "malformed codex line");
                    continue;
                }
            };
            if v.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(err) = v.get("error") {
                    return Err(AgentError::Response(err.to_string()));
                }
                return Ok(v.get("result").cloned().unwrap_or(Value::Null));
            }
            // Else: out-of-band notification we drop here; stream_turn collects them.
        }
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<(), AgentError> {
        let frame = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        self.write_line(&frame).await
    }

    async fn write_line(&mut self, frame: &Value) -> Result<(), AgentError> {
        let mut s = serde_json::to_string(frame)
            .map_err(|e| AgentError::Response(format!("serialize: {}", e)))?;
        s.push('\n');
        self.stdin.write_all(s.as_bytes()).await?;
        self.stdin.flush().await?;
        Ok(())
    }

    async fn read_line(&mut self) -> Result<Option<String>, AgentError> {
        let mut buf = String::new();
        let mut total = 0usize;
        loop {
            let mut chunk = String::new();
            let n = self.stdout.read_line(&mut chunk).await?;
            if n == 0 {
                return Ok(None);
            }
            total += n;
            if total > MAX_LINE_BYTES {
                return Err(AgentError::Response("line exceeded max size".into()));
            }
            buf.push_str(&chunk);
            if chunk.ends_with('\n') {
                return Ok(Some(buf.trim_end_matches(['\n', '\r']).to_string()));
            }
        }
    }
}

// ----------------------------------------------------------------- stream_turn ----

enum TurnOutcome {
    Completed,
    Failed(String),
    Cancelled,
    InputRequired,
}

async fn stream_turn(
    session: &mut CodexSession,
    tx: &mpsc::UnboundedSender<AgentEvent>,
    pid: Option<String>,
    thread_id: Option<String>,
    turn_id: Option<String>,
    cancel: &CancellationToken,
    turn_timeout: Duration,
) -> Result<TurnOutcome, AgentError> {
    let deadline = tokio::time::Instant::now() + turn_timeout;
    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                let _ = session.notify("cancel", json!({"reason": "orchestrator"})).await;
                return Ok(TurnOutcome::Cancelled);
            }
            _ = tokio::time::sleep_until(deadline) => {
                return Err(AgentError::TurnTimeout);
            }
            line = session.read_line() => {
                let line = match line? {
                    Some(l) => l,
                    None => return Err(AgentError::PortExit("eof during turn".into())),
                };
                let parsed: Value = match serde_json::from_str(&line) {
                    Ok(v) => v,
                    Err(_) => {
                        let _ = tx.send(AgentEvent {
                            event: "malformed".into(),
                            timestamp: Utc::now(),
                            codex_app_server_pid: pid.clone(),
                            thread_id: thread_id.clone(),
                            turn_id: turn_id.clone(),
                            message: Some(line),
                            usage: None,
                            rate_limits: None,
                        });
                        continue;
                    }
                };
                let evt = parsed
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or("other_message")
                    .to_string();
                let params = parsed.get("params").cloned().unwrap_or(Value::Null);

                let usage = extract_absolute_usage(&params);
                let rate_limits = params.get("rate_limits").cloned();
                let message = params
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_string);

                let _ = tx.send(AgentEvent {
                    event: evt.clone(),
                    timestamp: Utc::now(),
                    codex_app_server_pid: pid.clone(),
                    thread_id: thread_id.clone(),
                    turn_id: turn_id.clone(),
                    message,
                    usage,
                    rate_limits,
                });

                match evt.as_str() {
                    "turn_completed" => return Ok(TurnOutcome::Completed),
                    "turn_failed" | "turn_ended_with_error" => {
                        let reason = params
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("turn_failed")
                            .to_string();
                        return Ok(TurnOutcome::Failed(reason));
                    }
                    "turn_cancelled" => return Ok(TurnOutcome::Cancelled),
                    "turn_input_required" => return Ok(TurnOutcome::InputRequired),
                    _ => {}
                }
            }
        }
    }
}

/// §13.5: prefer absolute thread totals (e.g. `thread/tokenUsage/updated`); ignore
/// delta-shaped fields (`last_token_usage`).
fn extract_absolute_usage(params: &Value) -> Option<UsageTotals> {
    let candidates = [
        params.pointer("/total_token_usage"),
        params.pointer("/token_usage/total"),
        params.pointer("/usage"), // only treated as absolute if event semantics define it as such; conservative.
    ];
    for c in candidates.into_iter().flatten() {
        let input = c
            .get("input_tokens")
            .or_else(|| c.get("input"))
            .and_then(Value::as_u64);
        let output = c
            .get("output_tokens")
            .or_else(|| c.get("output"))
            .and_then(Value::as_u64);
        let total = c
            .get("total_tokens")
            .or_else(|| c.get("total"))
            .and_then(Value::as_u64);
        if input.is_some() || output.is_some() || total.is_some() {
            return Some(UsageTotals {
                input_tokens: input.unwrap_or(0),
                output_tokens: output.unwrap_or(0),
                total_tokens: total.unwrap_or_else(|| input.unwrap_or(0) + output.unwrap_or(0)),
            });
        }
    }
    None
}

// Force `Serialize`/`Deserialize` import to remain used.
#[allow(dead_code)]
#[derive(Serialize, Deserialize)]
struct _Probe;
