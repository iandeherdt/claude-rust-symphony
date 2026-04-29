//! Issue-tracker abstraction (§11). The orchestrator depends on the trait, not Linear
//! directly, so test fakes can be injected.

use crate::error::TrackerError;
use crate::model::Issue;
use async_trait::async_trait;

pub mod linear;

#[async_trait]
pub trait Tracker: Send + Sync {
    /// §11.1 (1): candidate issues in configured active states for the configured project.
    async fn fetch_candidate_issues(&self) -> Result<Vec<Issue>, TrackerError>;
    /// §11.1 (2): used for startup terminal cleanup.
    async fn fetch_issues_by_states(&self, states: &[String]) -> Result<Vec<Issue>, TrackerError>;
    /// §11.1 (3): minimal normalized issues by ID, used for active-run reconciliation.
    async fn fetch_issue_states_by_ids(
        &self,
        ids: &[String],
    ) -> Result<Vec<Issue>, TrackerError>;
}
