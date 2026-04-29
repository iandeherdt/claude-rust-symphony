//! Linear GraphQL client (§11.2).
//!
//! The schema/field shape used here is the one referenced explicitly in the spec —
//! `project: { slugId: { eq: $projectSlug } }` for candidate selection and `[ID!]` for
//! state refresh. Linear's schema can drift; isolate query construction here so it can
//! be patched without touching the orchestrator.

use crate::config::TrackerConfig;
use crate::error::TrackerError;
use crate::model::{BlockerRef, Issue};
use crate::tracker::Tracker;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;

const PAGE_SIZE: u32 = 50;
const NETWORK_TIMEOUT: Duration = Duration::from_millis(30_000);

pub struct LinearClient {
    http: reqwest::Client,
    endpoint: String,
    api_key: String,
    project_slug: String,
    active_states: Vec<String>,
}

impl LinearClient {
    pub fn new(cfg: &TrackerConfig) -> Result<Self, TrackerError> {
        if cfg.api_key.trim().is_empty() {
            return Err(TrackerError::MissingApiKey);
        }
        let project_slug = cfg
            .project_slug
            .clone()
            .filter(|s| !s.trim().is_empty())
            .ok_or(TrackerError::MissingProjectSlug)?;
        let http = reqwest::Client::builder()
            .timeout(NETWORK_TIMEOUT)
            .build()
            .map_err(|e| TrackerError::Request(e.to_string()))?;
        Ok(Self {
            http,
            endpoint: cfg.endpoint.clone(),
            api_key: cfg.api_key.clone(),
            project_slug,
            active_states: cfg.active_states.clone(),
        })
    }

    async fn graphql(&self, body: Value) -> Result<Value, TrackerError> {
        let resp = self
            .http
            .post(&self.endpoint)
            .header("Authorization", &self.api_key)
            .header("Content-Type", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|e| TrackerError::Request(e.to_string()))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| TrackerError::UnknownPayload(format!("read body: {}", e)))?;
        if !status.is_success() {
            // Linear often returns 4xx with a JSON body that contains the actual GraphQL
            // error message; surface it so operators can see why the call was rejected.
            // §11.4 lists `linear_graphql_errors` separately for top-level GraphQL errors.
            let preview: String = text.chars().take(512).collect();
            return Err(TrackerError::GraphQl(format!(
                "http {}: {}",
                status.as_u16(),
                preview
            )));
        }
        let payload: Value = serde_json::from_str(&text)
            .map_err(|e| TrackerError::UnknownPayload(e.to_string()))?;
        if let Some(errs) = payload.get("errors") {
            return Err(TrackerError::GraphQl(errs.to_string()));
        }
        Ok(payload)
    }
}

#[async_trait]
impl Tracker for LinearClient {
    async fn fetch_candidate_issues(&self) -> Result<Vec<Issue>, TrackerError> {
        let mut all = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let body = json!({
                "query": CANDIDATES_QUERY,
                "variables": {
                    "projectSlug": self.project_slug,
                    "states": self.active_states,
                    "first": PAGE_SIZE,
                    "after": after,
                }
            });
            let resp = self.graphql(body).await?;
            let issues = resp
                .pointer("/data/issues")
                .ok_or_else(|| TrackerError::UnknownPayload("missing data.issues".into()))?;
            let nodes = issues
                .get("nodes")
                .and_then(|n| n.as_array())
                .ok_or_else(|| TrackerError::UnknownPayload("missing nodes array".into()))?;
            for n in nodes {
                if let Some(issue) = parse_full_issue(n) {
                    all.push(issue);
                }
            }
            let page_info = issues
                .get("pageInfo")
                .ok_or_else(|| TrackerError::UnknownPayload("missing pageInfo".into()))?;
            let has_next = page_info
                .get("hasNextPage")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !has_next {
                break;
            }
            let cursor = page_info
                .get("endCursor")
                .and_then(Value::as_str)
                .ok_or(TrackerError::MissingEndCursor)?;
            after = Some(cursor.to_string());
        }
        Ok(all)
    }

    async fn fetch_issues_by_states(&self, states: &[String]) -> Result<Vec<Issue>, TrackerError> {
        if states.is_empty() {
            return Ok(Vec::new());
        }
        let mut all = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let body = json!({
                "query": CANDIDATES_QUERY,
                "variables": {
                    "projectSlug": self.project_slug,
                    "states": states,
                    "first": PAGE_SIZE,
                    "after": after,
                }
            });
            let resp = self.graphql(body).await?;
            let issues = resp
                .pointer("/data/issues")
                .ok_or_else(|| TrackerError::UnknownPayload("missing data.issues".into()))?;
            let nodes = issues
                .get("nodes")
                .and_then(|n| n.as_array())
                .ok_or_else(|| TrackerError::UnknownPayload("missing nodes array".into()))?;
            for n in nodes {
                if let Some(issue) = parse_full_issue(n) {
                    all.push(issue);
                }
            }
            let page_info = issues
                .get("pageInfo")
                .ok_or_else(|| TrackerError::UnknownPayload("missing pageInfo".into()))?;
            let has_next = page_info
                .get("hasNextPage")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !has_next {
                break;
            }
            let cursor = page_info
                .get("endCursor")
                .and_then(Value::as_str)
                .ok_or(TrackerError::MissingEndCursor)?;
            after = Some(cursor.to_string());
        }
        Ok(all)
    }

    async fn fetch_issue_states_by_ids(
        &self,
        ids: &[String],
    ) -> Result<Vec<Issue>, TrackerError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let body = json!({
            "query": STATE_REFRESH_QUERY,
            "variables": { "ids": ids }
        });
        let resp = self.graphql(body).await?;
        let nodes = resp
            .pointer("/data/issues/nodes")
            .and_then(Value::as_array)
            .ok_or_else(|| TrackerError::UnknownPayload("missing data.issues.nodes".into()))?;
        let mut out = Vec::with_capacity(nodes.len());
        for n in nodes {
            if let Some(i) = parse_minimal_issue(n) {
                out.push(i);
            }
        }
        Ok(out)
    }
}

const CANDIDATES_QUERY: &str = r#"
query Candidates($projectSlug: String!, $states: [String!]!, $first: Int!, $after: String) {
  issues(
    first: $first
    after: $after
    filter: {
      project: { slugId: { eq: $projectSlug } }
      state: { name: { in: $states } }
    }
  ) {
    nodes {
      id
      identifier
      title
      description
      priority
      branchName
      url
      createdAt
      updatedAt
      state { name }
      labels { nodes { name } }
      inverseRelations {
        nodes {
          type
          issue { id identifier state { name } }
        }
      }
    }
    pageInfo { hasNextPage endCursor }
  }
}
"#;

const STATE_REFRESH_QUERY: &str = r#"
query StateRefresh($ids: [ID!]!) {
  issues(filter: { id: { in: $ids } }, first: 250) {
    nodes {
      id
      identifier
      title
      state { name }
    }
  }
}
"#;

fn parse_full_issue(n: &Value) -> Option<Issue> {
    let id = n.get("id")?.as_str()?.to_string();
    let identifier = n.get("identifier")?.as_str()?.to_string();
    let title = n.get("title")?.as_str()?.to_string();
    let state = n
        .pointer("/state/name")
        .and_then(Value::as_str)?
        .to_string();
    let description = n
        .get("description")
        .and_then(Value::as_str)
        .map(str::to_string);
    let priority = n.get("priority").and_then(|v| match v {
        Value::Number(num) => num.as_i64(),
        _ => None,
    });
    let branch_name = n.get("branchName").and_then(Value::as_str).map(str::to_string);
    let url = n.get("url").and_then(Value::as_str).map(str::to_string);
    let created_at = parse_iso(n.get("createdAt"));
    let updated_at = parse_iso(n.get("updatedAt"));

    let labels: Vec<String> = n
        .pointer("/labels/nodes")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|l| l.get("name").and_then(Value::as_str))
                .map(|s| s.to_lowercase())
                .collect()
        })
        .unwrap_or_default();

    // §11.3: blockers are derived from inverse relations where type == "blocks".
    let blocked_by: Vec<BlockerRef> = n
        .pointer("/inverseRelations/nodes")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|rel| {
                    rel.get("type")
                        .and_then(Value::as_str)
                        .map(|t| t.eq_ignore_ascii_case("blocks"))
                        .unwrap_or(false)
                })
                .filter_map(|rel| {
                    let issue = rel.get("issue")?;
                    Some(BlockerRef {
                        id: issue.get("id").and_then(Value::as_str).map(str::to_string),
                        identifier: issue
                            .get("identifier")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        state: issue
                            .pointer("/state/name")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    Some(Issue {
        id,
        identifier,
        title,
        description,
        priority,
        state,
        branch_name,
        url,
        labels,
        blocked_by,
        created_at,
        updated_at,
    })
}

fn parse_minimal_issue(n: &Value) -> Option<Issue> {
    let id = n.get("id")?.as_str()?.to_string();
    let identifier = n.get("identifier")?.as_str()?.to_string();
    let title = n
        .get("title")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_default();
    let state = n
        .pointer("/state/name")
        .and_then(Value::as_str)?
        .to_string();
    Some(Issue {
        id,
        identifier,
        title,
        description: None,
        priority: None,
        state,
        branch_name: None,
        url: None,
        labels: Vec::new(),
        blocked_by: Vec::new(),
        created_at: None,
        updated_at: None,
    })
}

fn parse_iso(v: Option<&Value>) -> Option<DateTime<Utc>> {
    let s = v?.as_str()?;
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

// `Deserialize` import is here only to satisfy the compiler in case future helpers want it.
#[allow(dead_code)]
#[derive(Deserialize)]
struct _Probe;
