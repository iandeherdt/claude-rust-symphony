//! Tracing setup. Honors `RUST_LOG` (or `SYMPHONY_LOG`) and emits structured records
//! that include the standard issue/session context fields when callers attach them via
//! `tracing::Span`.

use tracing_subscriber::{fmt, prelude::*, EnvFilter};

pub fn init() {
    let filter = EnvFilter::try_from_env("SYMPHONY_LOG")
        .or_else(|_| EnvFilter::try_from_env("RUST_LOG"))
        .unwrap_or_else(|_| EnvFilter::new("info"));

    let registry = tracing_subscriber::registry().with(filter);

    if std::env::var("SYMPHONY_LOG_JSON").is_ok() {
        let layer = fmt::layer().json().with_current_span(true).with_span_list(false);
        registry.with(layer).init();
    } else {
        let layer = fmt::layer().with_target(false);
        registry.with(layer).init();
    }
}
