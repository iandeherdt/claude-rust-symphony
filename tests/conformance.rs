//! Conformance tests covering the deterministic items in §17.
//!
//! Items that depend on a live Linear API or a real Codex app-server (the §17.8 "Real
//! Integration Profile") are intentionally skipped here.

use chrono::{TimeZone, Utc};
use symphony::config::RuntimeConfig;
use symphony::model::{dispatch_cmp, sanitize_workspace_key, BlockerRef, Issue};
use symphony::workflow::WorkflowDefinition;

fn issue(
    id: &str,
    identifier: &str,
    state: &str,
    priority: Option<i64>,
    created_at_unix: Option<i64>,
    blockers: Vec<BlockerRef>,
) -> Issue {
    Issue {
        id: id.into(),
        identifier: identifier.into(),
        title: "t".into(),
        description: None,
        priority,
        state: state.into(),
        branch_name: None,
        url: None,
        labels: vec![],
        blocked_by: blockers,
        created_at: created_at_unix.map(|s| Utc.timestamp_opt(s, 0).unwrap()),
        updated_at: None,
    }
}

// §17.1
#[test]
fn workflow_path_resolves_workspace_root_relative_to_workflow_file() {
    let dir = tempfile::tempdir().unwrap();
    let wf_path = dir.path().join("WORKFLOW.md");
    std::fs::write(
        &wf_path,
        "---\ntracker:\n  kind: linear\n  api_key: x\n  project_slug: p\nworkspace:\n  root: ./ws\n---\nbody",
    )
    .unwrap();
    let (_wf, cfg) = RuntimeConfig::load_from(&wf_path).unwrap();
    assert_eq!(cfg.workspace.root, dir.path().join("ws"));
}

// §17.1
#[test]
fn home_expansion_in_workspace_root() {
    let yaml = "---\ntracker:\n  kind: linear\n  api_key: x\n  project_slug: p\nworkspace:\n  root: ~/symphony_ws\n---\nbody";
    let wf = WorkflowDefinition::parse(yaml, std::path::PathBuf::from("WORKFLOW.md")).unwrap();
    let cfg = RuntimeConfig::from_workflow(&wf).unwrap();
    let home = std::env::var("HOME").unwrap();
    assert!(
        cfg.workspace.root.to_string_lossy().starts_with(&home),
        "expected expanded home in {:?}",
        cfg.workspace.root
    );
}

// §17.1
#[test]
fn codex_command_preserved_as_shell_string() {
    let yaml = "---\ntracker:\n  kind: linear\n  api_key: x\n  project_slug: p\ncodex:\n  command: codex --some flag\n---\nbody";
    let wf = WorkflowDefinition::parse(yaml, std::path::PathBuf::from("WORKFLOW.md")).unwrap();
    let cfg = RuntimeConfig::from_workflow(&wf).unwrap();
    assert_eq!(cfg.codex.command, "codex --some flag");
}

// §17.4 — dispatch sort: priority asc, created_at oldest, identifier tie-break
#[test]
fn dispatch_sort_priority_then_oldest_then_identifier() {
    let mut v = vec![
        issue("c", "C-3", "Todo", Some(2), Some(2_000), vec![]),
        issue("a", "C-1", "Todo", Some(1), Some(3_000), vec![]),
        issue("b", "C-2", "Todo", Some(1), Some(1_000), vec![]),
        issue("d", "C-4", "Todo", None, Some(0), vec![]),
        issue("e", "C-5", "Todo", Some(1), Some(1_000), vec![]),
    ];
    v.sort_by(dispatch_cmp);
    let order: Vec<&str> = v.iter().map(|i| i.identifier.as_str()).collect();
    // C-2 and C-5 share priority 1 + same created_at 1000; identifier tie-breaks (C-2 < C-5).
    assert_eq!(order, vec!["C-2", "C-5", "C-1", "C-3", "C-4"]);
}

// §17.2 — sanitization
#[test]
fn sanitization_only_keeps_allowed_chars() {
    assert_eq!(sanitize_workspace_key("ABC-123"), "ABC-123");
    assert_eq!(sanitize_workspace_key("MT_42.v1"), "MT_42.v1");
    assert_eq!(sanitize_workspace_key("X Y Z"), "X_Y_Z");
    assert_eq!(sanitize_workspace_key("path/with*odd:chars"), "path_with_odd_chars");
}

// §17.4 — blocker rule for Todo
#[test]
fn blocker_helper_is_terminal() {
    let terminal = vec!["Done".to_string(), "Cancelled".to_string()];
    let done_blocker = BlockerRef {
        id: None,
        identifier: None,
        state: Some("done".into()),
    };
    let active_blocker = BlockerRef {
        id: None,
        identifier: None,
        state: Some("In Progress".into()),
    };
    assert!(done_blocker.is_terminal(&terminal));
    assert!(!active_blocker.is_terminal(&terminal));
}

// §17.1 — defaults
#[test]
fn default_active_and_terminal_states_match_spec() {
    let yaml = "---\ntracker:\n  kind: linear\n  api_key: x\n  project_slug: p\n---\nbody";
    let wf = WorkflowDefinition::parse(yaml, std::path::PathBuf::from("WORKFLOW.md")).unwrap();
    let cfg = RuntimeConfig::from_workflow(&wf).unwrap();
    assert_eq!(cfg.tracker.active_states, vec!["Todo", "In Progress"]);
    assert_eq!(
        cfg.tracker.terminal_states,
        vec!["Closed", "Cancelled", "Canceled", "Duplicate", "Done"]
    );
}

// §17.1 — preflight surfaces missing keys
#[test]
fn preflight_missing_api_key_surfaces_typed_error() {
    let yaml = "---\ntracker:\n  kind: linear\n  project_slug: p\n---\nbody";
    let wf = WorkflowDefinition::parse(yaml, std::path::PathBuf::from("WORKFLOW.md")).unwrap();
    let cfg = RuntimeConfig::from_workflow(&wf).unwrap();
    assert!(cfg.validate_for_dispatch().is_err());
}
