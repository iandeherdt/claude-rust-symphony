//! WORKFLOW.md loader (§5).
//!
//! Splits a leading YAML front matter block delimited by `---` from the Markdown prompt
//! body. Empty/missing front matter yields an empty config map, per §5.2.

use crate::error::WorkflowError;
use serde_yaml::Value as Yaml;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct WorkflowDefinition {
    /// Raw front matter as a YAML mapping (top-level config object).
    pub config: serde_yaml::Mapping,
    /// Trimmed Markdown body after front matter.
    pub prompt_template: String,
    /// Path that produced this workflow (used by `workspace.root` relative-path resolution).
    pub source_path: PathBuf,
}

impl WorkflowDefinition {
    pub fn load_from<P: AsRef<Path>>(path: P) -> Result<Self, WorkflowError> {
        let p = path.as_ref();
        let bytes = std::fs::read(p).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => WorkflowError::MissingFile(p.to_path_buf()),
            _ => WorkflowError::Parse(format!("read {}: {}", p.display(), e)),
        })?;
        let text = String::from_utf8(bytes)
            .map_err(|e| WorkflowError::Parse(format!("invalid utf-8: {}", e)))?;
        Self::parse(&text, p.to_path_buf())
    }

    pub fn parse(text: &str, source_path: PathBuf) -> Result<Self, WorkflowError> {
        let (config_map, body) = split_front_matter(text)?;
        Ok(Self {
            config: config_map,
            prompt_template: body.trim().to_string(),
            source_path,
        })
    }
}

/// Returns `(front-matter mapping, prompt body)` per §5.2. If the file does not start with
/// `---`, the entire content becomes the prompt body and the mapping is empty.
fn split_front_matter(text: &str) -> Result<(serde_yaml::Mapping, &str), WorkflowError> {
    // §5.2: "If file starts with `---`, parse lines until the next `---` as YAML front matter."
    // Treat this specifically as a leading line that is exactly `---`, optionally with CRLF.
    let trimmed_start = text.trim_start_matches('\u{feff}');
    let after = match trimmed_start.strip_prefix("---") {
        Some(rest) => match rest.strip_prefix('\n').or_else(|| rest.strip_prefix("\r\n")) {
            Some(r) => r,
            // `---something` is not a front-matter delimiter; fall through to body-only.
            None if rest.is_empty() => rest,
            None => return Ok((serde_yaml::Mapping::new(), text)),
        },
        None => return Ok((serde_yaml::Mapping::new(), text)),
    };

    // Find the closing `---` on its own line.
    let mut close: Option<(usize, usize)> = None;
    let mut byte_idx: usize = 0;
    for line in after.split_inclusive('\n') {
        let stripped = line.trim_end_matches(['\n', '\r']);
        if stripped == "---" {
            close = Some((byte_idx, byte_idx + line.len()));
            break;
        }
        byte_idx += line.len();
    }
    let (yaml_end, body_start) = match close {
        Some(p) => p,
        None => {
            return Err(WorkflowError::Parse(
                "front matter not terminated by `---`".into(),
            ));
        }
    };

    let yaml_text = &after[..yaml_end];
    let body = &after[body_start..];

    if yaml_text.trim().is_empty() {
        return Ok((serde_yaml::Mapping::new(), body));
    }

    let yaml: Yaml = serde_yaml::from_str(yaml_text)
        .map_err(|e| WorkflowError::Parse(format!("yaml: {}", e)))?;
    match yaml {
        Yaml::Mapping(m) => Ok((m, body)),
        Yaml::Null => Ok((serde_yaml::Mapping::new(), body)),
        _ => Err(WorkflowError::FrontMatterNotAMap),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_front_matter_and_body() {
        let text = "---\ntracker:\n  kind: linear\n---\nHello {{ issue.identifier }}\n";
        let wf = WorkflowDefinition::parse(text, PathBuf::from("WORKFLOW.md")).unwrap();
        assert_eq!(wf.prompt_template, "Hello {{ issue.identifier }}");
        let tracker = wf.config.get(Yaml::String("tracker".into())).unwrap();
        assert_eq!(
            tracker
                .as_mapping()
                .unwrap()
                .get(Yaml::String("kind".into()))
                .unwrap()
                .as_str()
                .unwrap(),
            "linear"
        );
    }

    #[test]
    fn body_only_no_front_matter() {
        let text = "Just a prompt.\n";
        let wf = WorkflowDefinition::parse(text, PathBuf::from("WORKFLOW.md")).unwrap();
        assert!(wf.config.is_empty());
        assert_eq!(wf.prompt_template, "Just a prompt.");
    }

    #[test]
    fn empty_front_matter_is_ok() {
        let text = "---\n---\nbody\n";
        let wf = WorkflowDefinition::parse(text, PathBuf::from("WORKFLOW.md")).unwrap();
        assert!(wf.config.is_empty());
        assert_eq!(wf.prompt_template, "body");
    }

    #[test]
    fn non_map_front_matter_errors() {
        let text = "---\n- one\n- two\n---\nbody\n";
        let err = WorkflowDefinition::parse(text, PathBuf::from("WORKFLOW.md")).unwrap_err();
        assert!(matches!(err, WorkflowError::FrontMatterNotAMap));
    }

    #[test]
    fn unterminated_front_matter_errors() {
        let text = "---\nfoo: bar\n";
        let err = WorkflowDefinition::parse(text, PathBuf::from("WORKFLOW.md")).unwrap_err();
        assert!(matches!(err, WorkflowError::Parse(_)));
    }
}
