//! Strict prompt rendering (§5.4 / §12).
//!
//! `liquid` is Liquid-compatible and supports strict variable / strict filter modes via
//! `Parser::with_*`. Unknown variables and unknown filters fail rendering, matching §5.4.

use crate::error::TemplateError;
use crate::model::{issue_to_liquid_value, Issue};
use liquid::ParserBuilder;
use std::sync::OnceLock;

static PARSER: OnceLock<liquid::Parser> = OnceLock::new();

fn parser() -> &'static liquid::Parser {
    PARSER.get_or_init(|| {
        ParserBuilder::with_stdlib()
            .build()
            .expect("liquid parser builds")
    })
}

/// Strictly render `template` with `issue` and `attempt`.
///
/// Strictness here means: any reference to a variable other than `issue` / `attempt` (or
/// nested fields under `issue`) blows up at render time, and any filter not in the stdlib
/// blows up at parse time.
pub fn render_prompt(
    template: &str,
    issue: &Issue,
    attempt: Option<u32>,
) -> Result<String, TemplateError> {
    let template = if template.is_empty() {
        "You are working on an issue from Linear."
    } else {
        template
    };
    let parsed = parser()
        .parse(template)
        .map_err(|e| TemplateError::Parse(e.to_string()))?;

    let mut globals = liquid::Object::new();
    globals.insert(
        "issue".into(),
        liquid::model::Value::Object(issue_to_liquid_value(issue)),
    );
    globals.insert(
        "attempt".into(),
        match attempt {
            Some(n) => liquid::model::Value::scalar(n as i64),
            None => liquid::model::Value::Nil,
        },
    );

    parsed
        .render(&globals)
        .map_err(|e| TemplateError::Render(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{BlockerRef, Issue};

    fn fixture() -> Issue {
        Issue {
            id: "i1".into(),
            identifier: "ABC-1".into(),
            title: "Hello".into(),
            description: Some("desc".into()),
            priority: Some(2),
            state: "Todo".into(),
            branch_name: Some("foo/abc-1".into()),
            url: None,
            labels: vec!["bug".into()],
            blocked_by: vec![BlockerRef {
                id: Some("b1".into()),
                identifier: Some("ABC-9".into()),
                state: Some("Done".into()),
            }],
            created_at: None,
            updated_at: None,
        }
    }

    #[test]
    fn renders_basic_variables() {
        let out = render_prompt(
            "Issue {{ issue.identifier }} ({{ issue.state }}): {{ issue.title }}",
            &fixture(),
            None,
        )
        .unwrap();
        assert_eq!(out, "Issue ABC-1 (Todo): Hello");
    }

    #[test]
    fn iterates_labels() {
        let out = render_prompt(
            "{% for l in issue.labels %}{{ l }}{% endfor %}",
            &fixture(),
            None,
        )
        .unwrap();
        assert_eq!(out, "bug");
    }

    #[test]
    fn unknown_variable_errors() {
        let res = render_prompt("{{ no_such_var }}", &fixture(), None);
        assert!(res.is_err(), "expected render error, got {:?}", res);
    }

    #[test]
    fn unknown_filter_errors() {
        // `nope` is not in the liquid stdlib.
        let res = render_prompt("{{ issue.title | nope }}", &fixture(), None);
        assert!(res.is_err(), "expected parse error for unknown filter");
    }

    #[test]
    fn empty_template_falls_back() {
        let out = render_prompt("", &fixture(), Some(2)).unwrap();
        assert!(out.contains("issue from Linear"));
    }

    #[test]
    fn attempt_visible() {
        let out = render_prompt("attempt={{ attempt }}", &fixture(), Some(3)).unwrap();
        assert_eq!(out, "attempt=3");
        let out = render_prompt("first?{{ attempt }}", &fixture(), None).unwrap();
        assert_eq!(out, "first?");
    }
}
