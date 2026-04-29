//! Typed errors used across modules.
//!
//! The spec lists specific error class names (§5.5, §10.6, §11.4); we keep those names as
//! `kind` strings on `WorkflowError` / `TrackerError` / etc. so they show up verbatim in
//! operator-facing logs.

use std::path::PathBuf;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum WorkflowError {
    #[error("missing_workflow_file: {0}")]
    MissingFile(PathBuf),
    #[error("workflow_parse_error: {0}")]
    Parse(String),
    #[error("workflow_front_matter_not_a_map")]
    FrontMatterNotAMap,
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("unsupported_tracker_kind: {0}")]
    UnsupportedTrackerKind(String),
    #[error("missing_tracker_kind")]
    MissingTrackerKind,
    #[error("missing_tracker_api_key")]
    MissingTrackerApiKey,
    #[error("missing_tracker_project_slug")]
    MissingTrackerProjectSlug,
    #[error("missing_codex_command")]
    MissingCodexCommand,
    #[error("invalid_config_value: {0}")]
    InvalidValue(String),
    #[error("workflow: {0}")]
    Workflow(#[from] WorkflowError),
}

#[derive(Debug, Error)]
pub enum TemplateError {
    #[error("template_parse_error: {0}")]
    Parse(String),
    #[error("template_render_error: {0}")]
    Render(String),
}

#[derive(Debug, Error)]
pub enum TrackerError {
    #[error("unsupported_tracker_kind: {0}")]
    UnsupportedTrackerKind(String),
    #[error("missing_tracker_api_key")]
    MissingApiKey,
    #[error("missing_tracker_project_slug")]
    MissingProjectSlug,
    #[error("linear_api_request: {0}")]
    Request(String),
    #[error("linear_api_status: {0}")]
    Status(u16),
    #[error("linear_graphql_errors: {0}")]
    GraphQl(String),
    #[error("linear_unknown_payload: {0}")]
    UnknownPayload(String),
    #[error("linear_missing_end_cursor")]
    MissingEndCursor,
}

#[derive(Debug, Error)]
pub enum WorkspaceError {
    #[error("workspace_path_outside_root: {path:?}")]
    PathOutsideRoot { path: PathBuf },
    #[error("workspace_create_failed: {0}")]
    CreateFailed(String),
    #[error("workspace_path_not_directory: {0:?}")]
    NotADirectory(PathBuf),
    #[error("hook_failed: {hook} status={status:?} stderr={stderr}")]
    HookFailed {
        hook: &'static str,
        status: Option<i32>,
        stderr: String,
    },
    #[error("hook_timeout: {hook} after {ms} ms")]
    HookTimeout { hook: &'static str, ms: u64 },
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Error)]
pub enum AgentError {
    #[error("codex_not_found: {0}")]
    CodexNotFound(String),
    #[error("invalid_workspace_cwd: {0:?}")]
    InvalidWorkspaceCwd(PathBuf),
    #[error("response_timeout")]
    ResponseTimeout,
    #[error("turn_timeout")]
    TurnTimeout,
    #[error("port_exit: {0}")]
    PortExit(String),
    #[error("response_error: {0}")]
    Response(String),
    #[error("turn_failed: {0}")]
    TurnFailed(String),
    #[error("turn_cancelled")]
    TurnCancelled,
    #[error("turn_input_required")]
    TurnInputRequired,
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, anyhow::Error>;
