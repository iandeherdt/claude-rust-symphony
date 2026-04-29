//! Filesystem watcher for `WORKFLOW.md` (§6.2). Debounces change events and pushes
//! `Command::ConfigReload` (or a logged warning if the reload is invalid).

use crate::config::RuntimeConfig;
use crate::orchestrator::Command;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::path::PathBuf;
use std::sync::mpsc as std_mpsc;
use std::time::Duration;
use tokio::sync::mpsc as tokio_mpsc;
use tracing::{error, info, warn};

const DEBOUNCE_MS: u64 = 250;

pub fn spawn_watcher(workflow_path: PathBuf, cmd_tx: tokio_mpsc::UnboundedSender<Command>) {
    // `Path::parent` returns `Some("")` for a bare filename like `WORKFLOW.md`; treat
    // both that and `None` as "watch cwd".
    let watch_dir = match workflow_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };

    std::thread::Builder::new()
        .name("symphony-watcher".into())
        .spawn(move || run_watcher_blocking(watch_dir, workflow_path, cmd_tx))
        .expect("spawn watcher thread");
}

fn run_watcher_blocking(
    watch_dir: PathBuf,
    workflow_path: PathBuf,
    cmd_tx: tokio_mpsc::UnboundedSender<Command>,
) {
    let (tx, rx) = std_mpsc::channel::<notify::Result<Event>>();
    let mut watcher: RecommendedWatcher = match notify::recommended_watcher(move |res| {
        let _ = tx.send(res);
    }) {
        Ok(w) => w,
        Err(e) => {
            error!(error = %e, "watcher_init_failed; hot reload disabled");
            return;
        }
    };

    if let Err(e) = watcher.watch(&watch_dir, RecursiveMode::NonRecursive) {
        error!(error = %e, dir = %watch_dir.display(), "watcher_watch_failed");
        return;
    }
    info!(dir = %watch_dir.display(), file = %workflow_path.display(), "watching workflow file");

    let target_name = workflow_path.file_name().map(|s| s.to_owned());
    loop {
        let evt = match rx.recv() {
            Ok(Ok(e)) => e,
            Ok(Err(e)) => {
                warn!(error = %e, "watcher_event_error");
                continue;
            }
            Err(_) => break,
        };
        if !is_relevant(&evt, target_name.as_deref()) {
            continue;
        }
        // Debounce: drain anything that's queued.
        std::thread::sleep(Duration::from_millis(DEBOUNCE_MS));
        while rx.try_recv().is_ok() {}

        match RuntimeConfig::load_from(&workflow_path) {
            Ok((wf, rc)) => {
                let _ = cmd_tx.send(Command::ConfigReload {
                    new_config: rc,
                    new_prompt: wf.prompt_template,
                });
            }
            Err(e) => {
                error!(error = %e, "workflow_reload_failed; keeping last good config");
            }
        }
    }
}

fn is_relevant(evt: &Event, target_name: Option<&std::ffi::OsStr>) -> bool {
    if !matches!(
        evt.kind,
        EventKind::Modify(_) | EventKind::Create(_) | EventKind::Remove(_) | EventKind::Any
    ) {
        return false;
    }
    match target_name {
        None => true,
        Some(name) => evt.paths.iter().any(|p| p.file_name() == Some(name)),
    }
}
