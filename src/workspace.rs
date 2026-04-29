//! Workspace manager (§9). Sanitization, root-containment, lifecycle hooks.

use crate::config::{HooksConfig, WorkspaceConfig};
use crate::error::WorkspaceError;
use crate::hooks::{run_hook, run_hook_best_effort};
use crate::model::{sanitize_workspace_key, Workspace};
use std::path::{Path, PathBuf};
use tracing::{debug, info, warn};

#[derive(Debug, Clone)]
pub struct WorkspaceManager {
    pub root: PathBuf,
}

impl WorkspaceManager {
    pub fn new(workspace_cfg: &WorkspaceConfig) -> Self {
        Self {
            root: workspace_cfg.root.clone(),
        }
    }

    /// §9.2: ensure the per-issue workspace exists under `root`. `created_now` is `true`
    /// only if this call was the one that materialized the directory.
    pub async fn ensure_for_issue(
        &self,
        issue_identifier: &str,
        hooks: &HooksConfig,
    ) -> Result<Workspace, WorkspaceError> {
        let key = sanitize_workspace_key(issue_identifier);
        let path = self.root.join(&key);
        // Containment check (§9.5 Invariant 2).
        ensure_under_root(&self.root, &path)?;

        let created_now = match std::fs::metadata(&path) {
            Ok(meta) if meta.is_dir() => false,
            Ok(_) => return Err(WorkspaceError::NotADirectory(path)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir_all(&path)
                    .map_err(|e| WorkspaceError::CreateFailed(format!("mkdir: {}", e)))?;
                debug!(workspace = %path.display(), "created workspace");
                true
            }
            Err(e) => return Err(WorkspaceError::Io(e)),
        };

        let ws = Workspace {
            path,
            workspace_key: key,
            created_now,
        };

        if created_now {
            if let Some(script) = &hooks.after_create {
                if let Err(e) = run_hook("after_create", script, &ws.path, hooks.timeout_ms).await {
                    // §9.4: after_create failure is fatal — back out the directory we just made.
                    warn!(error = %e, "after_create hook failed; removing workspace");
                    let _ = std::fs::remove_dir_all(&ws.path);
                    return Err(e);
                }
            }
        }
        Ok(ws)
    }

    /// §8.5/§8.6: remove the workspace directory for a (possibly absent) issue. Runs
    /// `before_remove` first if configured.
    pub async fn remove_for_issue(&self, issue_identifier: &str, hooks: &HooksConfig) {
        let key = sanitize_workspace_key(issue_identifier);
        let path = self.root.join(&key);
        if ensure_under_root(&self.root, &path).is_err() {
            warn!(
                workspace = %path.display(),
                "refusing to remove workspace outside root"
            );
            return;
        }
        match std::fs::metadata(&path) {
            Ok(meta) if meta.is_dir() => {}
            _ => return,
        }
        if let Some(script) = &hooks.before_remove {
            run_hook_best_effort("before_remove", script, &path, hooks.timeout_ms).await;
        }
        match std::fs::remove_dir_all(&path) {
            Ok(()) => info!(workspace = %path.display(), "removed terminal workspace"),
            Err(e) => warn!(workspace = %path.display(), error = %e, "remove_dir_all failed"),
        }
    }
}

/// §9.5 Invariant 2 — `path` must be inside `root` after canonicalization.
fn ensure_under_root(root: &Path, path: &Path) -> Result<(), WorkspaceError> {
    let root_clean = clean_absolute(root);
    let path_clean = clean_absolute(path);
    if path_clean.starts_with(&root_clean) {
        Ok(())
    } else {
        Err(WorkspaceError::PathOutsideRoot { path: path.to_path_buf() })
    }
}

/// Make `p` absolute and remove `..` segments without requiring the path to exist.
fn clean_absolute(p: &Path) -> PathBuf {
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(p)
    };
    let mut out = PathBuf::new();
    for comp in abs.components() {
        use std::path::Component::*;
        match comp {
            Prefix(p) => out.push(p.as_os_str()),
            RootDir => out.push("/"),
            CurDir => {}
            ParentDir => {
                out.pop();
            }
            Normal(part) => out.push(part),
        }
    }
    out
}

/// §9.5 Invariant 1 — used right before launching the agent subprocess.
pub fn validate_agent_cwd(workspace_path: &Path, root: &Path) -> Result<(), WorkspaceError> {
    ensure_under_root(root, workspace_path)?;
    match std::fs::metadata(workspace_path) {
        Ok(m) if m.is_dir() => Ok(()),
        Ok(_) => Err(WorkspaceError::NotADirectory(workspace_path.to_path_buf())),
        Err(e) => Err(WorkspaceError::Io(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::sanitize_workspace_key;

    #[test]
    fn sanitization_replaces_disallowed_chars() {
        assert_eq!(sanitize_workspace_key("ABC-123"), "ABC-123");
        assert_eq!(sanitize_workspace_key("MT-649"), "MT-649");
        assert_eq!(sanitize_workspace_key("WT/foo bar"), "WT_foo_bar");
        assert_eq!(sanitize_workspace_key("../escape"), ".._escape");
    }

    #[test]
    fn ensure_under_root_rejects_traversal() {
        let root = std::env::temp_dir().join("symphony-test-root");
        let _ = std::fs::create_dir_all(&root);
        let bad = root.join("..").join("outside");
        assert!(matches!(
            ensure_under_root(&root, &bad),
            Err(WorkspaceError::PathOutsideRoot { .. })
        ));
        let good = root.join("inside");
        assert!(ensure_under_root(&root, &good).is_ok());
    }
}
