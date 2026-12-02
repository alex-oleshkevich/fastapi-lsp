use notify::event::{ModifyKind, RenameMode};
use notify::{Event, EventKind, RecursiveMode, Watcher};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use tower_lsp_server::ls_types::FileChangeType;

/// Handle to the native watcher thread; watches workspace folders added later.
pub struct NativeWatcher {
    tx: std::sync::mpsc::Sender<Msg>,
}

impl NativeWatcher {
    /// Watch `root` and its subdirectories as well.
    pub fn watch(&self, root: PathBuf) {
        let _ = self.tx.send(Msg::Watch(root));
    }
}

enum Msg {
    Fs(Event),
    Watch(PathBuf),
}

/// Start a native file watcher via the `notify` crate on every workspace root.
/// Called when the client doesn't support dynamic `didChangeWatchedFiles` registration.
pub fn start(
    roots: Vec<PathBuf>,
    ignore: Vec<String>,
    tx_to_server: tokio::sync::mpsc::UnboundedSender<FileEvent>,
) -> NativeWatcher {
    let (tx, rx) = std::sync::mpsc::channel();
    let fs_tx = tx.clone();
    let spawned = std::thread::Builder::new()
        .name("fs-watcher".to_owned())
        .spawn(move || {
            let mut watcher = match notify::recommended_watcher(move |res| {
                if let Ok(event) = res {
                    let _ = fs_tx.send(Msg::Fs(event));
                }
            }) {
                Ok(w) => w,
                Err(e) => {
                    tracing::error!("notify watcher init failed: {e}");
                    return;
                }
            };
            let mut tree = Tree::new(ignore);
            for root in &roots {
                tree.add_root(&mut watcher, root);
            }
            for msg in rx {
                let events = match msg {
                    Msg::Watch(root) => {
                        tree.add_root(&mut watcher, &root);
                        continue;
                    }
                    Msg::Fs(event) => tree.on_event(&mut watcher, &event),
                };
                for event in events {
                    if tx_to_server.send(event).is_err() {
                        return; // the server is gone
                    }
                }
            }
        });
    if let Err(e) = spawned {
        tracing::error!("notify watcher thread failed to start: {e}");
    }
    NativeWatcher { tx }
}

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

/// The watched directories. Watches are non-recursive, so ignored trees such as `.venv` or
/// `node_modules` never register inotify watches; this set lets a moved directory drop the
/// watches of its whole subtree.
struct Tree {
    ignore: Vec<String>,
    watched: HashSet<PathBuf>,
}

impl Tree {
    fn new(ignore: Vec<String>) -> Self {
        Self {
            ignore,
            watched: HashSet::new(),
        }
    }

    fn add_root(&mut self, watcher: &mut impl Watcher, root: &Path) {
        match self.watch_tree(watcher, root, &mut Vec::new()) {
            Ok(()) => tracing::debug!("notify watcher started on {}", root.display()),
            Err(e) => tracing::error!("notify watch failed on {}: {e}", root.display()),
        }
    }

    /// Watch `dir` and every non-ignored subdirectory. Relevant files seen during the walk
    /// are appended to `found`.
    fn watch_tree(
        &mut self,
        watcher: &mut impl Watcher,
        dir: &Path,
        found: &mut Vec<PathBuf>,
    ) -> Result<(), notify::Error> {
        // Watch before listing: a file created in between is reported by the watch, the
        // listing, or both (a duplicate CREATED only re-reads the file).
        watcher.watch(dir, RecursiveMode::NonRecursive)?;
        self.watched.insert(dir.to_path_buf());
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Ok(());
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                if is_ignored_dir(&path, &self.ignore) {
                    continue;
                }
                // A subdirectory vanishing or being unreadable must not abort the whole watch.
                if let Err(e) = self.watch_tree(watcher, &path, found) {
                    tracing::debug!("notify watch skipped {}: {e}", path.display());
                }
            } else if file_type.is_file() && is_relevant(&path) {
                found.push(path);
            }
        }
        Ok(())
    }

    /// Drop the watches of `dir` and of every directory below it. True when `dir` was a
    /// watched directory.
    fn forget_under(&mut self, watcher: &mut impl Watcher, dir: &Path) -> bool {
        let gone: Vec<PathBuf> = self
            .watched
            .iter()
            .filter(|p| p.starts_with(dir))
            .cloned()
            .collect();
        for path in &gone {
            // The backend may have dropped it already (moved or deleted directory).
            let _ = watcher.unwatch(path);
            self.watched.remove(path);
        }
        !gone.is_empty()
    }

    /// File events for the server from one `notify` event.
    fn on_event(&mut self, watcher: &mut impl Watcher, event: &Event) -> Vec<FileEvent> {
        let renamed = match event.kind {
            // Backends that pair a rename report its `From` and `To` halves as well.
            EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => return Vec::new(),
            EventKind::Modify(ModifyKind::Name(_)) => true,
            _ => false,
        };
        let typ = match event.kind {
            EventKind::Create(_) => FileChangeType::CREATED,
            EventKind::Modify(_) => FileChangeType::CHANGED,
            EventKind::Remove(_) => FileChangeType::DELETED,
            _ => return Vec::new(),
        };
        let mut out = Vec::new();
        for path in &event.paths {
            if (renamed || matches!(event.kind, EventKind::Create(_))) && is_real_dir(path) {
                // A directory created or moved here: files written into it before its watch
                // existed produce no events of their own (`mkdir -p a/b && touch a/b/c.py`,
                // checkouts, archive extraction, `mv`): report what the walk finds (M6, F4S-4).
                if !is_ignored_dir(path, &self.ignore) {
                    let mut found = Vec::new();
                    if let Err(e) = self.watch_tree(watcher, path, &mut found) {
                        tracing::warn!("notify watch failed on {}: {e}", path.display());
                    }
                    out.extend(found.into_iter().map(|path| FileEvent {
                        path,
                        typ: FileChangeType::CREATED,
                    }));
                }
                continue;
            }
            if (renamed || typ == FileChangeType::DELETED) && self.forget_under(watcher, path) {
                // A watched directory moved away or was deleted: the server drops every file
                // it indexed below it (F4S-4).
                out.push(FileEvent {
                    path: path.clone(),
                    typ: FileChangeType::DELETED,
                });
                continue;
            }
            if is_relevant(path) {
                out.push(FileEvent {
                    path: path.clone(),
                    typ,
                });
            }
        }
        out
    }
}

/// Files whose changes can affect analysis: Python sources, templates, env files, configs.
/// Shared with the server's handling of client-reported events (F4S-7).
pub(crate) fn is_relevant(path: &Path) -> bool {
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
        let mut tree = Tree::new(vec!["venv".to_owned()]);
        tree.watch_tree(&mut watcher, &dir.path().join("pkg"), &mut found)
            .unwrap();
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
        Tree::new(Vec::new())
            .watch_tree(&mut watcher, &ws, &mut found)
            .unwrap();
        assert_eq!(
            found,
            vec![ws.join("main.py")],
            "nothing reported through the link"
        );
    }

    fn rename(from: &Path, to: &Path, mode: RenameMode) -> Event {
        let event = Event::new(EventKind::Modify(ModifyKind::Name(mode)));
        match mode {
            RenameMode::Both => event
                .add_path(from.to_path_buf())
                .add_path(to.to_path_buf()),
            RenameMode::To => event.add_path(to.to_path_buf()),
            _ => event.add_path(from.to_path_buf()),
        }
    }

    fn summary(events: Vec<FileEvent>) -> Vec<(PathBuf, FileChangeType)> {
        let mut out: Vec<_> = events.into_iter().map(|e| (e.path, e.typ)).collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// F4S-4: renaming a watched directory reports the old directory as deleted once, the
    /// files at the new location as created, and moves the watches along, in the event order
    /// inotify produces (From, To, paired Both, then the directory's own MOVE_SELF).
    #[test]
    fn directory_rename_reports_old_prefix_deleted_and_new_files_created() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join("pkg/sub")).unwrap();
        std::fs::write(ws.join("pkg/routes.py"), "x = 1\n").unwrap();
        std::fs::write(ws.join("pkg/sub/deep.py"), "x = 1\n").unwrap();
        std::fs::write(ws.join("pkg/notes.txt"), "").unwrap();
        let mut watcher =
            notify::recommended_watcher(|_: notify::Result<notify::Event>| {}).unwrap();
        let mut tree = Tree::new(Vec::new());
        tree.add_root(&mut watcher, &ws);

        let (old, new) = (ws.join("pkg"), ws.join("pkg2"));
        std::fs::rename(&old, &new).unwrap();
        let mut events = Vec::new();
        for mode in [RenameMode::From, RenameMode::To, RenameMode::Both] {
            events.extend(tree.on_event(&mut watcher, &rename(&old, &new, mode)));
        }
        events.extend(tree.on_event(&mut watcher, &rename(&old, &new, RenameMode::From)));
        assert_eq!(
            summary(events),
            vec![
                (old.clone(), FileChangeType::DELETED),
                (new.join("routes.py"), FileChangeType::CREATED),
                (new.join("sub/deep.py"), FileChangeType::CREATED),
            ]
        );
        let mut watched: Vec<_> = tree.watched.iter().cloned().collect();
        watched.sort();
        assert_eq!(watched, vec![ws.clone(), new.clone(), new.join("sub")]);

        // Moved out of the workspace: only the `From` half arrives.
        let outside = dir.path().join("elsewhere");
        std::fs::rename(&new, &outside).unwrap();
        let events = tree.on_event(&mut watcher, &rename(&new, &outside, RenameMode::From));
        assert_eq!(
            summary(events),
            vec![(new.clone(), FileChangeType::DELETED)]
        );
        assert_eq!(tree.watched.iter().collect::<Vec<_>>(), vec![&ws]);

        // A renamed file is re-read (and evicted when gone); irrelevant files are not reported.
        std::fs::write(ws.join("a.py"), "").unwrap();
        std::fs::rename(ws.join("a.py"), ws.join("b.py")).unwrap();
        let events = [RenameMode::From, RenameMode::To]
            .into_iter()
            .flat_map(|m| {
                tree.on_event(&mut watcher, &rename(&ws.join("a.py"), &ws.join("b.py"), m))
            })
            .collect();
        assert_eq!(
            summary(events),
            vec![
                (ws.join("a.py"), FileChangeType::CHANGED),
                (ws.join("b.py"), FileChangeType::CHANGED),
            ]
        );
    }
}
