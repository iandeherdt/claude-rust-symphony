//! Typed config layer (§5.3 + §6.1).
//!
//! `RuntimeConfig` is the typed view that the rest of the system consumes. It is derived
//! from `WorkflowDefinition.config`, which is a raw `serde_yaml::Mapping` that may contain
//! unknown extension keys. Defaults are applied for missing OPTIONAL fields. `$VAR`
//! resolution is performed only on values that explicitly contain `$VAR_NAME` (§6.1).

use crate::error::ConfigError;
use crate::workflow::WorkflowDefinition;
use serde::{Deserialize, Serialize};
use serde_yaml::Value as Yaml;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeConfig {
    pub tracker: TrackerConfig,
    pub polling: PollingConfig,
    pub workspace: WorkspaceConfig,
    pub hooks: HooksConfig,
    pub agent: AgentConfig,
    pub codex: CodexConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackerConfig {
    pub kind: Option<String>,
    pub endpoint: String,
    /// Resolved API key (after $VAR substitution). Empty string is treated as missing
    /// downstream during preflight validation; we keep the type as String for ergonomics.
    pub api_key: String,
    pub project_slug: Option<String>,
    pub active_states: Vec<String>,
    pub terminal_states: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PollingConfig {
    pub interval_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceConfig {
    pub root: PathBuf,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HooksConfig {
    pub after_create: Option<String>,
    pub before_run: Option<String>,
    pub after_run: Option<String>,
    pub before_remove: Option<String>,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentConfig {
    pub max_concurrent_agents: u32,
    pub max_turns: u32,
    pub max_retry_backoff_ms: u64,
    /// State name (lowercase) → positive integer cap. Invalid entries are silently dropped.
    pub max_concurrent_agents_by_state: HashMap<String, u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodexConfig {
    pub command: String,
    pub approval_policy: Option<serde_json::Value>,
    pub thread_sandbox: Option<serde_json::Value>,
    pub turn_sandbox_policy: Option<serde_json::Value>,
    pub turn_timeout_ms: u64,
    pub read_timeout_ms: u64,
    pub stall_timeout_ms: i64, // signed; <= 0 disables stall detection (§5.3.6)
}

impl RuntimeConfig {
    pub fn from_workflow(wf: &WorkflowDefinition) -> Result<Self, ConfigError> {
        let cfg = &wf.config;
        let workflow_dir = wf
            .source_path
            .parent()
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let tracker = parse_tracker(cfg)?;
        let polling = parse_polling(cfg)?;
        let workspace = parse_workspace(cfg, &workflow_dir)?;
        let hooks = parse_hooks(cfg)?;
        let agent = parse_agent(cfg)?;
        let codex = parse_codex(cfg)?;
        Ok(Self {
            tracker,
            polling,
            workspace,
            hooks,
            agent,
            codex,
        })
    }

    /// Reload-friendly variant: load WORKFLOW.md from path and derive the typed config.
    pub fn load_from<P: AsRef<Path>>(path: P) -> Result<(WorkflowDefinition, Self), ConfigError> {
        let wf = WorkflowDefinition::load_from(&path).map_err(ConfigError::Workflow)?;
        let rc = Self::from_workflow(&wf)?;
        Ok((wf, rc))
    }

    /// §6.3 dispatch preflight. Returns `Ok(())` if validations pass.
    pub fn validate_for_dispatch(&self) -> Result<(), ConfigError> {
        let kind = self
            .tracker
            .kind
            .as_deref()
            .ok_or(ConfigError::MissingTrackerKind)?;
        match kind {
            "linear" => {
                if self.tracker.api_key.trim().is_empty() {
                    return Err(ConfigError::MissingTrackerApiKey);
                }
                if self
                    .tracker
                    .project_slug
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("")
                    .is_empty()
                {
                    return Err(ConfigError::MissingTrackerProjectSlug);
                }
            }
            other => {
                return Err(ConfigError::UnsupportedTrackerKind(other.to_string()));
            }
        }
        if self.codex.command.trim().is_empty() {
            return Err(ConfigError::MissingCodexCommand);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------- helpers ----

fn get<'a>(map: &'a serde_yaml::Mapping, key: &str) -> Option<&'a Yaml> {
    map.get(Yaml::String(key.to_string()))
}

fn as_str(v: Option<&Yaml>) -> Option<&str> {
    v.and_then(|y| y.as_str())
}

fn as_str_list(v: Option<&Yaml>) -> Option<Vec<String>> {
    let seq = v?.as_sequence()?;
    let mut out = Vec::with_capacity(seq.len());
    for item in seq {
        if let Some(s) = item.as_str() {
            out.push(s.to_string());
        }
    }
    Some(out)
}

fn as_u64(v: Option<&Yaml>) -> Option<u64> {
    v.and_then(|y| y.as_u64())
}

fn as_i64(v: Option<&Yaml>) -> Option<i64> {
    v.and_then(|y| y.as_i64())
}

fn as_str_owned(v: Option<&Yaml>) -> Option<String> {
    as_str(v).map(|s| s.to_string())
}

fn nested_map<'a>(map: &'a serde_yaml::Mapping, key: &str) -> Option<&'a serde_yaml::Mapping> {
    map.get(Yaml::String(key.to_string())).and_then(|y| y.as_mapping())
}

/// Resolve `$VAR_NAME` indirection (§6.1). Only applied when the *whole* value is `$NAME`.
/// Empty resolution yields `Some("")`; callers decide whether empty == missing.
fn resolve_env_indirection(raw: &str) -> String {
    if let Some(name) = raw.strip_prefix('$') {
        if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return std::env::var(name).unwrap_or_default();
        }
    }
    raw.to_string()
}

/// Path coercion (§6.1). `~` is expanded; `$VAR` is expanded only for path/env-backed
/// values; relative paths resolve against `base_dir`.
fn coerce_path(raw: &str, base_dir: &Path) -> PathBuf {
    let with_var = if raw.contains('$') {
        shellexpand::env(raw)
            .map(|c| c.into_owned())
            .unwrap_or_else(|_| raw.to_string())
    } else {
        raw.to_string()
    };
    let with_home = shellexpand::tilde(&with_var).into_owned();
    let p = PathBuf::from(with_home);
    if p.is_absolute() {
        p
    } else {
        base_dir.join(p)
    }
}

// ----------------------------------------------------------------- per-section ----

fn parse_tracker(cfg: &serde_yaml::Mapping) -> Result<TrackerConfig, ConfigError> {
    let m = nested_map(cfg, "tracker");
    let kind = m
        .and_then(|m| as_str(get(m, "kind")))
        .map(str::to_string);
    let endpoint = m
        .and_then(|m| as_str_owned(get(m, "endpoint")))
        .unwrap_or_else(|| match kind.as_deref() {
            Some("linear") => "https://api.linear.app/graphql".to_string(),
            _ => String::new(),
        });
    let api_key_raw = m.and_then(|m| as_str_owned(get(m, "api_key")));
    let api_key = match api_key_raw {
        Some(raw) => resolve_env_indirection(&raw),
        None => match kind.as_deref() {
            // Canonical env var, §5.3.1.
            Some("linear") => std::env::var("LINEAR_API_KEY").unwrap_or_default(),
            _ => String::new(),
        },
    };
    let project_slug = m.and_then(|m| as_str_owned(get(m, "project_slug")));
    let active_states = m
        .and_then(|m| as_str_list(get(m, "active_states")))
        .unwrap_or_else(|| vec!["Todo".into(), "In Progress".into()]);
    let terminal_states = m
        .and_then(|m| as_str_list(get(m, "terminal_states")))
        .unwrap_or_else(|| {
            vec![
                "Closed".into(),
                "Cancelled".into(),
                "Canceled".into(),
                "Duplicate".into(),
                "Done".into(),
            ]
        });

    Ok(TrackerConfig {
        kind,
        endpoint,
        api_key,
        project_slug,
        active_states,
        terminal_states,
    })
}

fn parse_polling(cfg: &serde_yaml::Mapping) -> Result<PollingConfig, ConfigError> {
    let m = nested_map(cfg, "polling");
    let interval_ms = m.and_then(|m| as_u64(get(m, "interval_ms"))).unwrap_or(30_000);
    Ok(PollingConfig { interval_ms })
}

fn parse_workspace(
    cfg: &serde_yaml::Mapping,
    base_dir: &Path,
) -> Result<WorkspaceConfig, ConfigError> {
    let m = nested_map(cfg, "workspace");
    let raw = m.and_then(|m| as_str_owned(get(m, "root")));
    let path = match raw {
        Some(s) => coerce_path(&s, base_dir),
        None => std::env::temp_dir().join("symphony_workspaces"),
    };
    // Normalize to absolute (§5.3.3).
    let abs = if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .map_err(|e| ConfigError::InvalidValue(format!("cwd: {}", e)))?
            .join(path)
    };
    Ok(WorkspaceConfig { root: abs })
}

fn parse_hooks(cfg: &serde_yaml::Mapping) -> Result<HooksConfig, ConfigError> {
    let m = nested_map(cfg, "hooks");
    let timeout_ms = match m.and_then(|m| as_u64(get(m, "timeout_ms"))) {
        Some(v) if v > 0 => v,
        Some(_) => return Err(ConfigError::InvalidValue("hooks.timeout_ms".into())),
        None => 60_000,
    };
    Ok(HooksConfig {
        after_create: m.and_then(|m| as_str_owned(get(m, "after_create"))),
        before_run: m.and_then(|m| as_str_owned(get(m, "before_run"))),
        after_run: m.and_then(|m| as_str_owned(get(m, "after_run"))),
        before_remove: m.and_then(|m| as_str_owned(get(m, "before_remove"))),
        timeout_ms,
    })
}

fn parse_agent(cfg: &serde_yaml::Mapping) -> Result<AgentConfig, ConfigError> {
    let m = nested_map(cfg, "agent");
    let max_concurrent_agents = m
        .and_then(|m| as_u64(get(m, "max_concurrent_agents")))
        .unwrap_or(10) as u32;
    let max_turns = match m.and_then(|m| as_u64(get(m, "max_turns"))) {
        Some(v) if v > 0 => v as u32,
        Some(_) => return Err(ConfigError::InvalidValue("agent.max_turns".into())),
        None => 20,
    };
    let max_retry_backoff_ms = m
        .and_then(|m| as_u64(get(m, "max_retry_backoff_ms")))
        .unwrap_or(300_000);
    let by_state_yaml = m.and_then(|m| get(m, "max_concurrent_agents_by_state").and_then(Yaml::as_mapping));
    let mut by_state = HashMap::new();
    if let Some(map) = by_state_yaml {
        for (k, v) in map.iter() {
            if let (Some(state), Some(n)) = (k.as_str(), v.as_u64()) {
                if n > 0 {
                    by_state.insert(state.to_lowercase(), n as u32);
                }
            }
        }
    }
    Ok(AgentConfig {
        max_concurrent_agents,
        max_turns,
        max_retry_backoff_ms,
        max_concurrent_agents_by_state: by_state,
    })
}

fn parse_codex(cfg: &serde_yaml::Mapping) -> Result<CodexConfig, ConfigError> {
    let m = nested_map(cfg, "codex");
    let command = m
        .and_then(|m| as_str_owned(get(m, "command")))
        .unwrap_or_else(|| "codex app-server".to_string());
    let approval_policy = m
        .and_then(|m| get(m, "approval_policy"))
        .and_then(yaml_to_json);
    let thread_sandbox = m.and_then(|m| get(m, "thread_sandbox")).and_then(yaml_to_json);
    let turn_sandbox_policy = m
        .and_then(|m| get(m, "turn_sandbox_policy"))
        .and_then(yaml_to_json);
    let turn_timeout_ms = m
        .and_then(|m| as_u64(get(m, "turn_timeout_ms")))
        .unwrap_or(3_600_000);
    let read_timeout_ms = m
        .and_then(|m| as_u64(get(m, "read_timeout_ms")))
        .unwrap_or(5_000);
    let stall_timeout_ms = m
        .and_then(|m| as_i64(get(m, "stall_timeout_ms")))
        .unwrap_or(300_000);
    Ok(CodexConfig {
        command,
        approval_policy,
        thread_sandbox,
        turn_sandbox_policy,
        turn_timeout_ms,
        read_timeout_ms,
        stall_timeout_ms,
    })
}

fn yaml_to_json(y: &Yaml) -> Option<serde_json::Value> {
    serde_json::to_value(y).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn parse(yaml: &str) -> RuntimeConfig {
        let wf =
            WorkflowDefinition::parse(yaml, PathBuf::from("WORKFLOW.md")).expect("parse workflow");
        RuntimeConfig::from_workflow(&wf).expect("parse config")
    }

    #[test]
    fn defaults_apply_when_missing() {
        let rc = parse("---\ntracker:\n  kind: linear\n  api_key: literal\n  project_slug: x\n---\nbody\n");
        assert_eq!(rc.tracker.endpoint, "https://api.linear.app/graphql");
        assert_eq!(rc.tracker.active_states, vec!["Todo", "In Progress"]);
        assert_eq!(rc.polling.interval_ms, 30_000);
        assert_eq!(rc.agent.max_concurrent_agents, 10);
        assert_eq!(rc.agent.max_turns, 20);
        assert_eq!(rc.agent.max_retry_backoff_ms, 300_000);
        assert_eq!(rc.codex.command, "codex app-server");
        assert_eq!(rc.codex.turn_timeout_ms, 3_600_000);
        assert_eq!(rc.codex.read_timeout_ms, 5_000);
        assert_eq!(rc.codex.stall_timeout_ms, 300_000);
        assert_eq!(rc.hooks.timeout_ms, 60_000);
    }

    #[test]
    fn dollar_var_indirection() {
        std::env::set_var("SYM_TEST_API_KEY", "abc123");
        let rc = parse(
            "---\ntracker:\n  kind: linear\n  api_key: $SYM_TEST_API_KEY\n  project_slug: p\n---\nbody\n",
        );
        assert_eq!(rc.tracker.api_key, "abc123");
        std::env::remove_var("SYM_TEST_API_KEY");
    }

    #[test]
    fn empty_dollar_var_treated_as_missing_downstream() {
        std::env::remove_var("SYM_DEFINITELY_NOT_SET");
        let rc = parse(
            "---\ntracker:\n  kind: linear\n  api_key: $SYM_DEFINITELY_NOT_SET\n  project_slug: p\n---\nbody\n",
        );
        assert!(rc.tracker.api_key.is_empty());
        let err = rc.validate_for_dispatch().unwrap_err();
        assert!(matches!(err, ConfigError::MissingTrackerApiKey));
    }

    #[test]
    fn per_state_concurrency_normalizes_keys() {
        let rc = parse(
            "---\ntracker:\n  kind: linear\n  api_key: x\n  project_slug: p\nagent:\n  max_concurrent_agents_by_state:\n    \"In Progress\": 2\n    Todo: 5\n    Bad: 0\n    Other: -3\n---\nbody",
        );
        assert_eq!(
            rc.agent.max_concurrent_agents_by_state.get("in progress"),
            Some(&2)
        );
        assert_eq!(rc.agent.max_concurrent_agents_by_state.get("todo"), Some(&5));
        assert!(!rc.agent.max_concurrent_agents_by_state.contains_key("bad"));
        assert!(!rc.agent.max_concurrent_agents_by_state.contains_key("other"));
    }

    #[test]
    fn unsupported_tracker_kind_rejected_at_validation() {
        let rc = parse("---\ntracker:\n  kind: jira\n---\nbody\n");
        let err = rc.validate_for_dispatch().unwrap_err();
        assert!(matches!(err, ConfigError::UnsupportedTrackerKind(_)));
    }
}
