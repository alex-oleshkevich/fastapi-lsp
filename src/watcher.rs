use notify::{EventKind, RecursiveMode, Watcher};
use std::path::{Path, PathBuf};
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

        if let Err(e) = watch_tree(&mut watcher, &root, &ignore, &mut Vec::new()) {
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
                    && is_real_dir(path)
                    && !is_ignored_dir(path, &ignore)
                {
                    // Files written into the new directory before its watch existed produce
                    // no events of their own (`mkdir -p a/b && touch a/b/c.py`, checkouts,
                    // archive extraction): report what the walk finds as created (M6).
                    let mut found = Vec::new();
                    if let Err(e) = watch_tree(&mut watcher, path, &ignore, &mut found) {
                        tracing::warn!("notify watch failed on {}: {e}", path.display());
                    }
                    for file in found {
                        let _ = tx_to_server.send(FileEvent {
                            path: file,
                            typ: FileChangeType::CREATED,
                        });
                    }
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

/// A directory itself, not a symlink to one: like the scan (`follow_links(false)`), the
/// watcher never follows a link, which could lead back into the workspace or to `/` (R3S-3).
fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

/// Watch `dir` and every non-ignored subdirectory (non-recursive watches, so ignored
/// trees such as `.venv` or `node_modules` never register inotify watches). Relevant files
/// seen during the walk are appended to `found`.
fn watch_tree(
    watcher: &mut impl Watcher,
    dir: &Path,
    ignore: &[String],
    found: &mut Vec<PathBuf>,
) -> Result<(), notify::Error> {
    // Watch before listing: a file created in between is reported by the watch, the listing,
    // or both (a duplicate CREATED only re-reads the file).
    watcher.watch(dir, RecursiveMode::NonRecursive)?;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            if is_ignored_dir(&path, ignore) {
                continue;
            }
            // A subdirectory vanishing or being unreadable must not abort the whole watch.
            if let Err(e) = watch_tree(watcher, &path, ignore, found) {
                tracing::debug!("notify watch skipped {}: {e}", path.display());
            }
        } else if file_type.is_file() && is_relevant(&path) {
            found.push(path);
        }
    }
    Ok(())
}

/// Files whose changes can affect analysis: Python sources, templates, env files, configs.
fn is_relevant(path: &Path) -> bool {
    let ext = path.extension().and_then(|e| e.to_str());
    let name = path.file_name().and_then(|n| n.to_str());
    matches!(ext, Some("py" | "html" | "jinja" | "jinja2" | "j2"))
        || name.is_some_and(|n| {
            crate::server::is_env_filename(n) || n == "pyproject.toml" || n == "fastapi-lsp.toml"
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
            "/p/.env-fastapi",
            "/p/.env-sample-fastapi",
            "/p/prod.env",
            "/p/pyproject.toml",
            "/p/fastapi-lsp.toml",
        ] {
            assert!(is_relevant(Path::new(p)), "{p}");
        }
        for p in [
            "/p/a.txt",
            "/p/other.toml",
            "/p/environment",
            "/p/a.pyc",
            "/p/.envrc",
        ] {
            assert!(!is_relevant(Path::new(p)), "{p}");
        }
    }

    #[test]
    fn ignored_dirs_are_matched_by_name() {
        let ignore = vec!["venv".to_owned(), "node_modules".to_owned()];
        assert!(is_ignored_dir(Path::new("/p/venv"), &ignore));
        assert!(!is_ignored_dir(Path::new("/p/src"), &ignore));
    }

    /// M6: a directory tree created before its watch existed is reported file by file.
    #[test]
    fn new_directory_walk_reports_existing_relevant_files() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("pkg/sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(dir.path().join("pkg/venv")).unwrap();
        std::fs::write(sub.join("c.py"), "x = 1\n").unwrap();
        std::fs::write(sub.join("notes.txt"), "").unwrap();
        std::fs::write(dir.path().join("pkg/venv/lib.py"), "").unwrap();
        let mut watcher =
            notify::recommended_watcher(|_: notify::Result<notify::Event>| {}).unwrap();
        let mut found = Vec::new();
        let ignore = vec!["venv".to_owned()];
        watch_tree(&mut watcher, &dir.path().join("pkg"), &ignore, &mut found).unwrap();
        assert_eq!(found, vec![sub.join("c.py")]);
    }

    /// R3S-3: a directory symlink is neither followed when it appears nor walked into.
    #[cfg(unix)]
    #[test]
    fn directory_symlinks_are_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(outside.join("pkg")).unwrap();
        std::fs::write(outside.join("pkg/m.py"), "x = 1\n").unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("main.py"), "x = 1\n").unwrap();
        let link = ws.join("ext");
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        assert!(link.is_dir(), "fixture: the link resolves to a directory");
        assert!(
            !is_real_dir(&link),
            "a new directory symlink must not be walked"
        );
        assert!(is_real_dir(&ws));
        let mut watcher =
            notify::recommended_watcher(|_: notify::Result<notify::Event>| {}).unwrap();
        let mut found = Vec::new();
        watch_tree(&mut watcher, &ws, &[], &mut found).unwrap();
        assert_eq!(
            found,
            vec![ws.join("main.py")],
            "nothing reported through the link"
        );
    }
}
