use notify::{EventKind, RecursiveMode, Watcher};
use std::path::Path;
use std::sync::Arc;
use tower_lsp_server::ls_types::FileChangeType;

use crate::state::WorkspaceState;

/// Start a native file watcher via the `notify` crate.
/// Called when the client doesn't support dynamic `didChangeWatchedFiles` registration.
#[allow(dead_code)]
pub fn start(
    state: Arc<WorkspaceState>,
    tx_to_server: tokio::sync::mpsc::UnboundedSender<FileEvent>,
) {
    let (root, ignore) = state
        .config
        .try_read()
        .ok()
        .map(|c| (c.workspace_root.clone(), c.scan_ignore.clone()))
        .unwrap_or_else(|| {
            (
                std::path::PathBuf::from("."),
                crate::config::DEFAULT_IGNORED_SCAN_DIRECTORIES
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect(),
            )
        });

    std::thread::spawn(move || {
        let (event_tx, event_rx) = std::sync::mpsc::channel();

        let mut watcher = match notify::recommended_watcher(move |res| {
            if let Ok(event) = res {
                let _ = event_tx.send(event);
            }
        }) {
            Ok(w) => w,
            Err(e) => {
                tracing::error!("notify watcher init failed: {e}");
                return;
            }
        };

        if let Err(e) = watch_tree(&mut watcher, &root, &ignore) {
            tracing::error!("notify watch failed on {}: {e}", root.display());
            return;
        }

        tracing::debug!("notify watcher started on {}", root.display());

        for event in event_rx {
            let typ = match event.kind {
                EventKind::Create(_) => FileChangeType::CREATED,
                EventKind::Modify(_) => FileChangeType::CHANGED,
                EventKind::Remove(_) => FileChangeType::DELETED,
                _ => continue,
            };

            for path in &event.paths {
                if matches!(event.kind, EventKind::Create(_))
                    && path.is_dir()
                    && !is_ignored_dir(path, &ignore)
                    && let Err(e) = watch_tree(&mut watcher, path, &ignore)
                {
                    tracing::warn!("notify watch failed on {}: {e}", path.display());
                }
                if !is_relevant(path) {
                    continue;
                }
                let _ = tx_to_server.send(FileEvent {
                    path: path.clone(),
                    typ,
                });
            }
        }
    });
}

#[allow(dead_code)]
pub struct FileEvent {
    pub path: std::path::PathBuf,
    pub typ: FileChangeType,
}

fn is_ignored_dir(dir: &Path, ignore: &[String]) -> bool {
    dir.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| ignore.iter().any(|i| i == n))
}

/// Watch `dir` and every non-ignored subdirectory (non-recursive watches, so ignored
/// trees such as `.venv` or `node_modules` never register inotify watches).
fn watch_tree(
    watcher: &mut impl Watcher,
    dir: &Path,
    ignore: &[String],
) -> Result<(), notify::Error> {
    watcher.watch(dir, RecursiveMode::NonRecursive)?;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
        if is_dir && !is_ignored_dir(&path, ignore) {
            // A subdirectory vanishing or being unreadable must not abort the whole watch.
            if let Err(e) = watch_tree(watcher, &path, ignore) {
                tracing::debug!("notify watch skipped {}: {e}", path.display());
            }
        }
    }
    Ok(())
}

/// Files whose changes can affect analysis: Python sources, templates, env files, configs.
fn is_relevant(path: &Path) -> bool {
    let ext = path.extension().and_then(|e| e.to_str());
    let name = path.file_name().and_then(|n| n.to_str());
    matches!(ext, Some("py" | "html" | "jinja" | "jinja2" | "j2" | "env"))
        || name.is_some_and(|n| {
            n == ".env"
                || n.starts_with(".env.")
                || n == "pyproject.toml"
                || n == "fastapi-lsp.toml"
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relevance_covers_templates_env_and_configs() {
        for p in [
            "/p/a.py",
            "/p/t/index.html",
            "/p/t/a.jinja",
            "/p/t/a.jinja2",
            "/p/t/a.j2",
            "/p/.env",
            "/p/.env.local",
            "/p/prod.env",
            "/p/pyproject.toml",
            "/p/fastapi-lsp.toml",
        ] {
            assert!(is_relevant(Path::new(p)), "{p}");
        }
        for p in ["/p/a.txt", "/p/other.toml", "/p/environment", "/p/a.pyc"] {
            assert!(!is_relevant(Path::new(p)), "{p}");
        }
    }

    #[test]
    fn ignored_dirs_are_matched_by_name() {
        let ignore = vec!["venv".to_owned(), "node_modules".to_owned()];
        assert!(is_ignored_dir(Path::new("/p/venv"), &ignore));
        assert!(!is_ignored_dir(Path::new("/p/src"), &ignore));
    }
}
