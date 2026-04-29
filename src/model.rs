//! Domain model — entities defined in §4 of the spec.
//!
//! Stable identifiers, normalization rules, and field shapes follow §4.1 / §4.2 verbatim.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

/// §4.1.1
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Issue {
    pub id: String,
    pub identifier: String,
    pub title: String,
    pub description: Option<String>,
    pub priority: Option<i64>,
    pub state: String,
    pub branch_name: Option<String>,
    pub url: Option<String>,
    pub labels: Vec<String>,
    pub blocked_by: Vec<BlockerRef>,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BlockerRef {
    pub id: Option<String>,
    pub identifier: Option<String>,
    pub state: Option<String>,
}

impl BlockerRef {
    /// True when blocker is in any of the provided terminal-state names (case-insensitive).
    pub fn is_terminal(&self, terminal_states: &[String]) -> bool {
        match &self.state {
            None => false,
            Some(s) => terminal_states
                .iter()
                .any(|t| t.eq_ignore_ascii_case(s)),
        }
    }
}

/// §4.1.4
#[derive(Debug, Clone)]
pub struct Workspace {
    pub path: PathBuf,
    pub workspace_key: String,
    pub created_now: bool,
}

/// §4.1.5
#[derive(Debug, Clone, Serialize)]
pub struct RunAttempt {
    pub issue_id: String,
    pub issue_identifier: String,
    pub attempt: Option<u32>,
    pub workspace_path: PathBuf,
    pub started_at: DateTime<Utc>,
    pub status: RunStatus,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub enum RunStatus {
    PreparingWorkspace,
    BuildingPrompt,
    LaunchingAgentProcess,
    InitializingSession,
    StreamingTurn,
    Finishing,
    Succeeded,
    Failed,
    TimedOut,
    Stalled,
    CanceledByReconciliation,
}

/// §4.1.6 — agent session metadata held while a worker is alive.
#[derive(Debug, Clone, Default, Serialize)]
pub struct LiveSession {
    pub session_id: Option<String>,
    pub thread_id: Option<String>,
    pub turn_id: Option<String>,
    pub codex_app_server_pid: Option<String>,
    pub last_codex_event: Option<String>,
    pub last_codex_timestamp: Option<DateTime<Utc>>,
    pub last_codex_message: Option<String>,
    pub codex_input_tokens: u64,
    pub codex_output_tokens: u64,
    pub codex_total_tokens: u64,
    pub last_reported_input_tokens: u64,
    pub last_reported_output_tokens: u64,
    pub last_reported_total_tokens: u64,
    pub turn_count: u32,
}

/// §4.1.7
#[derive(Debug, Clone, Serialize)]
pub struct RetryEntry {
    pub issue_id: String,
    pub identifier: String,
    pub attempt: u32,
    pub due_at_ms: u128,
    pub error: Option<String>,
    /// Tag so reconcile-driven scheduling can distinguish a normal continuation retry
    /// (1s fixed delay) from a failure-driven exponential one. The spec calls these out
    /// separately in §8.4 and the worker-exit flow in §16.6.
    pub kind: RetryKind,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub enum RetryKind {
    Continuation,
    Failure,
}

/// Running entry kept by the orchestrator under `running[issue_id]`.
#[derive(Debug, Clone)]
pub struct RunningEntry {
    pub identifier: String,
    pub issue: Issue,
    pub attempt: Option<u32>,
    pub started_at: DateTime<Utc>,
    pub session: LiveSession,
    /// Cancel handle the orchestrator drops to terminate the worker.
    /// Ownership lives in the orchestrator; the worker holds a clone of the watcher.
    pub cancel: tokio_util::sync::CancellationToken,
}

/// Aggregate token + runtime totals, §13.5.
#[derive(Debug, Clone, Default, Serialize)]
pub struct CodexTotals {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub seconds_running: f64,
}

/// §4.1.8 — single authoritative orchestrator-side state.
#[derive(Debug, Default)]
pub struct OrchestratorState {
    pub poll_interval_ms: u64,
    pub max_concurrent_agents: u32,
    pub running: HashMap<String, RunningEntry>,
    pub claimed: HashSet<String>,
    pub retry_attempts: HashMap<String, RetryEntry>,
    pub completed: HashSet<String>,
    pub codex_totals: CodexTotals,
    pub codex_rate_limits: Option<serde_json::Value>,
}

impl OrchestratorState {
    /// Number of running issues currently in a given (case-insensitive) tracker state.
    pub fn running_in_state(&self, state: &str) -> u32 {
        self.running
            .values()
            .filter(|r| r.issue.state.eq_ignore_ascii_case(state))
            .count() as u32
    }

    pub fn running_count(&self) -> u32 {
        self.running.len() as u32
    }
}

/// Workspace key normalization (§4.2 / §9.5 invariant 3).
pub fn sanitize_workspace_key(identifier: &str) -> String {
    let mut out = String::with_capacity(identifier.len());
    for c in identifier.chars() {
        if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
            out.push(c);
        } else {
            out.push('_');
        }
    }
    out
}

/// Issue → BTreeMap suitable for serialising into a Liquid render context (§12.2 says we
/// must convert keys to strings while preserving nested structure).
pub fn issue_to_liquid_value(issue: &Issue) -> liquid::Object {
    let mut obj = liquid::Object::new();
    obj.insert("id".into(), liquid::model::Value::scalar(issue.id.clone()));
    obj.insert(
        "identifier".into(),
        liquid::model::Value::scalar(issue.identifier.clone()),
    );
    obj.insert(
        "title".into(),
        liquid::model::Value::scalar(issue.title.clone()),
    );
    obj.insert(
        "description".into(),
        match &issue.description {
            Some(d) => liquid::model::Value::scalar(d.clone()),
            None => liquid::model::Value::Nil,
        },
    );
    obj.insert(
        "priority".into(),
        match issue.priority {
            Some(p) => liquid::model::Value::scalar(p),
            None => liquid::model::Value::Nil,
        },
    );
    obj.insert(
        "state".into(),
        liquid::model::Value::scalar(issue.state.clone()),
    );
    obj.insert(
        "branch_name".into(),
        match &issue.branch_name {
            Some(s) => liquid::model::Value::scalar(s.clone()),
            None => liquid::model::Value::Nil,
        },
    );
    obj.insert(
        "url".into(),
        match &issue.url {
            Some(s) => liquid::model::Value::scalar(s.clone()),
            None => liquid::model::Value::Nil,
        },
    );
    obj.insert(
        "labels".into(),
        liquid::model::Value::Array(
            issue
                .labels
                .iter()
                .map(|l| liquid::model::Value::scalar(l.clone()))
                .collect(),
        ),
    );
    let blockers: Vec<liquid::model::Value> = issue
        .blocked_by
        .iter()
        .map(|b| {
            let mut bobj = liquid::Object::new();
            bobj.insert(
                "id".into(),
                match &b.id {
                    Some(v) => liquid::model::Value::scalar(v.clone()),
                    None => liquid::model::Value::Nil,
                },
            );
            bobj.insert(
                "identifier".into(),
                match &b.identifier {
                    Some(v) => liquid::model::Value::scalar(v.clone()),
                    None => liquid::model::Value::Nil,
                },
            );
            bobj.insert(
                "state".into(),
                match &b.state {
                    Some(v) => liquid::model::Value::scalar(v.clone()),
                    None => liquid::model::Value::Nil,
                },
            );
            liquid::model::Value::Object(bobj)
        })
        .collect();
    obj.insert("blocked_by".into(), liquid::model::Value::Array(blockers));
    obj.insert(
        "created_at".into(),
        match issue.created_at {
            Some(ts) => liquid::model::Value::scalar(ts.to_rfc3339()),
            None => liquid::model::Value::Nil,
        },
    );
    obj.insert(
        "updated_at".into(),
        match issue.updated_at {
            Some(ts) => liquid::model::Value::scalar(ts.to_rfc3339()),
            None => liquid::model::Value::Nil,
        },
    );
    obj
}

/// Convenience: comparison of state names is always case-insensitive (§4.2).
pub fn state_in(needle: &str, haystack: &[String]) -> bool {
    haystack.iter().any(|s| s.eq_ignore_ascii_case(needle))
}

// `StateSnapshot` belongs to the OPTIONAL HTTP-server extension (§13.7); it is intentionally
// not implemented here. If you add it, ensure `RunningEntry` has a serializable view that
// excludes the `cancel` token.

/// Stable dispatch sort (§8.2). Lower priority numbers first; null priority sorts last.
pub fn dispatch_cmp(a: &Issue, b: &Issue) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let pa = a.priority.unwrap_or(i64::MAX);
    let pb = b.priority.unwrap_or(i64::MAX);
    match pa.cmp(&pb) {
        Ordering::Equal => match (a.created_at, b.created_at) {
            (Some(ca), Some(cb)) => ca.cmp(&cb),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        }
        .then(a.identifier.cmp(&b.identifier)),
        other => other,
    }
}

/// `attempt` integer for a freshly-promoted retry, given the previously-running entry.
pub fn next_attempt_after(prev: Option<u32>) -> u32 {
    match prev {
        None => 1,
        Some(n) => n.saturating_add(1),
    }
}

/// Mostly to make tests easy to write; real timestamps come from `Utc::now()` at runtime.
pub fn empty_totals() -> CodexTotals {
    CodexTotals::default()
}
