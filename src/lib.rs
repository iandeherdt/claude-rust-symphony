//! Symphony orchestrates coding-agent runs against an issue tracker.
//!
//! Module layout mirrors the layered design called out in §3.2 of the spec:
//!   * policy/config — `workflow`, `config`, `template`
//!   * coordination — `orchestrator`, `retry`
//!   * execution — `workspace`, `hooks`, `agent`
//!   * integration — `tracker`
//!   * observability — `logging`

pub mod agent;
pub mod config;
pub mod error;
pub mod hooks;
pub mod logging;
pub mod model;
pub mod orchestrator;
pub mod template;
pub mod tracker;
pub mod watch;
pub mod workflow;
pub mod workspace;
