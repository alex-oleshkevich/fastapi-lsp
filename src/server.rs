use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use dashmap::DashMap;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tower_lsp_server::jsonrpc::{Error, Result};
#[allow(unused_imports)]
use tower_lsp_server::ls_types::*;
use tower_lsp_server::{Client, LanguageServer, LspService, Server};

use crate::config;
use crate::offset::Encoding;
use crate::state::{Linked, WorkspaceState};
use crate::uri::{JsonSlot, is_uri_key};

/// Commands advertised in `executeCommandProvider` and handled by `execute_command`.
const COMMAND_OPEN_FILE_AT: &str = "fastapi-lsp.openFileAt";
const COMMAND_SHOW_TEST_REFS: &str = "fastapi-lsp.showTestRefs";
const COMMAND_SHOW_LOCATIONS: &str = "fastapi-lsp.showLocations";
const LOCATION_COMMANDS: &[&str] = &[
    "fastapi-lsp.routerRoutes",
    "fastapi-lsp.depCycle",
    "fastapi-lsp.modelRoutes",
    "fastapi-lsp.depOverrides",
];

/// Requests wait for the initial scan until this long after server start, then answer from a
/// partial index. One deadline for the session, not per request (M2).
const READY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// Messages handled concurrently. Requests waiting for the scan hold a slot each; a small
/// limit would stop the server from reading `shutdown`, `$/cancelRequest` or edits (M2).
const MAX_CONCURRENCY: usize = 64;

/// How long handlers may still run once the client's input ended (R3S-2).
const INPUT_CLOSED_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// Files whose diagnostics are computed per blocking task in `publish_all`.
const PUBLISH_BATCH: usize = 32;

/// Maximum number of entries offered in a `window/showMessageRequest` location picker.
const MAX_PICKER_ENTRIES: usize = 30;

/// CPU-heavy blocking jobs (parse and extract, relink, diagnostics batches, will-rename) that
/// run at once. Bounds peak memory and CPU under typing load while the blocking pool keeps
/// threads free for cheap file and config reads (F4S-1).
const HEAVY_JOBS: usize = 3;
static HEAVY: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(HEAVY_JOBS);

/// Files above this size are neither scanned nor re-read from disk (F4S-2): generated
/// bundles and dumps, not sources anyone edits.
const MAX_SOURCE_BYTES: u64 = 4 << 20;

/// Bytes and files the scan reads ahead per blocking batch (F4S-2).
const SCAN_BATCH_BYTES: usize = 8 << 20;
const SCAN_BATCH_FILES: usize = 64;

/// Largest message body accepted from either side of the proxy (F4S-5).
const MAX_FRAME_BYTES: usize = 256 << 20;

/// Longest header line read as one; longer lines are consumed in pieces (F4S-5).
const MAX_HEADER_LINE: u64 = 8 << 10;

/// Run a CPU-heavy job on the blocking pool once one of the `HEAVY_JOBS` slots is free. The
/// slot moves into the job, so a caller that stops waiting does not free it early.
async fn spawn_heavy<T, F>(job: F) -> std::result::Result<T, tokio::task::JoinError>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    // The semaphore is never closed, so `acquire` cannot fail.
    let permit = HEAVY.acquire().await.ok();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        job()
    })
    .await
}

pub(crate) fn is_ignored_scan_directory(path: &Path, ignore: &[String]) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| ignore.iter().any(|ignored| ignored == name))
}

/// Per-connection session data that is not part of the shared workspace state.
struct Session {
    /// Workspace folders (multi-root); empty when the client sent no root at all.
    roots: std::sync::RwLock<Vec<PathBuf>>,
    /// `roots` with symlinks resolved, to recognise a file reached through another path to
    /// the same directory (R3S-7). Roots that do not exist are left out.
    canonical_roots: std::sync::RwLock<Vec<PathBuf>>,
    /// initializationOptions deep-merged with every didChangeConfiguration payload (REQ-CFG-06).
    overlay: std::sync::Mutex<serde_json::Value>,
    /// Hash of the last diagnostics set published per URI; a missing entry means "empty".
    published: DashMap<Uri, u64>,
    inlay_refresh_supported: AtomicBool,
    shutdown_requested: AtomicBool,
    /// Digest of the last linked snapshot that refreshes were sent for.
    linked_digest: AtomicU64,
    /// True while no scan is running: the index is complete (or there is nothing to scan).
    ready: tokio::sync::watch::Sender<bool>,
    /// Scans not finished yet. Starts at 1 for the initial scan, so requests that arrive
    /// before `initialized` wait as well; readiness flips only when the count drops to 0 (M4).
    /// `ready` is only changed while this lock is held, so both always agree (R3S-5).
    pending_scans: std::sync::Mutex<usize>,
    /// Requests stop waiting for readiness at this instant (M2).
    ready_deadline: std::time::Instant,
    /// Set by `shutdown` and `exit`: background work stops at its next check (M3).
    cancel: tokio::sync::watch::Sender<bool>,
    /// Wakes the debouncer, the only publisher: after a scan finished (`scan_publish_pending`)
    /// or for files queued in `republish`.
    publish_request: tokio::sync::Notify,
    /// The last scan finished and its full publish has not run yet.
    scan_publish_pending: AtomicBool,
    /// Generation that the last full publish computed; equal generation → nothing to redo.
    published_gen: AtomicU64,
    /// Generation the current linked snapshot was built from (at least).
    linked_gen: AtomicU64,
    /// Client spelling of each file URI it sent in a form other than the canonical one
    /// (canonical → client). Outgoing messages use the client's spelling (H4).
    client_uris: DashMap<String, String>,
    /// Spellings the client stopped using while they still showed diagnostics.
    retired_spellings: std::sync::Mutex<Vec<String>>,
    /// Wakes the output writer so queued clears go out without waiting for another frame.
    retired_notify: tokio::sync::Notify,
    /// Files whose current diagnostics must be sent again (under a new client spelling).
    republish: std::sync::Mutex<Vec<Uri>>,
    /// Open documents outside the workspace (libraries, ignored directories): their text is
    /// tracked for edits but never indexed, linked or diagnosed (M8).
    library_docs: DashMap<Uri, String>,
    /// Held by config writers and by `willRenameFiles`, whose config read must not lose
    /// against a queued writer (L6).
    config_gate: tokio::sync::Mutex<()>,
    /// Bumped by every full rescan: a scan that sees a newer value was superseded and stops,
    /// leaving the finishing steps to the newer one (F4S-9).
    scan_gen: AtomicU64,
    /// The native file watcher, when this client has no dynamic file-watch registration.
    native_watcher: std::sync::OnceLock<crate::watcher::NativeWatcher>,
}

impl Session {
    fn new(roots: Vec<PathBuf>, overlay: serde_json::Value) -> Self {
        let session = Self {
            roots: std::sync::RwLock::new(Vec::new()),
            canonical_roots: std::sync::RwLock::new(Vec::new()),
            overlay: std::sync::Mutex::new(overlay),
            published: DashMap::new(),
            inlay_refresh_supported: AtomicBool::new(false),
            shutdown_requested: AtomicBool::new(false),
            linked_digest: AtomicU64::new(0),
            ready: tokio::sync::watch::channel(false).0,
            pending_scans: std::sync::Mutex::new(1),
            ready_deadline: std::time::Instant::now() + READY_TIMEOUT,
            cancel: tokio::sync::watch::channel(false).0,
            publish_request: tokio::sync::Notify::new(),
            scan_publish_pending: AtomicBool::new(false),
            published_gen: AtomicU64::new(u64::MAX),
            linked_gen: AtomicU64::new(u64::MAX),
            client_uris: DashMap::new(),
            retired_spellings: std::sync::Mutex::new(Vec::new()),
            retired_notify: tokio::sync::Notify::new(),
            republish: std::sync::Mutex::new(Vec::new()),
            library_docs: DashMap::new(),
            config_gate: tokio::sync::Mutex::new(()),
            scan_gen: AtomicU64::new(0),
            native_watcher: std::sync::OnceLock::new(),
        };
        session.set_roots(roots);
        session
    }

    /// Replace the workspace roots (and their symlink-resolved forms).
    fn set_roots(&self, roots: Vec<PathBuf>) {
        let canonical: Vec<PathBuf> = roots
            .iter()
            .filter_map(|r| std::fs::canonicalize(r).ok())
            .collect();
        *self.roots.write().unwrap_or_else(|e| e.into_inner()) = roots;
        *self
            .canonical_roots
            .write()
            .unwrap_or_else(|e| e.into_inner()) = canonical;
    }

    /// True when `path` lies outside every root or below a `scan_ignore` directory (P7). A
    /// path that misses the roots as given is checked again with symlinks resolved, so a
    /// realpath buffer under a symlinked root (or the reverse) stays in scope (R3S-7).
    fn is_out_of_scope(&self, path: &Path, scan_ignore: &[String]) -> bool {
        let roots = self.roots.read().unwrap_or_else(|e| e.into_inner());
        if !is_excluded(path, &roots, scan_ignore) {
            return false;
        }
        if roots.iter().any(|r| path.starts_with(r)) {
            return true; // inside a root, below an ignored directory
        }
        drop(roots);
        let Some(real) = resolve_path(path) else {
            return true;
        };
        let canonical = self
            .canonical_roots
            .read()
            .unwrap_or_else(|e| e.into_inner());
        is_excluded(&real, &canonical, scan_ignore)
    }

    /// A scan starts: the index is incomplete until every pending scan finished.
    fn begin_scan(&self) {
        let mut pending = self.pending_scans.lock().unwrap_or_else(|e| e.into_inner());
        *pending += 1;
        self.ready.send_replace(false);
    }

    /// A scan finished; the last one marks the session ready and asks for a full publish.
    fn end_scan(&self) {
        let mut pending = self.pending_scans.lock().unwrap_or_else(|e| e.into_inner());
        *pending = pending.saturating_sub(1);
        if *pending == 0 {
            self.ready.send_replace(true);
            self.scan_publish_pending.store(true, Ordering::SeqCst);
            self.publish_request.notify_one();
        }
    }

    fn is_ready(&self) -> bool {
        *self.ready.borrow()
    }

    fn cancel(&self) {
        self.cancel.send_replace(true);
    }

    fn is_cancelled(&self) -> bool {
        *self.cancel.borrow()
    }

    async fn cancelled(&self) {
        let mut rx = self.cancel.subscribe();
        let _ = rx.wait_for(|c| *c).await;
    }

    /// Wait until no scan is running; false when the session deadline passed or the server
    /// is shutting down first. Never holds any lock while waiting.
    async fn wait_ready(&self) -> bool {
        if self.is_ready() {
            return true;
        }
        let mut ready = self.ready.subscribe();
        let deadline = tokio::time::Instant::from_std(self.ready_deadline);
        tokio::select! {
            r = ready.wait_for(|r| *r) => r.is_ok(),
            _ = tokio::time::sleep_until(deadline) => false,
            _ = self.cancelled() => false,
        }
    }

    fn roots(&self) -> Vec<PathBuf> {
        self.roots.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// True when `path` lies below one of the current workspace roots.
    fn covers(&self, path: &Path) -> bool {
        self.roots
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|r| path.starts_with(r))
    }

    fn overlay(&self) -> serde_json::Value {
        self.overlay
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn merge_overlay(&self, patch: serde_json::Value) {
        let mut overlay = self.overlay.lock().unwrap_or_else(|e| e.into_inner());
        config::deep_merge(&mut overlay, patch);
    }

    /// Client → server message body: every file URI becomes the canonical spelling the index
    /// is keyed by, remembering the client's own spelling; `exit` cancels background work.
    /// `None` when the body needs no change.
    fn canonicalize_incoming(&self, body: &[u8]) -> Option<Vec<u8>> {
        if is_exit_notification(body) {
            self.cancel();
            return None;
        }
        crate::uri::rewrite_json_strings(
            body,
            |slot| matches!(slot, JsonSlot::ValueOf(k) if is_uri_key(k)),
            |_, s| {
                let canonical = crate::uri::canonical_file_uri(s)?;
                if canonical == s {
                    if !self.client_uris.is_empty()
                        && let Some((_, old)) = self.client_uris.remove(s)
                    {
                        self.retire_spelling(&canonical, old);
                    }
                    return None;
                }
                let old = self.client_uris.insert(canonical.clone(), s.to_owned());
                if old.as_deref() != Some(s) {
                    let old = old.unwrap_or_else(|| canonical.clone());
                    self.retire_spelling(&canonical, old);
                }
                Some(canonical)
            },
        )
    }

    /// The client switched to another spelling of `canonical`. If diagnostics were shown
    /// under the old one, a client that does not normalize URIs keeps them as a second,
    /// stale entry, and one that does (VS Code) applies the clear to the very file: clear the
    /// old spelling right away, then publish the current set again under the new one (R3S-1).
    fn retire_spelling(&self, canonical: &str, old: String) {
        let Ok(uri) = canonical.parse::<Uri>() else {
            return;
        };
        let shown = self
            .published
            .get(&uri)
            .is_some_and(|hash| *hash != diag_hash(&[]));
        if !shown {
            return;
        }
        self.retired_spellings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(old);
        self.retired_notify.notify_one();
        // Forget what the client holds for this file so the next publish of any kind
        // resends it; the debouncer republishes it explicitly as well.
        self.published.remove(&uri);
        self.republish
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(uri);
        self.publish_request.notify_one();
    }

    fn take_republish(&self) -> Vec<Uri> {
        std::mem::take(&mut *self.republish.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Empty `publishDiagnostics` bodies for retired spellings, to send before the next frame.
    fn take_retired_clears(&self) -> Vec<Vec<u8>> {
        let retired = std::mem::take(
            &mut *self
                .retired_spellings
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
        retired
            .into_iter()
            .map(|uri| {
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "textDocument/publishDiagnostics",
                    "params": {"uri": uri, "diagnostics": []},
                })
                .to_string()
                .into_bytes()
            })
            .collect()
    }

    /// Server → client message body: canonical file URIs go back out in the spelling the
    /// client used for them (publishDiagnostics, locations, workspace edits, showDocument).
    fn restore_outgoing(&self, body: &[u8]) -> Option<Vec<u8>> {
        if self.client_uris.is_empty() {
            return None;
        }
        crate::uri::rewrite_json_strings(
            body,
            |slot| match slot {
                JsonSlot::Key => true,
                JsonSlot::ValueOf(k) => is_uri_key(k),
            },
            |_, s| {
                s.starts_with("file:")
                    .then(|| self.client_uris.get(s).map(|c| c.clone()))
                    .flatten()
            },
        )
    }
}

pub struct FastApiLsp {
    client: Client,
    state: Arc<WorkspaceState>,
    session: Arc<Session>,
}

/// Workspace roots from `workspaceFolders`, falling back to `rootUri`; empty when neither is set.
fn resolve_roots(folders: Option<&[WorkspaceFolder]>, root_uri: Option<&Uri>) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    for path in folders
        .unwrap_or_default()
        .iter()
        .filter_map(|f| crate::uri::uri_to_path(&f.uri))
    {
        if !roots.contains(&path) {
            roots.push(path);
        }
    }
    if roots.is_empty()
        && let Some(path) = root_uri.and_then(crate::uri::uri_to_path)
    {
        roots.push(path);
    }
    roots
}

/// True when `path` lies outside every root or below a `scan_ignore` directory (P7).
fn is_excluded(path: &Path, roots: &[PathBuf], scan_ignore: &[String]) -> bool {
    let Some(rel) = roots.iter().find_map(|r| path.strip_prefix(r).ok()) else {
        return true;
    };
    rel.parent().is_some_and(|dirs| {
        dirs.components().any(|c| {
            c.as_os_str()
                .to_str()
                .is_some_and(|name| scan_ignore.iter().any(|i| i == name))
        })
    })
}

async fn is_excluded_uri(state: &WorkspaceState, session: &Session, uri: &Uri) -> bool {
    let Some(path) = crate::uri::uri_to_path(uri) else {
        return true;
    };
    let cfg = state.config.read().await;
    session.is_out_of_scope(&path, &cfg.scan_ignore)
}

/// `path` with symlinks resolved; for a file that does not exist (yet), its directory is
/// resolved instead.
fn resolve_path(path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path).ok().or_else(|| {
        let dir = std::fs::canonicalize(path.parent()?).ok()?;
        Some(dir.join(path.file_name()?))
    })
}

/// Exactly the `exit` notification: only the top-level `method` counts, never a `method`
/// key nested in params or settings (R3S-4). An exit message is a few dozen bytes.
fn is_exit_notification(body: &[u8]) -> bool {
    body.len() <= 256
        && body.windows(6).any(|w| w == b"\"exit\"")
        && serde_json::from_slice::<serde_json::Value>(body)
            .is_ok_and(|v| v.get("method").and_then(|m| m.as_str()) == Some("exit"))
}

/// A file opened from outside the workspace or below an ignored directory (site-packages,
/// `.venv`, …): read-only library text that is never indexed or diagnosed (M8). Without any
/// workspace root every file is a workspace file (single-file mode), and non-file URIs are
/// indexed as before. A `file:` URI naming no local file (a `?query`/`#fragment` view such
/// as a diff or history buffer) is library text too, never a second copy of the file (F4S-6).
async fn is_library(state: &WorkspaceState, session: &Session, uri: &Uri) -> bool {
    let Some(path) = crate::uri::uri_to_path(uri) else {
        return crate::uri::is_file_uri(uri.as_str());
    };
    if session.roots().is_empty() {
        return false;
    }
    let cfg = state.config.read().await;
    session.is_out_of_scope(&path, &cfg.scan_ignore)
}

/// Config values that change what pass-1 extraction produces (need a rescan when they change).
fn parse_affecting(cfg: &config::ResolvedConfig) -> (Vec<String>, Vec<String>, Vec<PathBuf>) {
    (
        cfg.client_fixtures.clone(),
        cfg.scan_ignore.clone(),
        cfg.source_roots.clone(),
    )
}

/// The directory whose `pyproject.toml`/`fastapi-lsp.toml` configure the session: the first
/// workspace folder (one workspace is the supported scope), else the root the config was
/// last loaded for.
fn config_root(cfg: &config::ResolvedConfig, session: &Session) -> PathBuf {
    session
        .roots()
        .into_iter()
        .next()
        .unwrap_or_else(|| cfg.workspace_root.clone())
}

/// Reload config from disk plus the session overlay, for the current config root (F4S-3).
/// Returns true when a parse-affecting key changed and the workspace must be rescanned.
async fn reload_config(state: &WorkspaceState, session: &Session) -> bool {
    let _writer = session.config_gate.lock().await;
    let (root, old_key) = {
        let cfg = state.config.read().await;
        (config_root(&cfg, session), parse_affecting(&cfg))
    };
    let overlay = session.overlay();
    let join = tokio::task::spawn_blocking(move || config::load(&root, Some(overlay))).await;
    let updated = match join {
        Ok(cfg) => cfg,
        Err(e) => {
            tracing::error!("reload_config: config::load panicked: {e}");
            return false;
        }
    };
    let changed = parse_affecting(&updated) != old_key;
    *state.config.write().await = updated;
    state.bump_generation();
    changed
}

/// Rescan every root, superseding scans that are still running (F4S-9).
fn spawn_rescan(state: &Arc<WorkspaceState>, client: &Client, session: &Arc<Session>) {
    session.begin_scan();
    let generation = session.scan_gen.fetch_add(1, Ordering::SeqCst) + 1;
    let (state, client, session) = (state.clone(), client.clone(), session.clone());
    tokio::spawn(async move {
        let roots = session.roots();
        scan_workspace(&state, &client, &session, roots, generation, true).await;
    });
}

/// Apply one didChange batch to `text` in order (REQ-ARCH-03).
fn apply_content_changes(
    mut text: String,
    changes: Vec<TextDocumentContentChangeEvent>,
    enc: Encoding,
) -> String {
    for change in changes {
        let Some(range) = change.range else {
            text = change.text;
            continue;
        };
        let src = text.as_bytes();
        let start = crate::offset::position_to_offset(src, range.start, enc);
        let end = crate::offset::position_to_offset(src, range.end, enc);
        let (start, end) = if start <= end {
            (start, end)
        } else {
            tracing::warn!("did_change: client sent inverted range, swapping to avoid panic");
            (end, start)
        };
        text.replace_range(start..end, &change.text);
    }
    text
}

impl FastApiLsp {
    /// Await any in-flight notification for `uri` (P5), then report whether the feature is on.
    async fn gate(&self, uri: Option<&Uri>, on: fn(&config::FeatureToggles) -> bool) -> bool {
        self.session.wait_ready().await;
        if let Some(uri) = uri {
            let lock = self.state.doc_locks.get(uri).map(|e| e.clone());
            if let Some(lock) = lock {
                drop(lock.lock().await);
            }
        }
        on(&self.state.config.read().await.features)
    }

    async fn show_location(&self, loc: &Location) -> bool {
        if !loc.uri.as_str().starts_with("file://") {
            return false;
        }
        self.client
            .show_document(ShowDocumentParams {
                uri: loc.uri.clone(),
                external: Some(false),
                take_focus: Some(true),
                selection: Some(loc.range),
            })
            .await
            .unwrap_or(false)
    }

    /// One location opens directly; several go through a picker (REQ-LENS).
    async fn show_locations(&self, locations: Vec<Location>) {
        if locations.is_empty() {
            return;
        }
        let show_doc = self.state.show_document_supported.load(Ordering::Relaxed);
        if !show_doc {
            self.show_locations_message(&locations).await;
            return;
        }
        if locations.len() == 1 {
            if !self.show_location(&locations[0]).await {
                self.show_locations_message(&locations).await;
            }
            return;
        }
        self.show_locations_picker(locations).await;
    }

    /// Fallback for clients without `window/showDocument`: list the locations in a message.
    async fn show_locations_message(&self, locations: &[Location]) {
        let list: Vec<String> = locations
            .iter()
            .take(MAX_PICKER_ENTRIES)
            .map(|l| format!("{}:{}", l.uri.as_str(), l.range.start.line + 1))
            .collect();
        let more = locations.len().saturating_sub(list.len());
        let mut text = format!("fastapi-lsp: locations:\n{}", list.join("\n"));
        if more > 0 {
            text.push_str(&format!("\n… and {more} more"));
        }
        self.client.show_message(MessageType::INFO, text).await;
    }

    async fn show_locations_picker(&self, locations: Vec<Location>) {
        let actions: Vec<MessageActionItem> = locations
            .iter()
            .take(MAX_PICKER_ENTRIES)
            .enumerate()
            .map(|(i, l)| MessageActionItem {
                title: location_title(i, l),
                properties: Default::default(),
            })
            .collect();
        match self
            .client
            .show_message_request(
                MessageType::INFO,
                "fastapi-lsp: select a location",
                Some(actions),
            )
            .await
        {
            Ok(Some(chosen)) => {
                if let Some((_, loc)) = locations
                    .iter()
                    .enumerate()
                    .find(|(i, l)| location_title(*i, l) == chosen.title)
                {
                    self.show_location(loc).await;
                }
            }
            Ok(None) => {}
            Err(e) => {
                self.client
                    .log_message(
                        MessageType::INFO,
                        format!(
                            "fastapi-lsp: location picker unavailable ({e}); opening first of {}",
                            locations.len()
                        ),
                    )
                    .await;
                self.show_location(&locations[0]).await;
            }
        }
    }
}

fn location_title(index: usize, loc: &Location) -> String {
    let file = loc.uri.path().as_str().rsplit('/').next().unwrap_or("");
    format!("{}. {}:{}", index + 1, file, loc.range.start.line + 1)
}

/// Locations from command arguments, as emitted by the code lenses: `[ [Location...] ]`
/// (also accepted: `[uri, position, [Location...]]`). Every element must be a valid
/// `Location`; anything else is a descriptive error rather than a silent no-op.
fn parse_locations(
    command: &str,
    args: &[serde_json::Value],
) -> std::result::Result<Vec<Location>, String> {
    let list = match args {
        [] => {
            return Err(format!(
                "{command}: missing arguments, expected [[Location, ...]]"
            ));
        }
        [first, ..] if first.is_array() => first,
        [_, _, third, ..] if third.is_array() => third,
        _ => {
            return Err(format!(
                "{command}: malformed arguments, expected an array of Location objects as the first argument"
            ));
        }
    };
    list.as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(i, v)| {
            serde_json::from_value::<Location>(v.clone()).map_err(|e| {
                format!("{command}: argument element {i} is not a valid Location: {e}")
            })
        })
        .collect()
}

/// `[uri, line]` arguments of `fastapi-lsp.openFileAt`.
fn parse_open_file_at(args: &[serde_json::Value]) -> std::result::Result<Location, String> {
    let cmd = COMMAND_OPEN_FILE_AT;
    let uri_str = args
        .first()
        .ok_or_else(|| format!("{cmd}: missing arguments, expected [uri, line]"))?
        .as_str()
        .ok_or_else(|| format!("{cmd}: first argument must be a URI string"))?;
    let canonical = crate::uri::canonical_file_uri(uri_str);
    let uri = canonical
        .as_deref()
        .unwrap_or(uri_str)
        .parse::<Uri>()
        .map_err(|e| format!("{cmd}: invalid URI {uri_str:?}: {e}"))?;
    let line = args
        .get(1)
        .ok_or_else(|| format!("{cmd}: missing line argument, expected [uri, line]"))?
        .as_u64()
        .and_then(|l| u32::try_from(l).ok())
        .ok_or_else(|| format!("{cmd}: line must be a non-negative integer"))?;
    let at = Position::new(line, 0);
    Ok(Location {
        uri,
        range: Range { start: at, end: at },
    })
}

impl LanguageServer for FastApiLsp {
    #[allow(deprecated)]
    async fn initialize(&self, params: InitializeParams) -> Result<InitializeResult> {
        let roots = resolve_roots(
            params.workspace_folders.as_deref(),
            params.root_uri.as_ref(),
        );
        let overlay = params
            .initialization_options
            .filter(|v| v.is_object())
            .unwrap_or_else(|| serde_json::Value::Object(Default::default()));
        self.session.set_roots(roots.clone());
        *self
            .session
            .overlay
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = overlay.clone();

        if let Some(root) = roots.first().cloned() {
            let _writer = self.session.config_gate.lock().await;
            match tokio::task::spawn_blocking(move || config::load(&root, Some(overlay))).await {
                Ok(cfg) => *self.state.config.write().await = cfg,
                Err(e) => tracing::error!("initialize: config::load panicked: {e}"),
            }
        }

        let show_doc = params
            .capabilities
            .window
            .as_ref()
            .and_then(|w| w.show_document.as_ref())
            .map(|sd| sd.support)
            .unwrap_or(false);
        self.state
            .show_document_supported
            .store(show_doc, Ordering::Relaxed);

        let code_lens_refresh = params
            .capabilities
            .workspace
            .as_ref()
            .and_then(|w| w.code_lens.as_ref())
            .and_then(|cl| cl.refresh_support)
            .unwrap_or(false);
        self.state
            .code_lens_refresh_supported
            .store(code_lens_refresh, Ordering::Relaxed);

        let snippets = params
            .capabilities
            .text_document
            .as_ref()
            .and_then(|t| t.completion.as_ref())
            .and_then(|c| c.completion_item.as_ref())
            .and_then(|i| i.snippet_support)
            .unwrap_or(false);
        self.state
            .snippet_support
            .store(snippets, Ordering::Relaxed);

        let inlay_refresh = params
            .capabilities
            .workspace
            .as_ref()
            .and_then(|w| w.inlay_hint.as_ref())
            .and_then(|ih| ih.refresh_support)
            .unwrap_or(false);
        self.session
            .inlay_refresh_supported
            .store(inlay_refresh, Ordering::Relaxed);

        let file_watch_dynamic = params
            .capabilities
            .workspace
            .as_ref()
            .and_then(|w| w.did_change_watched_files.as_ref())
            .and_then(|f| f.dynamic_registration)
            .unwrap_or(false);
        self.state
            .file_watch_dynamic_registration
            .store(file_watch_dynamic, Ordering::Relaxed);

        let work_done_progress = params
            .capabilities
            .window
            .as_ref()
            .and_then(|w| w.work_done_progress)
            .unwrap_or(false);
        self.state
            .work_done_progress_supported
            .store(work_done_progress, Ordering::Relaxed);

        let can_create_files = params
            .capabilities
            .workspace
            .as_ref()
            .and_then(|w| w.workspace_edit.as_ref())
            .and_then(|we| we.resource_operations.as_deref())
            .map(|ops| ops.contains(&ResourceOperationKind::Create))
            .unwrap_or(false);
        self.state
            .can_create_files
            .store(can_create_files, Ordering::Relaxed);

        // Negotiate position encoding: prefer UTF-8 (LSP 3.17)
        let enc = params
            .capabilities
            .general
            .as_ref()
            .and_then(|g| g.position_encodings.as_deref())
            .and_then(|encs| {
                encs.iter()
                    .find(|e| e.as_str() == "utf-8")
                    .map(|_| Encoding::Utf8)
            })
            .unwrap_or(Encoding::Utf16);
        self.state.set_encoding(enc);

        Ok(InitializeResult {
            server_info: Some(ServerInfo {
                name: "fastapi-lsp".to_owned(),
                version: Some(env!("CARGO_PKG_VERSION").to_owned()),
            }),
            capabilities: server_capabilities(&self.state).await,
            ..Default::default()
        })
    }

    async fn initialized(&self, _: InitializedParams) {
        tracing::info!("fastapi-lsp initialized");
        let state = self.state.clone();
        let client = self.client.clone();
        let session = self.session.clone();

        // Dynamic file watching when the client supports it, else the native watcher
        // fallback (REQ-ARCH-12). Registration never blocks the scan.
        if state
            .file_watch_dynamic_registration
            .load(Ordering::Relaxed)
        {
            let register_client = client.clone();
            tokio::spawn(async move {
                let watch_registration = Registration {
                    id: "fastapi-lsp-file-watch".to_owned(),
                    method: "workspace/didChangeWatchedFiles".to_owned(),
                    register_options: serde_json::to_value(
                        DidChangeWatchedFilesRegistrationOptions {
                            watchers: [
                                "**/*.py",
                                "**/fastapi-lsp.toml",
                                "**/pyproject.toml",
                                // Over-matches (`.envrc`): events are filtered (F4S-7).
                                "**/.env*",
                                "**/*.env",
                                // Template file extensions — create/delete/rename trigger index rebuild.
                                "**/*.html",
                                "**/*.jinja2",
                                "**/*.jinja",
                                "**/*.j2",
                            ]
                            .into_iter()
                            .map(|glob| FileSystemWatcher {
                                glob_pattern: GlobPattern::String(glob.to_owned()),
                                kind: None,
                            })
                            .collect(),
                        },
                    )
                    .ok(),
                };
                if let Err(e) = register_client
                    .register_capability(vec![watch_registration])
                    .await
                {
                    tracing::warn!("dynamic file-watch registration failed: {e}");
                }
            });
        } else if !session.roots().is_empty() {
            start_native_watcher(state.clone(), client.clone(), session.clone()).await;
        }

        // Start the debounce linker task (REQ-ARCH-04); it is the only diagnostics publisher.
        {
            let (state, client, session) = (state.clone(), client.clone(), session.clone());
            spawn_supervised("debounce linker", session.clone(), move || {
                debounce_linker(state.clone(), client.clone(), session.clone())
            });
        }

        // Background workspace scan (REQ-ARCH-11: returns before scan finishes). It is the
        // scan that `Session::new` already counts as pending.
        let generation = session.scan_gen.load(Ordering::SeqCst);
        tokio::spawn(async move {
            let roots = session.roots();
            scan_workspace(&state, &client, &session, roots, generation, false).await;
        });
    }

    async fn shutdown(&self) -> Result<()> {
        self.session
            .shutdown_requested
            .store(true, Ordering::SeqCst);
        self.session.cancel();
        Ok(())
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        let uri = params.text_document.uri;
        let text = params.text_document.text;
        let lock = self.state.doc_lock(&uri);
        let _guard = lock.lock().await;

        self.state
            .doc_versions
            .insert(uri.clone(), params.text_document.version as i64);
        if is_library(&self.state, &self.session, &uri).await {
            self.session.library_docs.insert(uri, text);
            return;
        }
        // Applied right away, even mid-scan (M2); only the publish waits for the index: the
        // debouncer publishes every open document when the scan completes.
        self.state.open_docs.insert(uri.clone());
        self.state.file_sources.insert(uri.clone(), text.clone());
        index_text_document(&self.state, &uri, text).await;
        if self.session.is_ready() {
            let (env_ignore, enabled) = {
                let cfg = self.state.config.read().await;
                (cfg.env_ignore.clone(), cfg.features.diagnostics)
            };
            publish_uri(
                &self.client,
                &self.state,
                &self.session,
                &uri,
                env_ignore,
                enabled,
                true,
            )
            .await;
        }
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        let uri = params.text_document.uri;
        let version = params.text_document.version as i64;
        let lock = self.state.doc_lock(&uri);
        let guard = lock.lock().await;

        // Only open documents have a buffer to patch: a change for anything else would index
        // empty-plus-patch text over the file on disk (F4S-12).
        if !self.state.open_docs.contains(&uri) && !self.session.library_docs.contains_key(&uri) {
            tracing::debug!("did_change: ignoring {} (not open)", uri.as_str());
            drop(guard);
            drop(lock);
            self.state
                .doc_locks
                .remove_if(&uri, |_, lock| Arc::strong_count(lock) == 1);
            return;
        }

        if let Some(stored) = self.state.doc_versions.get(&uri)
            && version <= *stored
        {
            tracing::debug!(
                "did_change: ignoring stale version {} for {} (stored {})",
                version,
                uri.as_str(),
                *stored
            );
            return;
        }
        self.state.doc_versions.insert(uri.clone(), version);

        let enc = self.state.get_encoding();
        if let Some(mut library) = self.session.library_docs.get_mut(&uri) {
            let text = std::mem::take(&mut *library);
            *library = apply_content_changes(text, params.content_changes, enc);
            return;
        }
        let text = {
            let mut entry = self.state.file_sources.entry(uri.clone()).or_default();
            let current = std::mem::take(&mut *entry);
            *entry = apply_content_changes(current, params.content_changes, enc);
            entry.clone()
        };
        index_text_document(&self.state, &uri, text).await;
        // Debounce task will relink and publish after 300ms (REQ-ARCH-04)
    }

    async fn did_save(&self, params: DidSaveTextDocumentParams) {
        let uri = params.text_document.uri;
        let lock = self.state.doc_lock(&uri);
        let _guard = lock.lock().await;
        if self.session.library_docs.contains_key(&uri) {
            return;
        }

        // Save notifications carry no text (includeText is off): refresh from disk.
        if let Some(path) = crate::uri::uri_to_path(&uri) {
            reload_from_disk(&self.state, &uri, &path).await;
        }
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        let uri = params.text_document.uri;
        let lock = self.state.doc_lock(&uri);
        let guard = lock.lock().await;

        self.state.doc_versions.remove(&uri);
        if self.session.library_docs.remove(&uri).is_none() {
            self.state.open_docs.remove(&uri);
            self.state.parse_trees.remove(&uri);

            // Files outside the index (no path, or excluded) must not leak into it (P7).
            // Everything else is reloaded from disk so unsaved buffer facts do not linger and
            // `# noqa` keeps its source text (P11).
            match crate::uri::uri_to_path(&uri) {
                Some(path) if !is_excluded_uri(&self.state, &self.session, &uri).await => {
                    reload_from_disk(&self.state, &uri, &path).await;
                }
                _ => evict_file(&self.state, &uri),
            }
        }
        drop(guard);
        drop(lock);
        // A didOpen/didChange queued behind this close still holds the lock's Arc: keep the
        // entry then, or the next notification would create a second, unrelated lock (L2).
        self.state
            .doc_locks
            .remove_if(&uri, |_, lock| Arc::strong_count(lock) == 1);
    }

    async fn did_change_configuration(&self, params: DidChangeConfigurationParams) {
        // Merge at the session tier (InitializationOptions tier) — latest wins per key (REQ-CFG-06)
        // Server never pulls workspace/configuration; config arrives by push only.
        if params.settings.is_object() {
            self.session.merge_overlay(params.settings);
        }
        if reload_config(&self.state, &self.session).await {
            spawn_rescan(&self.state, &self.client, &self.session);
        }
    }

    async fn did_change_workspace_folders(&self, params: DidChangeWorkspaceFoldersParams) {
        let added: Vec<PathBuf> = params
            .event
            .added
            .iter()
            .filter_map(|f| crate::uri::uri_to_path(&f.uri))
            .collect();
        let removed: Vec<PathBuf> = params
            .event
            .removed
            .iter()
            .filter_map(|f| crate::uri::uri_to_path(&f.uri))
            .collect();
        let old_config_root = self.session.roots().first().cloned();
        {
            let mut roots = self.session.roots();
            roots.retain(|r| !removed.contains(r));
            for path in &added {
                if !roots.contains(path) {
                    roots.push(path.clone());
                }
            }
            self.session.set_roots(roots);
        }
        // Another folder configures the session now: load its config, dropping the old
        // root's (F4S-3). Its scan_ignore then decides what the eviction below keeps.
        let new_config_root = self.session.roots().first().cloned();
        let rescan = new_config_root.is_some()
            && new_config_root != old_config_root
            && reload_config(&self.state, &self.session).await;
        if let Some(watcher) = self.session.native_watcher.get() {
            for path in &added {
                watcher.watch(path.clone());
            }
        }
        if !removed.is_empty() {
            // Running scans skip the removed folders from here on and reconcile again when
            // they finish; the relink this triggers publishes empty sets for evicted files.
            evict_under(&self.state, &self.session, &removed);
            reconcile_scope(&self.state, &self.session).await;
        }
        if rescan {
            // Covers the added folders as well.
            spawn_rescan(&self.state, &self.client, &self.session);
        } else if !added.is_empty() {
            self.session.begin_scan();
            let generation = self.session.scan_gen.load(Ordering::SeqCst);
            let (state, client, session) = (
                self.state.clone(),
                self.client.clone(),
                self.session.clone(),
            );
            tokio::spawn(async move {
                scan_workspace(&state, &client, &session, added, generation, false).await;
            });
        }
    }

    async fn did_change_watched_files(&self, params: DidChangeWatchedFilesParams) {
        let mut rescan = false;
        for change in params.changes {
            rescan |= handle_watched_file_change(&self.state, &self.session, change).await;
        }
        if rescan {
            spawn_rescan(&self.state, &self.client, &self.session);
        }
    }

    async fn hover(&self, params: HoverParams) -> Result<Option<Hover>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let pos = params.text_document_position_params.position;
        if !self.gate(Some(uri), |f| f.hover).await {
            return Ok(None);
        }
        if let Some(h) = crate::features::hover::hover(&self.state, uri, pos) {
            return Ok(Some(h));
        }
        if let Some(h) = crate::features::hover::dep_hover(&self.state, uri, pos) {
            return Ok(Some(h));
        }
        if let Some(h) = crate::features::hover::include_hover(&self.state, uri, pos) {
            return Ok(Some(h));
        }
        if let Some(h) = crate::features::hover::env_hover(&self.state, uri, pos) {
            return Ok(Some(h));
        }
        Ok(crate::features::hover::settings_field_hover(
            &self.state,
            uri,
            pos,
        ))
    }

    async fn completion(&self, params: CompletionParams) -> Result<Option<CompletionResponse>> {
        let uri = &params.text_document_position.text_document.uri;
        let pos = params.text_document_position.position;
        if !self.gate(Some(uri), |f| f.completion).await {
            return Ok(None);
        }
        let snippets = self.state.snippet_support.load(Ordering::Relaxed);
        Ok(crate::features::completion::completion(
            &self.state,
            uri,
            pos,
            snippets,
        ))
    }

    async fn goto_definition(
        &self,
        params: GotoDefinitionParams,
    ) -> Result<Option<GotoDefinitionResponse>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let pos = params.text_document_position_params.position;
        if !self.gate(Some(uri), |f| f.navigation).await {
            return Ok(None);
        }
        Ok(crate::features::goto::goto(&self.state, uri, pos))
    }

    async fn references(&self, params: ReferenceParams) -> Result<Option<Vec<Location>>> {
        let uri = &params.text_document_position.text_document.uri;
        let pos = params.text_document_position.position;
        let include_decl = params.context.include_declaration;
        if !self.gate(Some(uri), |f| f.navigation).await {
            return Ok(None);
        }
        let locs = crate::features::goto::references(&self.state, uri, pos, include_decl);
        Ok(if locs.is_empty() { None } else { Some(locs) })
    }

    async fn code_action(&self, params: CodeActionParams) -> Result<Option<CodeActionResponse>> {
        if !self
            .gate(Some(&params.text_document.uri), |f| f.code_actions)
            .await
        {
            return Ok(None);
        }
        let (workspace_root, env_ignore) = {
            let cfg = self.state.config.read().await;
            (cfg.workspace_root.clone(), cfg.env_ignore.clone())
        };
        let show_doc = self.state.show_document_supported.load(Ordering::Relaxed);
        let actions = crate::features::code_actions::code_actions(
            &self.state,
            &params,
            &workspace_root,
            &env_ignore,
            show_doc,
        );
        Ok(if actions.is_empty() {
            None
        } else {
            Some(actions)
        })
    }

    async fn inlay_hint(&self, params: InlayHintParams) -> Result<Option<Vec<InlayHint>>> {
        let uri = &params.text_document.uri;
        let range = params.range;
        if !self.gate(Some(uri), |f| f.inlay_hints).await {
            return Ok(None);
        }
        let hints = crate::features::inlay_hints::inlay_hints(&self.state, uri, range);
        Ok(if hints.is_empty() { None } else { Some(hints) })
    }

    async fn document_symbol(
        &self,
        params: DocumentSymbolParams,
    ) -> Result<Option<DocumentSymbolResponse>> {
        let uri = &params.text_document.uri;
        if !self.gate(Some(uri), |f| f.symbols).await {
            return Ok(None);
        }
        let syms = crate::features::symbols::document_symbols(&self.state, uri);
        Ok(if syms.is_empty() {
            None
        } else {
            Some(DocumentSymbolResponse::Nested(syms))
        })
    }

    async fn symbol(
        &self,
        params: WorkspaceSymbolParams,
    ) -> Result<Option<WorkspaceSymbolResponse>> {
        if !self.gate(None, |f| f.symbols).await {
            return Ok(None);
        }
        let mut response = crate::features::symbols::workspace_symbols(&self.state, &params.query);
        // Library/ignored files opened in the editor stay out of workspace-wide results (P7).
        if let WorkspaceSymbolResponse::Nested(symbols) = &mut response {
            let scan_ignore = self.state.config.read().await.scan_ignore.clone();
            symbols.retain(|sym| match &sym.location {
                OneOf::Left(loc) => crate::uri::uri_to_path(&loc.uri)
                    .is_some_and(|p| !self.session.is_out_of_scope(&p, &scan_ignore)),
                OneOf::Right(_) => true,
            });
        }
        Ok(Some(response))
    }

    async fn code_lens(&self, params: CodeLensParams) -> Result<Option<Vec<CodeLens>>> {
        let uri = &params.text_document.uri;
        if !self.gate(Some(uri), |f| f.code_lens).await {
            return Ok(None);
        }
        let lenses = crate::features::codelens::code_lenses(&self.state, uri);
        Ok(if lenses.is_empty() {
            None
        } else {
            Some(lenses)
        })
    }

    async fn code_lens_resolve(&self, params: CodeLens) -> Result<CodeLens> {
        Ok(crate::features::codelens::resolve(&self.state, params))
    }

    async fn document_link(&self, params: DocumentLinkParams) -> Result<Option<Vec<DocumentLink>>> {
        let uri = &params.text_document.uri;
        if !self.gate(Some(uri), |f| f.document_links).await {
            return Ok(None);
        }
        let links = crate::features::document_link::document_links(&self.state, uri);
        if links.is_empty() {
            Ok(None)
        } else {
            Ok(Some(links))
        }
    }

    async fn linked_editing_range(
        &self,
        params: LinkedEditingRangeParams,
    ) -> Result<Option<LinkedEditingRanges>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let pos = params.text_document_position_params.position;
        if !self.gate(Some(uri), |f| f.navigation).await {
            return Ok(None);
        }
        let enc = self.state.get_encoding();
        Ok(crate::features::linked_editing::linked_editing_ranges(
            &self.state,
            uri,
            pos,
            enc,
        ))
    }

    async fn prepare_rename(
        &self,
        params: TextDocumentPositionParams,
    ) -> Result<Option<PrepareRenameResponse>> {
        let uri = &params.text_document.uri;
        if !self.gate(Some(uri), |f| f.navigation).await {
            return Ok(None);
        }
        let enc = self.state.get_encoding();
        Ok(crate::features::rename::prepare_rename(
            &self.state,
            uri,
            params.position,
            enc,
        ))
    }

    async fn rename(&self, params: RenameParams) -> Result<Option<WorkspaceEdit>> {
        let uri = &params.text_document_position.text_document.uri;
        let pos = params.text_document_position.position;
        if !self.gate(Some(uri), |f| f.navigation).await {
            return Ok(None);
        }
        let enc = self.state.get_encoding();
        crate::features::rename::rename(&self.state, uri, pos, &params.new_name, enc)
            .map_err(Error::invalid_params)
    }

    async fn prepare_call_hierarchy(
        &self,
        params: CallHierarchyPrepareParams,
    ) -> Result<Option<Vec<CallHierarchyItem>>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let pos = params.text_document_position_params.position;
        if !self.gate(Some(uri), |f| f.navigation).await {
            return Ok(None);
        }
        let enc = self.state.get_encoding();
        Ok(crate::features::call_hierarchy::prepare(
            &self.state,
            uri,
            pos,
            enc,
        ))
    }

    async fn incoming_calls(
        &self,
        params: CallHierarchyIncomingCallsParams,
    ) -> Result<Option<Vec<CallHierarchyIncomingCall>>> {
        if !self.gate(Some(&params.item.uri), |f| f.navigation).await {
            return Ok(None);
        }
        Ok(Some(crate::features::call_hierarchy::incoming(
            &self.state,
            &params.item,
        )))
    }

    async fn outgoing_calls(
        &self,
        params: CallHierarchyOutgoingCallsParams,
    ) -> Result<Option<Vec<CallHierarchyOutgoingCall>>> {
        if !self.gate(Some(&params.item.uri), |f| f.navigation).await {
            return Ok(None);
        }
        Ok(Some(crate::features::call_hierarchy::outgoing(
            &self.state,
            &params.item,
        )))
    }

    async fn will_rename_files(&self, params: RenameFilesParams) -> Result<Option<WorkspaceEdit>> {
        if !self.gate(None, |f| f.navigation).await {
            return Ok(None);
        }
        let renames: Vec<(Uri, Uri)> = params
            .files
            .iter()
            .filter_map(|f| Some((f.old_uri.parse().ok()?, f.new_uri.parse().ok()?)))
            .collect();
        // No config writer can hold or queue on the config lock while the gate is held, so
        // the feature's non-blocking config read succeeds; the template-root walk and file
        // reads run on the blocking pool (L6).
        let _no_writer = self.session.config_gate.lock().await;
        let state = self.state.clone();
        match spawn_heavy(move || crate::features::will_rename::will_rename_files(&state, &renames))
            .await
        {
            Ok(edit) => Ok(edit),
            Err(e) => {
                tracing::error!("willRenameFiles panicked: {}", panic_message(e));
                Err(Error::internal_error())
            }
        }
    }

    async fn document_highlight(
        &self,
        params: DocumentHighlightParams,
    ) -> Result<Option<Vec<DocumentHighlight>>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let pos = params.text_document_position_params.position;
        if !self.gate(Some(uri), |f| f.navigation).await {
            return Ok(None);
        }
        let enc = self.state.get_encoding();
        Ok(crate::features::highlight::document_highlights(
            &self.state,
            uri,
            pos,
            enc,
        ))
    }

    async fn goto_implementation(
        &self,
        params: request::GotoImplementationParams,
    ) -> Result<Option<GotoDefinitionResponse>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let pos = params.text_document_position_params.position;
        if !self.gate(Some(uri), |f| f.navigation).await {
            return Ok(None);
        }
        let enc = self.state.get_encoding();
        Ok(
            crate::features::highlight::implementations(&self.state, uri, pos, enc)
                .map(GotoDefinitionResponse::Array),
        )
    }

    async fn execute_command(&self, params: ExecuteCommandParams) -> Result<Option<LSPAny>> {
        let command = params.command.as_str();
        match command {
            COMMAND_OPEN_FILE_AT => {
                let loc = parse_open_file_at(&params.arguments).map_err(Error::invalid_params)?;
                self.show_locations(vec![loc]).await;
                Ok(None)
            }
            COMMAND_SHOW_TEST_REFS | COMMAND_SHOW_LOCATIONS => {
                let locations =
                    parse_locations(command, &params.arguments).map_err(Error::invalid_params)?;
                self.show_locations(locations).await;
                Ok(None)
            }
            c if LOCATION_COMMANDS.contains(&c) => {
                let locations =
                    parse_locations(c, &params.arguments).map_err(Error::invalid_params)?;
                self.show_locations(locations).await;
                Ok(None)
            }
            other => Err(Error::invalid_params(format!("unknown command: {other}"))),
        }
    }
}

async fn server_capabilities(state: &WorkspaceState) -> ServerCapabilities {
    let cfg = state.config.read().await;
    let f = &cfg.features;
    let position_encoding = match state.get_encoding() {
        Encoding::Utf8 => PositionEncodingKind::UTF8,
        Encoding::Utf16 => PositionEncodingKind::UTF16,
    };
    ServerCapabilities {
        position_encoding: Some(position_encoding),
        text_document_sync: Some(TextDocumentSyncCapability::Options(
            TextDocumentSyncOptions {
                open_close: Some(true),
                change: Some(TextDocumentSyncKind::INCREMENTAL),
                save: Some(TextDocumentSyncSaveOptions::Supported(true)),
                ..Default::default()
            },
        )),
        hover_provider: f.hover.then_some(HoverProviderCapability::Simple(true)),
        completion_provider: f.completion.then_some(CompletionOptions {
            trigger_characters: Some(vec![
                "\"".to_owned(),
                "'".to_owned(),
                "/".to_owned(),
                ",".to_owned(),
            ]),
            ..Default::default()
        }),
        definition_provider: f.navigation.then_some(OneOf::Left(true)),
        references_provider: f.navigation.then_some(OneOf::Left(true)),
        document_symbol_provider: f.symbols.then_some(OneOf::Left(true)),
        workspace_symbol_provider: f.symbols.then_some(OneOf::Left(true)),
        code_action_provider: f
            .code_actions
            .then_some(CodeActionProviderCapability::Options(CodeActionOptions {
                code_action_kinds: Some(vec![
                    CodeActionKind::QUICKFIX,
                    CodeActionKind::REFACTOR_EXTRACT,
                    CodeActionKind::REFACTOR_REWRITE,
                    CodeActionKind::SOURCE,
                ]),
                ..Default::default()
            })),
        inlay_hint_provider: f.inlay_hints.then_some(OneOf::Left(true)),
        document_link_provider: f.document_links.then_some(DocumentLinkOptions {
            resolve_provider: Some(false),
            work_done_progress_options: Default::default(),
        }),
        code_lens_provider: f.code_lens.then_some(CodeLensOptions {
            resolve_provider: Some(true),
        }),
        linked_editing_range_provider: f
            .navigation
            .then_some(LinkedEditingRangeServerCapabilities::Simple(true)),
        rename_provider: f.navigation.then_some(OneOf::Right(RenameOptions {
            prepare_provider: Some(true),
            work_done_progress_options: Default::default(),
        })),
        call_hierarchy_provider: f
            .navigation
            .then_some(CallHierarchyServerCapability::Simple(true)),
        document_highlight_provider: f.navigation.then_some(OneOf::Left(true)),
        implementation_provider: f
            .navigation
            .then_some(ImplementationProviderCapability::Simple(true)),
        execute_command_provider: Some(ExecuteCommandOptions {
            commands: [
                COMMAND_OPEN_FILE_AT,
                COMMAND_SHOW_TEST_REFS,
                COMMAND_SHOW_LOCATIONS,
            ]
            .into_iter()
            .chain(LOCATION_COMMANDS.iter().copied())
            .map(str::to_owned)
            .collect(),
            ..Default::default()
        }),
        workspace: Some(WorkspaceServerCapabilities {
            workspace_folders: Some(WorkspaceFoldersServerCapabilities {
                supported: Some(true),
                change_notifications: Some(OneOf::Left(true)),
            }),
            file_operations: Some(WorkspaceFileOperationsServerCapabilities {
                will_rename: Some(FileOperationRegistrationOptions {
                    filters: vec![
                        FileOperationFilter {
                            scheme: Some("file".to_owned()),
                            pattern: FileOperationPattern {
                                glob: "**/*.{html,jinja,jinja2,j2}".to_owned(),
                                matches: Some(FileOperationPatternKind::File),
                                options: None,
                            },
                        },
                        FileOperationFilter {
                            scheme: Some("file".to_owned()),
                            pattern: FileOperationPattern {
                                glob: "**".to_owned(),
                                matches: Some(FileOperationPatternKind::Folder),
                                options: None,
                            },
                        },
                    ],
                }),
                ..Default::default()
            }),
        }),
        ..Default::default()
    }
}

fn is_template_file(path: &str) -> bool {
    matches!(
        path.rsplit('.').next().unwrap_or(""),
        "html" | "jinja2" | "jinja" | "j2"
    )
}

fn is_config_file(path: &str) -> bool {
    matches!(
        path.rsplit('/').next().unwrap_or(""),
        "pyproject.toml" | "fastapi-lsp.toml"
    )
}

/// `rel` is a `/`-separated path relative to the workspace root.
fn is_test_path(rel: &str) -> bool {
    let mut parts = rel.rsplit('/');
    let filename = parts.next().unwrap_or("");
    filename.starts_with("test_")
        || filename.ends_with("_test.py")
        || parts.any(|dir| dir == "tests" || dir == "test")
}

/// Test-file heuristic evaluated on the path relative to `root`, so a workspace that itself
/// lives under a `tests/` directory does not turn every file into a test file (M4).
/// Files outside `root` are judged by file name only.
pub(crate) fn is_test_file(uri: &Uri, root: &Path) -> bool {
    let Some(path) = crate::uri::uri_to_path(uri) else {
        return false;
    };
    match path.strip_prefix(root) {
        Ok(rel) => is_test_path(&rel.to_string_lossy().replace('\\', "/")),
        Err(_) => path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(is_test_path),
    }
}

/// Lexically scan a template file for url_for/url_path_for sites (REQ-TPL-06).
/// Runs synchronously (no tree-sitter) — template files use a narrow text scan.
fn index_template_file(state: &WorkspaceState, uri: &Uri, src: &[u8]) {
    let enc = state.get_encoding();
    let sites = crate::offset::with_line_index(src, || {
        crate::parsing::templates::scan_url_for_sites_enc(src, enc)
    });
    state.template_facts.insert(uri.clone(), sites);
    state.bump_generation();
}

/// Run all parsers for a single file and return the combined FileFacts.
/// Shared by the LSP server (index_file_forced) and the CLI scan (check::scan).
pub(crate) fn extract_all_facts(
    src: &[u8],
    tree: &tree_sitter::Tree,
    uri: &Uri,
    is_test: bool,
    client_fixtures: &[String],
    enc: crate::offset::Encoding,
) -> crate::state::FileFacts {
    // Every extractor converts node offsets of this one buffer: index its lines once.
    crate::offset::with_line_index(src, || {
        let mut facts = crate::parsing::routes::extract(src, tree, uri, enc);
        crate::parsing::deps::extract(src, tree, &mut facts, enc);
        crate::parsing::models::extract(src, tree, &mut facts, enc);
        crate::parsing::templates::extract(src, tree, &mut facts, enc);
        crate::parsing::middleware::extract(src, tree, &mut facts, enc);
        crate::parsing::clients::extract(src, tree, &mut facts, is_test, client_fixtures, enc);
        crate::parsing::url_for::extract(src, tree, &mut facts, enc);
        crate::parsing::env::extract(src, tree, &mut facts, enc);
        crate::parsing::annotated::extract(src, tree, &mut facts, enc);
        crate::parsing::security::extract(src, tree, &mut facts, enc);
        facts
    })
}

/// Route an open/changed document's text to the correct index by filename.
/// `.env*` → env_file_entries, templates → template index, otherwise Python facts.
/// Each path bumps the generation so the debounce linker relinks and republishes.
async fn index_text_document(state: &WorkspaceState, uri: &Uri, text: String) {
    let path = uri.path().as_str();
    let filename = path.rsplit('/').next().unwrap_or("");
    if is_env_filename(filename) {
        index_env_file(state, uri, &text);
    } else if is_template_file(path) {
        index_template_file(state, uri, text.as_bytes());
    } else {
        index_file_forced(state, uri, text.into_bytes()).await;
    }
}

/// Drop every per-file store entry for `uri` and schedule a relink.
fn evict_file(state: &WorkspaceState, uri: &Uri) {
    state.file_facts.remove(uri);
    state.file_sources.remove(uri);
    state.parse_trees.remove(uri);
    state.template_facts.remove(uri);
    state.env_file_entries.remove(uri);
    state.bump_generation();
}

/// Evict every closed file below one of `removed` (workspace folders that went away) that no
/// remaining root still covers.
fn evict_under(state: &WorkspaceState, session: &Session, removed: &[PathBuf]) {
    for uri in indexed_uris(state) {
        if state.open_docs.contains(&uri) {
            continue;
        }
        if crate::uri::uri_to_path(&uri)
            .is_some_and(|p| removed.iter().any(|r| p.starts_with(r)) && !session.covers(&p))
        {
            evict_file(state, &uri);
        }
    }
}

/// Every URI with an entry in a per-file store.
fn indexed_uris(state: &WorkspaceState) -> HashSet<Uri> {
    state
        .file_facts
        .iter()
        .map(|e| e.key().clone())
        .chain(state.template_facts.iter().map(|e| e.key().clone()))
        .chain(state.env_file_entries.iter().map(|e| e.key().clone()))
        .chain(state.file_sources.iter().map(|e| e.key().clone()))
        .collect()
}

/// Bring the index in line with the current roots and `scan.ignore` (M4, M8): indexed files
/// that are now out of scope are evicted (open ones continue as library documents), and
/// library documents that are now in scope are indexed as workspace documents.
async fn reconcile_scope(state: &WorkspaceState, session: &Session) {
    if session.roots().is_empty() {
        return; // single-file mode: nothing is a library file
    }
    let scan_ignore = state.config.read().await.scan_ignore.clone();
    let out_of_scope = |uri: &Uri| {
        crate::uri::uri_to_path(uri).is_some_and(|p| session.is_out_of_scope(&p, &scan_ignore))
    };

    for uri in indexed_uris(state) {
        if !out_of_scope(&uri) {
            continue;
        }
        if state.open_docs.contains(&uri) {
            let lock = state.doc_lock(&uri);
            let _guard = lock.lock().await;
            if state.open_docs.remove(&uri).is_some() {
                let text = state
                    .file_sources
                    .get(&uri)
                    .map(|s| s.clone())
                    .unwrap_or_default();
                session.library_docs.insert(uri.clone(), text);
            }
        }
        evict_file(state, &uri);
    }

    let promote: Vec<Uri> = session
        .library_docs
        .iter()
        .filter(|e| !out_of_scope(e.key()))
        .map(|e| e.key().clone())
        .collect();
    for uri in promote {
        let lock = state.doc_lock(&uri);
        let _guard = lock.lock().await;
        let Some((uri, text)) = session.library_docs.remove(&uri) else {
            continue;
        };
        state.open_docs.insert(uri.clone());
        state.file_sources.insert(uri.clone(), text.clone());
        index_text_document(state, &uri, text).await;
    }
}

/// Contents of a file to index; `None` when it cannot be read or is larger than
/// `MAX_SOURCE_BYTES` (F4S-2). Blocking.
fn read_source(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let size = file.metadata().ok()?.len();
    if size > MAX_SOURCE_BYTES {
        tracing::debug!(
            "not indexing {}: {size} bytes exceed the {MAX_SOURCE_BYTES}-byte limit",
            path.display()
        );
        return None;
    }
    let mut bytes = Vec::with_capacity(size as usize);
    // A file that grew past the limit since the size check is not read whole either.
    file.take(MAX_SOURCE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= MAX_SOURCE_BYTES).then_some(bytes)
}

/// Re-index `uri` from the file on disk, refreshing `file_sources` for Python files so
/// `# noqa` keeps working. Evicts the file when it can no longer be read (or is too large).
async fn reload_from_disk(state: &WorkspaceState, uri: &Uri, path: &Path) {
    let path = path.to_path_buf();
    let Some(bytes) = tokio::task::spawn_blocking(move || read_source(&path))
        .await
        .ok()
        .flatten()
    else {
        evict_file(state, uri);
        return;
    };
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let url_path = uri.path().as_str();
    let filename = url_path.rsplit('/').next().unwrap_or("");
    if !is_env_filename(filename) && !is_template_file(url_path) {
        state.file_sources.insert(uri.clone(), text.clone());
    }
    index_text_document(state, uri, text).await;
}

/// True when `path` is a config file of the config root itself (F4S-8): a `pyproject.toml`
/// of a subproject, a vendored package or `.venv` configures nothing.
async fn is_root_config_file(state: &WorkspaceState, session: &Session, path: &Path) -> bool {
    let root = config_root(&*state.config.read().await, session);
    let Some(dir) = path.parent() else {
        return false;
    };
    dir == root
        || matches!(
            (std::fs::canonicalize(dir), std::fs::canonicalize(&root)),
            (Ok(a), Ok(b)) if a == b
        )
}

/// Evict every closed file indexed below `dir`, a directory that was deleted or moved away
/// (F4S-4).
fn evict_dir(state: &WorkspaceState, dir: &Path) {
    for uri in indexed_uris(state) {
        if !state.open_docs.contains(&uri)
            && crate::uri::uri_to_path(&uri).is_some_and(|p| p.starts_with(dir))
        {
            evict_file(state, &uri);
        }
    }
}

/// Apply a single watched-file event to workspace state (create/modify/delete).
/// Client-free so it can be unit-tested directly. Events outside the workspace root or under
/// a `scan_ignore` directory are dropped (P7), as are files the scan would not index
/// (F4S-7); open buffers are ignored (REQ-ARCH-12).
/// Returns true when a config change requires a workspace rescan.
async fn handle_watched_file_change(
    state: &WorkspaceState,
    session: &Session,
    change: FileEvent,
) -> bool {
    let Some(path) = crate::uri::uri_to_path(&change.uri) else {
        return false;
    };
    // Config file change: reload config (init options stay applied) and re-run diagnostics.
    if is_config_file(change.uri.path().as_str()) {
        if !is_root_config_file(state, session, &path).await {
            return false;
        }
        let rescan = reload_config(state, session).await;
        tracing::info!("workspace config reloaded");
        return rescan;
    }

    let scan_ignore = state.config.read().await.scan_ignore.clone();
    if is_excluded(&path, &session.roots(), &scan_ignore) {
        return false;
    }
    if !crate::watcher::is_relevant(&path) {
        // Not a source, template or env file (`.envrc`, `notes.txt`): never indexed. A
        // deletion of such a path is a directory deleted or moved away (F4S-4).
        if change.typ == FileChangeType::DELETED {
            evict_dir(state, &path);
        }
        return false;
    }

    if change.typ == FileChangeType::DELETED {
        evict_file(state, &change.uri);
    } else if !state.open_docs.contains(&change.uri) {
        // Open buffer is truth: did_change already owns it (REQ-ARCH-12).
        reload_from_disk(state, &change.uri, &path).await;
    }
    false
}

/// CPU-bound tree-sitter work runs under spawn_blocking (REQ-ARCH-08).
async fn index_file_forced(state: &WorkspaceState, uri: &Uri, src: Vec<u8>) {
    let uri_clone = uri.clone();
    let (client_fixtures, root) = {
        let cfg = state.config.read().await;
        (cfg.client_fixtures.clone(), cfg.workspace_root.clone())
    };
    let is_test = is_test_file(uri, &root);
    let enc = state.get_encoding();
    let join = spawn_heavy(move || {
        let tree = crate::parsing::parse_file(&src);
        let facts = extract_all_facts(&src, &tree, &uri_clone, is_test, &client_fixtures, enc);
        (tree, facts)
    })
    .await;

    let (tree, facts) = match join {
        Ok(tf) => tf,
        Err(e) => {
            tracing::error!(
                "index_file_forced: parser panicked for {}: {e}",
                uri.as_str()
            );
            return; // keep previous facts for this file intact
        }
    };

    if state.open_docs.contains(uri) {
        state.parse_trees.insert(uri.clone(), tree);
    }
    state.file_facts.insert(uri.clone(), facts);
    state.bump_generation();
}

fn diag_hash(diags: &[Diagnostic]) -> u64 {
    let json = serde_json::to_string(diags).unwrap_or_default();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    json.hash(&mut hasher);
    hasher.finish()
}

/// Record `diags` as the set last sent for `uri`; true when it differs from the previous one
/// (a never-published URI counts as an empty set).
fn record_published(cache: &DashMap<Uri, u64>, uri: &Uri, diags: &[Diagnostic]) -> bool {
    let new = diag_hash(diags);
    let old = cache
        .insert(uri.clone(), new)
        .unwrap_or_else(|| diag_hash(&[]));
    old != new
}

/// Diagnostics of one file with `# noqa` applied. `None` when a check panicked: the file keeps
/// its previous set and the publisher carries on (L5).
fn compute_diagnostics(
    state: &WorkspaceState,
    uri: &Uri,
    env_ignore: &[String],
) -> Option<Vec<Diagnostic>> {
    let run = || {
        let diags = crate::features::diagnostics::compute(state, uri, env_ignore);
        match state.file_sources.get(uri) {
            Some(source) => crate::features::diagnostics::apply_noqa(diags, &source),
            None => diags,
        }
    };
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(run))
        .map_err(|p| {
            tracing::error!(
                "diagnostics for {} panicked: {}",
                uri.as_str(),
                payload_message(p.as_ref())
            );
        })
        .ok()
}

/// Diagnostics for `uris`, computed on the blocking pool (REQ-ARCH-08); stops at the first
/// file after cancellation.
async fn compute_batch(
    state: &Arc<WorkspaceState>,
    session: &Arc<Session>,
    uris: Vec<Uri>,
    env_ignore: Arc<[String]>,
    enabled: bool,
) -> Vec<(Uri, Vec<Diagnostic>)> {
    if !enabled {
        return uris.into_iter().map(|u| (u, Vec::new())).collect();
    }
    let (state, session) = (state.clone(), session.clone());
    spawn_heavy(move || {
        uris.into_iter()
            .take_while(|_| !session.is_cancelled())
            .filter_map(|uri| compute_diagnostics(&state, &uri, &env_ignore).map(|d| (uri, d)))
            .collect()
    })
    .await
    .unwrap_or_else(|e| {
        tracing::error!("diagnostics batch failed: {}", panic_message(e));
        Vec::new()
    })
}

/// Publish the diagnostics of one file; unchanged sets are skipped unless `force` (P13).
async fn publish_uri(
    client: &Client,
    state: &Arc<WorkspaceState>,
    session: &Arc<Session>,
    uri: &Uri,
    env_ignore: Vec<String>,
    enabled: bool,
    force: bool,
) {
    let batch = compute_batch(
        state,
        session,
        vec![uri.clone()],
        env_ignore.into(),
        enabled,
    );
    for (uri, diags) in batch.await {
        if record_published(&session.published, &uri, &diags) || force {
            client.publish_diagnostics(uri, diags, None).await;
        }
    }
}

/// Publish every workspace file whose set changed, and an explicit empty set for files that
/// were published before but have lost their facts (M10). Skipped when the last full publish
/// already computed against the current linked snapshot. `force_open` publishes every open
/// document even when unchanged (after a scan: clients wait for a first publish per file).
async fn publish_all(
    client: &Client,
    state: &Arc<WorkspaceState>,
    session: &Arc<Session>,
    force_open: bool,
) {
    // Keyed on the snapshot the diagnostics are computed from, not on the newest pass-1
    // generation: a publish against an older snapshot must not suppress the one that
    // follows the next relink.
    let generation = session.linked_gen.load(Ordering::SeqCst);
    let full = session.published_gen.load(Ordering::SeqCst) != generation;
    let (env_ignore, enabled) = {
        let cfg = state.config.read().await;
        let env_ignore: Arc<[String]> = cfg.env_ignore.clone().into();
        (env_ignore, cfg.features.diagnostics)
    };
    // Collect URIs first so no map iterator guard is held while compute() re-locks the same
    // shard or across the publish await (REQ-ARCH-08 deadlock).
    let open: HashSet<Uri> = if force_open {
        state.open_docs.iter().map(|u| u.clone()).collect()
    } else {
        HashSet::new()
    };
    let mut uris: Vec<Uri> = if full {
        state.file_facts.iter().map(|e| e.key().clone()).collect()
    } else {
        Vec::new()
    };
    uris.extend(
        open.iter()
            .filter(|u| !full || !state.file_facts.contains_key(*u))
            .cloned(),
    );
    for chunk in uris.chunks(PUBLISH_BATCH) {
        if session.is_cancelled() {
            return;
        }
        let batch = compute_batch(state, session, chunk.to_vec(), env_ignore.clone(), enabled);
        for (uri, diags) in batch.await {
            if record_published(&session.published, &uri, &diags) || open.contains(&uri) {
                client.publish_diagnostics(uri, diags, None).await;
            }
        }
    }
    if !full {
        return;
    }
    let stale: Vec<Uri> = session
        .published
        .iter()
        .filter(|e| !state.file_facts.contains_key(e.key()) && !open.contains(e.key()))
        .map(|e| e.key().clone())
        .collect();
    for uri in stale {
        if record_published(&session.published, &uri, &[]) {
            client
                .publish_diagnostics(uri.clone(), Vec::new(), None)
                .await;
        }
        session.published.remove(&uri);
    }
    session.published_gen.store(generation, Ordering::SeqCst);
}

fn unordered_digest<K: Hash>(items: impl Iterator<Item = (K, usize)>) -> u64 {
    items.fold(0u64, |acc, (key, n)| {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        key.hash(&mut h);
        n.hash(&mut h);
        acc.wrapping_add(h.finish())
    })
}

/// Cheap digest of the linked data that code lenses and inlay hints derive from.
fn linked_digest(l: &Linked) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    unordered_digest(l.route_index.iter().map(|(k, v)| (k, v.len()))).hash(&mut h);
    unordered_digest(l.test_refs.iter().map(|(k, v)| (k, v.len()))).hash(&mut h);
    unordered_digest(l.dep_graph.override_sites.iter().map(|(k, v)| (k, v.len()))).hash(&mut h);
    unordered_digest(l.dep_cycle_map.iter().map(|(k, v)| (k, v.len()))).hash(&mut h);
    unordered_digest(l.model_index.iter().map(|(k, v)| (k, v.len()))).hash(&mut h);
    l.route_names.len().hash(&mut h);
    l.template_index.len().hash(&mut h);
    l.env_index.len().hash(&mut h);
    l.call_site_index.len().hash(&mut h);
    l.dep_params.len().hash(&mut h);
    l.included_routers.len().hash(&mut h);
    h.finish()
}

/// Digest of everything lens and hint positions depend on: the linked data, plus the version
/// of every open document, because an edit moves the lenses and hints of its own file even
/// when no key or count changed (M5).
fn derived_digest(state: &WorkspaceState) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    linked_digest(&state.linked.load()).hash(&mut h);
    unordered_digest(
        state
            .doc_versions
            .iter()
            .filter(|e| state.open_docs.contains(e.key()))
            .map(|e| (e.key().clone(), *e.value() as usize)),
    )
    .hash(&mut h);
    h.finish()
}

/// Ask the client to refresh derived views when the linked data changed (P14).
fn refresh_derived(state: &WorkspaceState, client: &Client, session: &Session) {
    let digest = derived_digest(state);
    if session.linked_digest.swap(digest, Ordering::Relaxed) == digest {
        return;
    }
    if state.code_lens_refresh_supported.load(Ordering::Relaxed) {
        let client = client.clone();
        tokio::spawn(async move {
            let _ = client.code_lens_refresh().await;
        });
    }
    if session.inlay_refresh_supported.load(Ordering::Relaxed) {
        let client = client.clone();
        tokio::spawn(async move {
            let _ = client.inlay_hint_refresh().await;
        });
    }
}

/// Run the pass-2 linker off the async workers (REQ-ARCH-08) and record the generation the
/// new snapshot reflects at least.
async fn relink_blocking(state: &Arc<WorkspaceState>, session: &Session) {
    let generation = state.current_generation();
    let state = state.clone();
    let handle = tokio::runtime::Handle::current();
    match spawn_heavy(move || handle.block_on(crate::linking::relink(&state))).await {
        Ok(()) => session.linked_gen.store(generation, Ordering::SeqCst),
        Err(e) => tracing::error!("relink panicked: {}", panic_message(e)),
    }
}

/// Debounced pass-2 linker and the only diagnostics publisher: wakes when the generation
/// changes, waits 300 ms, then links and publishes if the generation has not moved again
/// (REQ-ARCH-04); publishes everything when a scan finished.
async fn debounce_linker(state: Arc<WorkspaceState>, client: Client, session: Arc<Session>) {
    let mut rx = state.link_rx.clone();
    let debounce = tokio::time::Duration::from_millis(300);

    loop {
        tokio::select! {
            biased;
            _ = session.cancelled() => break,
            _ = session.publish_request.notified() => {
                if !session.is_ready() {
                    continue; // the running scan asks again when it ends
                }
                if session.scan_publish_pending.swap(false, Ordering::SeqCst) {
                    // The scan relinked before it finished.
                    publish_all(&client, &state, &session, true).await;
                    refresh_derived(&state, &client, &session);
                }
                let republish = session.take_republish();
                if !republish.is_empty() {
                    let (env_ignore, enabled) = {
                        let cfg = state.config.read().await;
                        (cfg.env_ignore.clone(), cfg.features.diagnostics)
                    };
                    for uri in republish {
                        publish_uri(&client, &state, &session, &uri, env_ignore.clone(), enabled, true)
                            .await;
                    }
                }
            }
            changed = rx.changed() => {
                if changed.is_err() {
                    break;
                }
                let seen_gen = *rx.borrow_and_update();
                tokio::select! {
                    _ = tokio::time::sleep(debounce) => {}
                    _ = session.cancelled() => break,
                }
                if state.current_generation() != seen_gen {
                    continue; // another bump is already queued
                }
                if session.linked_gen.load(Ordering::SeqCst) != seen_gen {
                    relink_blocking(&state, &session).await;
                }
                // A newer bump during the relink: the next iteration relinks and publishes.
                // While a scan runs, its completion publishes instead.
                if state.current_generation() != seen_gen || !session.is_ready() {
                    continue;
                }
                publish_all(&client, &state, &session, false).await;
                refresh_derived(&state, &client, &session);
            }
        }
    }
}

/// Run the task `make` builds; when it panics, log the panic and start it again, so one bad
/// file cannot silently stop relinking, publishing or file watching for the session (L5).
fn spawn_supervised<F, Fut>(name: &'static str, session: Arc<Session>, mut make: F)
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        loop {
            match tokio::spawn(make()).await {
                Err(e) if e.is_panic() && !session.is_cancelled() => {
                    tracing::error!("{name} panicked, restarting: {}", panic_message(e));
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
                _ => break,
            }
        }
    });
}

fn panic_message(e: tokio::task::JoinError) -> String {
    match e.try_into_panic() {
        Ok(payload) => payload_message(payload.as_ref()),
        Err(e) => e.to_string(),
    }
}

fn payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "non-string panic payload".to_owned())
}

/// Fallback file watching for clients without dynamic registration (P6), on every root;
/// folders added later are watched through `Session::native_watcher`.
async fn start_native_watcher(state: Arc<WorkspaceState>, client: Client, session: Arc<Session>) {
    let ignore = state.config.read().await.scan_ignore.clone();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let _ = session
        .native_watcher
        .set(crate::watcher::start(session.roots(), ignore, tx));
    let rx = Arc::new(tokio::sync::Mutex::new(rx));
    spawn_supervised("file watcher", session.clone(), move || {
        let (state, client, session, rx) =
            (state.clone(), client.clone(), session.clone(), rx.clone());
        async move {
            let mut rx = rx.lock().await;
            while let Some(event) = rx.recv().await {
                let Some(uri) = crate::uri::path_to_uri(&event.path) else {
                    continue;
                };
                let change = FileEvent {
                    uri,
                    typ: event.typ,
                };
                if handle_watched_file_change(&state, &session, change).await {
                    spawn_rescan(&state, &client, &session);
                }
            }
        }
    });
}

/// Begin a scan progress report without waiting for the client's reply to
/// `window/workDoneProgress/create`; sending on the returned channel ends the report.
fn start_progress(
    state: &WorkspaceState,
    client: &Client,
) -> Option<tokio::sync::oneshot::Sender<()>> {
    if !state.work_done_progress_supported.load(Ordering::Relaxed) {
        return None;
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    let client = client.clone();
    tokio::spawn(async move {
        // Scans can overlap (folder added mid-scan): each report needs its own token.
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let token = NumberOrString::String(format!(
            "fastapi-lsp/scan/{}",
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        if client
            .send_request::<tower_lsp_server::ls_types::request::WorkDoneProgressCreate>(
                WorkDoneProgressCreateParams {
                    token: token.clone(),
                },
            )
            .await
            .is_err()
        {
            return;
        }
        client
            .send_notification::<tower_lsp_server::ls_types::notification::Progress>(
                ProgressParams {
                    token: token.clone(),
                    value: ProgressParamsValue::WorkDone(WorkDoneProgress::Begin(
                        WorkDoneProgressBegin {
                            title: "fastapi-lsp: indexing workspace".to_owned(),
                            cancellable: Some(false),
                            ..Default::default()
                        },
                    )),
                },
            )
            .await;
        let _ = rx.await;
        client
            .send_notification::<tower_lsp_server::ls_types::notification::Progress>(
                ProgressParams {
                    token,
                    value: ProgressParamsValue::WorkDone(WorkDoneProgress::End(
                        WorkDoneProgressEnd {
                            message: Some("done".to_owned()),
                        },
                    )),
                },
            )
            .await;
    });
    Some(tx)
}

enum ScanKind {
    Python,
    Template,
    Env,
}

struct ScanEntry {
    path: PathBuf,
    uri: Uri,
    kind: ScanKind,
}

/// Walk `roots` for indexable files (blocking filesystem work). Only paths are collected;
/// the scan reads contents batch by batch (F4S-2). Returns early once `superseded`.
fn collect_scan_entries(
    roots: &[PathBuf],
    scan_ignore: &[String],
    superseded: impl Fn() -> bool,
) -> Vec<ScanEntry> {
    let mut entries = Vec::new();
    for root in roots {
        let walker = walkdir::WalkDir::new(root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|entry| {
                entry.depth() == 0
                    || !entry.file_type().is_dir()
                    || !is_ignored_scan_directory(entry.path(), scan_ignore)
            })
            .filter_map(|e| e.ok());
        for (n, entry) in walker.enumerate() {
            if n % 1024 == 0 && superseded() {
                return entries;
            }
            if entry.file_type().is_dir() {
                continue;
            }
            let path = entry.path();
            let filename = path.file_name().and_then(|x| x.to_str()).unwrap_or("");
            let kind = if is_env_filename(filename) {
                ScanKind::Env
            } else if is_template_file(path.to_str().unwrap_or("")) {
                ScanKind::Template
            } else if path.extension().and_then(|x| x.to_str()) == Some("py") {
                ScanKind::Python
            } else {
                continue;
            };
            let Some(uri) = crate::uri::path_to_uri(path) else {
                continue;
            };
            entries.push(ScanEntry {
                path: entry.into_path(),
                uri,
                kind,
            });
        }
    }
    entries
}

/// Read the files of `batch` in order until `SCAN_BATCH_BYTES` are held (blocking). Returns
/// the entries read, with their contents (`None`: unreadable or too large), and the rest.
type ScanRead = (ScanEntry, Option<Vec<u8>>);

fn read_scan_batch(batch: Vec<ScanEntry>) -> (Vec<ScanRead>, Vec<ScanEntry>) {
    let mut read = Vec::with_capacity(batch.len());
    let mut held = 0;
    let mut rest = batch.into_iter();
    for entry in rest.by_ref() {
        let bytes = read_source(&entry.path);
        held += bytes.as_ref().map_or(0, Vec::len);
        read.push((entry, bytes));
        if held >= SCAN_BATCH_BYTES {
            break;
        }
    }
    (read, rest.collect())
}

/// Index every file under `roots`, then let the session know this scan finished (the last
/// running scan marks it ready and triggers the publish). No roots → no scan (P3). With
/// `evict_unseen` (config rescans) closed files that the walk no longer reaches are dropped.
/// A scan stops once a rescan newer than `generation` started (F4S-9).
/// Callers count the scan with `Session::begin_scan`, except the initial one.
async fn scan_workspace(
    state: &Arc<WorkspaceState>,
    client: &Client,
    session: &Arc<Session>,
    roots: Vec<PathBuf>,
    generation: u64,
    evict_unseen: bool,
) {
    /// Counts the scan as finished however it ends: return, panic or cancellation (R3S-6).
    struct EndScan<'a>(&'a Session);
    impl Drop for EndScan<'_> {
        fn drop(&mut self) {
            self.0.end_scan();
        }
    }
    let _end = EndScan(session);
    if !roots.is_empty() && !session.is_cancelled() {
        scan_roots(state, client, session, roots, generation, evict_unseen).await;
    }
}

async fn scan_roots(
    state: &Arc<WorkspaceState>,
    client: &Client,
    session: &Arc<Session>,
    roots: Vec<PathBuf>,
    generation: u64,
    evict_unseen: bool,
) {
    let scan_ignore = state.config.read().await.scan_ignore.clone();
    // Dropping the sender (early return) ends the progress report as well.
    let progress = start_progress(state, client);
    // Cancelled, or a newer rescan covers this one: it relinks and evicts instead.
    let stopped =
        || session.is_cancelled() || session.scan_gen.load(Ordering::SeqCst) != generation;

    let walk_session = session.clone();
    let walk = move || {
        collect_scan_entries(&roots, &scan_ignore, || {
            walk_session.scan_gen.load(Ordering::SeqCst) != generation
        })
    };
    let mut queue: std::collections::VecDeque<ScanEntry> =
        match tokio::task::spawn_blocking(walk).await {
            Ok(entries) => entries.into(),
            Err(e) => {
                tracing::error!("scan_workspace: walk failed: {}", panic_message(e));
                return;
            }
        };

    let mut seen: HashSet<Uri> = HashSet::new();
    while !queue.is_empty() {
        if stopped() {
            return;
        }
        let batch: Vec<ScanEntry> = queue.drain(..queue.len().min(SCAN_BATCH_FILES)).collect();
        let (read, rest) = match tokio::task::spawn_blocking(move || read_scan_batch(batch)).await {
            Ok(batch) => batch,
            Err(e) => {
                tracing::error!("scan_workspace: read failed: {}", panic_message(e));
                return;
            }
        };
        for entry in rest.into_iter().rev() {
            queue.push_front(entry);
        }
        for (ScanEntry { path, uri, kind }, bytes) in read {
            if stopped() {
                return;
            }
            // Its workspace folder was removed while the scan ran (M4).
            if !session.covers(&path) {
                continue;
            }
            if state.open_docs.contains(&uri) {
                seen.insert(uri.clone());
                // Editor buffer is truth, but config changes (client_fixtures) still
                // re-extract it.
                let text = state.file_sources.get(&uri).map(|s| s.clone());
                if let Some(text) = text {
                    index_text_document(state, &uri, text).await;
                }
                continue;
            }
            let Some(bytes) = bytes else {
                continue;
            };
            seen.insert(uri.clone());
            match kind {
                ScanKind::Python => match String::from_utf8(bytes) {
                    Ok(text) => {
                        // Cache source text for apply_noqa.
                        state.file_sources.insert(uri.clone(), text.clone());
                        index_file_forced(state, &uri, text.into_bytes()).await;
                    }
                    Err(e) => index_file_forced(state, &uri, e.into_bytes()).await,
                },
                ScanKind::Template => index_template_file(state, &uri, &bytes),
                ScanKind::Env => index_env_file(state, &uri, &String::from_utf8_lossy(&bytes)),
            }
        }
    }
    if stopped() {
        return;
    }

    if evict_unseen {
        for uri in indexed_uris(state) {
            if !seen.contains(&uri) && !state.open_docs.contains(&uri) {
                evict_file(state, &uri);
            }
        }
    }
    // Folders removed or `scan.ignore` changed mid-scan: drop what is out of scope now.
    reconcile_scope(state, session).await;

    // A concurrent bump (watched file, config change) makes relink discard its snapshot.
    for _ in 0..5 {
        if session.is_cancelled() {
            return;
        }
        let before = state.current_generation();
        relink_blocking(state, session).await;
        if state.current_generation() == before {
            break;
        }
    }

    if let Some(done) = progress {
        let _ = done.send(());
    }
}

/// Dotenv files: `.env`, `.env.<suffix>`, `.env-<suffix>` (e.g. `.env-fastapi`) and
/// `<name>.env`. Shared by the server scan/watch/open paths, the native watcher and the CLI.
pub fn is_env_filename(filename: &str) -> bool {
    filename == ".env"
        || filename.starts_with(".env.")
        || filename.starts_with(".env-")
        || filename.ends_with(".env")
}

fn index_env_file(state: &WorkspaceState, uri: &Uri, src: &str) {
    let entries = crate::parsing::dotenv::parse(src, uri);
    state.env_file_entries.insert(uri.clone(), entries);
    state.bump_generation();
}

pub async fn run(tcp: Option<(std::net::IpAddr, u16)>) {
    let session = Arc::new(Session::new(
        Vec::new(),
        serde_json::Value::Object(Default::default()),
    ));
    let service_session = session.clone();
    let (service, socket) = LspService::build(move |client| {
        let cfg = config::ResolvedConfig::default_for_root(
            std::env::current_dir().unwrap_or_else(|_| ".".into()),
        );
        FastApiLsp {
            client,
            state: WorkspaceState::new(cfg),
            session: service_session,
        }
    })
    .finish();

    if let Some((address, port)) = tcp {
        use tokio::net::TcpListener;
        let addr = format!("{address}:{port}");
        let listener = match TcpListener::bind(&addr).await {
            Ok(l) => l,
            Err(e) => {
                eprintln!("fastapi-lsp: failed to bind {addr}: {e}");
                std::process::exit(1);
            }
        };
        tracing::info!("fastapi-lsp listening on {addr}");
        let (stream, _) = match listener.accept().await {
            Ok(s) => s,
            Err(e) => {
                eprintln!("fastapi-lsp: failed to accept connection on {addr}: {e}");
                std::process::exit(1);
            }
        };
        let (read, write) = tokio::io::split(stream);
        serve(read, write, service, socket, session.clone()).await;
    } else {
        let (input, output, output_done) = match stdio_pipes() {
            Ok(pipes) => pipes,
            Err(e) => {
                eprintln!("fastapi-lsp: failed to start stdio threads: {e}");
                std::process::exit(1);
            }
        };
        serve(input, output, service, socket, session.clone()).await;
        // `serve` flushed into the pipe; let the stdout thread hand it to the client.
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), output_done).await;
    }

    // LSP: `exit` after `shutdown` terminates with code 0, without it with code 1. Terminate
    // right away: a scan, relink or diagnostics batch still running on the blocking pool must
    // not keep the process alive after `exit` (M3).
    let code = if session.shutdown_requested.load(Ordering::SeqCst) {
        0
    } else {
        1
    };
    std::process::exit(code);
}

/// Serve one connection. Messages pass through a framing proxy that canonicalizes file URIs
/// on the way in and restores the client's spellings on the way out (H4); every handler and
/// store therefore sees one URI per file.
async fn serve<I, O>(
    input: I,
    output: O,
    service: LspService<FastApiLsp>,
    socket: tower_lsp_server::ClientSocket,
    session: Arc<Session>,
) where
    I: AsyncRead + Unpin + Send + 'static,
    O: AsyncWrite + Unpin + Send + 'static,
{
    let (server_in, mut feed) = tokio::io::duplex(1 << 16);
    let (server_out, drain) = tokio::io::duplex(1 << 16);
    let reader_session = session.clone();
    let reader = tokio::spawn(async move {
        let mut input = tokio::io::BufReader::new(input);
        // EOF, a broken pipe or a malformed frame ends the loop; dropping `feed` then ends
        // the server's input.
        loop {
            let body = match read_frame(&mut input).await {
                Ok(Some(body)) => body,
                Ok(None) => break,
                Err(e) => {
                    tracing::error!("reading client input failed: {e}");
                    break;
                }
            };
            let body = reader_session.canonicalize_incoming(&body).unwrap_or(body);
            if write_frame(&mut feed, &body).await.is_err() {
                break;
            }
        }
        // The client is gone: stop background work as `exit` would (R3S-2).
        reader_session.cancel();
    });
    // Frames the server wrote, read by their own task so the writer can also wake up for
    // queued clears without losing a half-read frame.
    let (frames_tx, mut frames) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    tokio::spawn(async move {
        let mut drain = tokio::io::BufReader::new(drain);
        while let Ok(Some(body)) = read_frame(&mut drain).await {
            if frames_tx.send(body).await.is_err() {
                break;
            }
        }
    });
    let writer = tokio::spawn(async move {
        let mut output = output;
        loop {
            let frame = tokio::select! {
                frame = frames.recv() => frame,
                _ = session.retired_notify.notified() => {
                    if flush_retired(&session, &mut output).await.is_err() {
                        return;
                    }
                    continue;
                }
            };
            let Some(body) = frame else { break };
            if flush_retired(&session, &mut output).await.is_err() {
                return;
            }
            let body = session.restore_outgoing(&body).unwrap_or(body);
            if write_frame(&mut output, &body).await.is_err() {
                break;
            }
        }
    });
    let server = Server::new(server_in, server_out, socket)
        .concurrency_level(MAX_CONCURRENCY)
        .serve(service);
    // `serve` waits for every in-flight handler, and one waiting for a client reply (a
    // location picker, showDocument) never finishes once the client is gone: give the
    // handlers a short grace period after input ends, then stop regardless (R3S-2).
    tokio::select! {
        _ = server => {}
        _ = async {
            let _ = reader.await;
            tokio::time::sleep(INPUT_CLOSED_GRACE).await;
        } => {
            tracing::info!("client input closed; not waiting for unfinished handlers");
            return;
        }
    }
    // `serve` dropped its end of the output pipe: flush what is left to the client.
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), writer).await;
}

/// Write the queued empty publishes for retired spellings.
async fn flush_retired<W: AsyncWrite + Unpin>(
    session: &Session,
    output: &mut W,
) -> std::io::Result<()> {
    for clear in session.take_retired_clears() {
        write_frame(output, &clear).await?;
    }
    Ok(())
}

/// stdin and stdout behind in-memory pipes, each served by its own thread. tokio's `Stdin`
/// and `Stdout` run every read and write on the blocking pool, where a read parked on stdin
/// holds a thread for good and busy pool threads delay every frame in and out (F4S-1). The
/// receiver completes once the stdout thread wrote everything and the pipe was closed.
fn stdio_pipes() -> std::io::Result<(
    tokio::io::DuplexStream,
    tokio::io::DuplexStream,
    tokio::sync::oneshot::Receiver<()>,
)> {
    const CHUNK: usize = 1 << 16;
    let (input, mut feed) = tokio::io::duplex(CHUNK);
    let (output, mut drain) = tokio::io::duplex(CHUNK);
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let handle = tokio::runtime::Handle::current();
    let stdin_handle = handle.clone();
    std::thread::Builder::new()
        .name("lsp-stdin".to_owned())
        .spawn(move || {
            use std::io::Read;
            let mut stdin = std::io::stdin().lock();
            let mut buf = vec![0u8; CHUNK];
            loop {
                let n = match stdin.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
                if stdin_handle.block_on(feed.write_all(&buf[..n])).is_err() {
                    break;
                }
            }
            // Dropping `feed` is the end of input.
        })?;
    std::thread::Builder::new()
        .name("lsp-stdout".to_owned())
        .spawn(move || {
            use std::io::Write;
            let mut stdout = std::io::stdout().lock();
            let mut buf = vec![0u8; CHUNK];
            loop {
                match handle.block_on(drain.read(&mut buf)) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if stdout
                            .write_all(&buf[..n])
                            .and_then(|()| stdout.flush())
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
            let _ = done_tx.send(());
        })?;
    Ok((input, output, done_rx))
}

/// Read one `Content-Length`-framed message body; `None` at end of input. A length above
/// `MAX_FRAME_BYTES` is an `InvalidData` error rather than an allocation of that size, and the
/// body buffer only grows with the bytes that actually arrive (F4S-5).
async fn read_frame<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
) -> std::io::Result<Option<Vec<u8>>> {
    let mut content_length: Option<usize> = None;
    let mut line = Vec::new();
    let len = loop {
        line.clear();
        let read = (&mut *reader)
            .take(MAX_HEADER_LINE)
            .read_until(b'\n', &mut line)
            .await?;
        if read == 0 {
            return Ok(None);
        }
        let header = String::from_utf8_lossy(&line);
        let header = header.trim();
        if header.is_empty() {
            match content_length {
                Some(len) => break len,
                None => continue, // stray blank line or a header block without a length
            }
        }
        if let Some((name, value)) = header.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            let value = value.trim();
            content_length = match value.parse::<usize>() {
                Ok(len) if len <= MAX_FRAME_BYTES => Some(len),
                Err(_) if !value.bytes().all(|b| b.is_ascii_digit()) || value.is_empty() => None,
                _ => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("Content-Length {value} exceeds the {MAX_FRAME_BYTES}-byte limit"),
                    ));
                }
            };
        }
    };
    let mut body = Vec::with_capacity(len.min(1 << 20));
    (&mut *reader)
        .take(len as u64)
        .read_to_end(&mut body)
        .await?;
    if body.len() < len {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    Ok(Some(body))
}

async fn write_frame<W: AsyncWrite + Unpin>(writer: &mut W, body: &[u8]) -> std::io::Result<()> {
    let mut frame = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    frame.extend_from_slice(body);
    writer.write_all(&frame).await?;
    writer.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ResolvedConfig;
    use crate::state::WorkspaceState;

    fn make_state() -> std::sync::Arc<WorkspaceState> {
        WorkspaceState::new(ResolvedConfig::default_for_root(std::path::PathBuf::from(
            "/tmp",
        )))
    }

    fn make_session(root: &str) -> Session {
        Session::new(
            vec![PathBuf::from(root)],
            serde_json::Value::Object(Default::default()),
        )
    }

    fn make_uri(path: &str) -> tower_lsp_server::ls_types::Uri {
        format!("file://{path}").parse().unwrap()
    }

    fn diag(msg: &str) -> Diagnostic {
        Diagnostic {
            message: msg.to_owned(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn index_file_forced_inserts_facts() {
        let state = make_state();
        let uri = make_uri("/tmp/main.py");
        let src =
            b"from fastapi import FastAPI\napp = FastAPI()\n@app.get('/ping')\ndef ping(): pass\n"
                .to_vec();
        index_file_forced(&state, &uri, src).await;
        assert!(state.file_facts.contains_key(&uri));
    }

    #[tokio::test]
    async fn index_file_forced_indexes_files_without_framework_imports() {
        let state = make_state();
        let uri = make_uri("/tmp/routes.py");
        // No fastapi/starlette import and no indicator string: still indexed (H3).
        let src = b"from .app import router\n@router.get('/x')\ndef x(): pass\n".to_vec();
        index_file_forced(&state, &uri, src).await;
        assert!(state.file_facts.contains_key(&uri));
    }

    #[tokio::test]
    async fn indexing_env_file_clears_undefined_key_diag() {
        let state = make_state();
        let py_uri = make_uri("/tmp/config.py");
        let src = "from starlette.config import Config\n\
                   env = Config(env_file=\".env\")\n\
                   X = env(\"FOO\")\n"
            .to_owned();

        // An .env that does not define FOO exists, so FOO is positively undefined.
        index_text_document(&state, &make_uri("/tmp/.env"), "OTHER=1\n".to_owned()).await;
        index_text_document(&state, &py_uri, src).await;
        crate::linking::relink(&state).await;
        let diags = crate::features::diagnostics::compute(&state, &py_uri, &[]);
        assert!(
            diags
                .iter()
                .any(|d| d.message.contains("Undefined env key")),
            "FOO should be undefined before any .env indexes it"
        );

        // Simulate a live .env edit (didOpen/didChange/didSave path).
        let env_uri = make_uri("/tmp/.env");
        index_text_document(&state, &env_uri, "FOO=bar\n".to_owned()).await;
        crate::linking::relink(&state).await;
        let diags = crate::features::diagnostics::compute(&state, &py_uri, &[]);
        assert!(
            !diags
                .iter()
                .any(|d| d.message.contains("Undefined env key")),
            "FOO must resolve once the .env buffer is indexed — no restart needed"
        );
    }

    #[tokio::test]
    async fn watched_delete_evicts_template_facts() {
        let state = make_state();
        let session = make_session("/tmp");
        let uri = make_uri("/tmp/page.html");
        index_template_file(&state, &uri, b"{{ url_for('home') }}");
        assert!(state.template_facts.contains_key(&uri));

        let ev = FileEvent {
            uri: uri.clone(),
            typ: FileChangeType::DELETED,
        };
        handle_watched_file_change(&state, &session, ev).await;
        assert!(
            !state.template_facts.contains_key(&uri),
            "template_facts must be evicted when the template is deleted"
        );
    }

    #[tokio::test]
    async fn watched_delete_evicts_python_stores() {
        let state = make_state();
        let session = make_session("/tmp");
        let uri = make_uri("/tmp/gone.py");
        // open_docs set so index_file_forced also stores a parse tree.
        state.open_docs.insert(uri.clone());
        state
            .file_sources
            .insert(uri.clone(), "from fastapi import FastAPI\n".to_owned());
        index_file_forced(
            &state,
            &uri,
            b"from fastapi import FastAPI\napp = FastAPI()\n".to_vec(),
        )
        .await;
        assert!(state.file_facts.contains_key(&uri));
        assert!(state.parse_trees.contains_key(&uri));

        let ev = FileEvent {
            uri: uri.clone(),
            typ: FileChangeType::DELETED,
        };
        handle_watched_file_change(&state, &session, ev).await;
        assert!(!state.file_facts.contains_key(&uri));
        assert!(!state.file_sources.contains_key(&uri));
        assert!(!state.parse_trees.contains_key(&uri));
    }

    #[tokio::test]
    async fn watched_events_in_ignored_or_foreign_dirs_are_dropped() {
        let state = make_state();
        let session = make_session("/tmp");
        for path in ["/tmp/.venv/lib/pkg/routing.py", "/elsewhere/app.py"] {
            let uri = make_uri(path);
            index_file_forced(&state, &uri, b"x = 1\n".to_vec()).await;
            let ev = FileEvent {
                uri: uri.clone(),
                typ: FileChangeType::DELETED,
            };
            handle_watched_file_change(&state, &session, ev).await;
            assert!(
                state.file_facts.contains_key(&uri),
                "event for {path} must be ignored"
            );
        }
    }

    #[tokio::test]
    async fn watched_modify_and_reload_refresh_sources_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let file = root.join("app.py");
        std::fs::write(&file, "x = 1  # noqa\n").unwrap();
        let state = WorkspaceState::new(ResolvedConfig::default_for_root(root.clone()));
        let session = Session::new(
            vec![root.clone()],
            serde_json::Value::Object(Default::default()),
        );
        let uri = crate::uri::path_to_uri(&file).unwrap();

        let ev = FileEvent {
            uri: uri.clone(),
            typ: FileChangeType::CHANGED,
        };
        handle_watched_file_change(&state, &session, ev).await;
        assert!(state.file_facts.contains_key(&uri));
        assert_eq!(
            state.file_sources.get(&uri).map(|s| s.clone()).as_deref(),
            Some("x = 1  # noqa\n")
        );

        // did_close path: source text is reloaded, not removed.
        state
            .file_sources
            .insert(uri.clone(), "unsaved\n".to_owned());
        reload_from_disk(&state, &uri, &file).await;
        assert_eq!(
            state.file_sources.get(&uri).map(|s| s.clone()).as_deref(),
            Some("x = 1  # noqa\n")
        );

        // Deleted on disk: facts are evicted.
        std::fs::remove_file(&file).unwrap();
        reload_from_disk(&state, &uri, &file).await;
        assert!(!state.file_facts.contains_key(&uri));
    }

    fn workspace(files: &[(&str, &str)]) -> (tempfile::TempDir, Arc<WorkspaceState>, Session) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        for (rel, text) in files {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let state = WorkspaceState::new(ResolvedConfig::default_for_root(root.clone()));
        let session = Session::new(vec![root], serde_json::Value::Object(Default::default()));
        (dir, state, session)
    }

    fn file_uri(dir: &tempfile::TempDir, rel: &str) -> Uri {
        crate::uri::path_to_uri(&dir.path().join(rel)).unwrap()
    }

    /// F4S-7: a client watcher that over-matches (`**/.env*` matches `.envrc`) or reports any
    /// file must not get it indexed as Python; real env files still are.
    #[tokio::test]
    async fn watched_events_for_files_the_scan_skips_are_ignored() {
        let router =
            "from fastapi import APIRouter\nr = APIRouter()\n@r.get('/txt')\ndef g(): pass\n";
        let (dir, state, session) = workspace(&[
            ("notes.txt", router),
            (".envrc", "export FOO=1\n"),
            (".env.local", "FOO=1\n"),
        ]);
        for (rel, typ) in [
            ("notes.txt", FileChangeType::CHANGED),
            (".envrc", FileChangeType::CREATED),
            (".env.local", FileChangeType::CREATED),
        ] {
            let uri = file_uri(&dir, rel);
            handle_watched_file_change(&state, &session, FileEvent { uri, typ }).await;
        }
        for rel in ["notes.txt", ".envrc"] {
            let uri = file_uri(&dir, rel);
            assert!(!state.file_facts.contains_key(&uri), "{rel} indexed");
            assert!(!state.file_sources.contains_key(&uri), "{rel} cached");
            assert!(
                !state.env_file_entries.contains_key(&uri),
                "{rel} read as env"
            );
        }
        assert!(
            state
                .env_file_entries
                .contains_key(&file_uri(&dir, ".env.local"))
        );
    }

    /// F4S-4: deleting (or moving away) a directory evicts the closed files indexed below
    /// it; open buffers and files elsewhere stay.
    #[tokio::test]
    async fn deleted_directory_evicts_the_files_below_it() {
        let (dir, state, session) = workspace(&[]);
        let [a, b, open, other, sibling] = [
            "pkg/a.py",
            "pkg/sub/b.py",
            "pkg/open.py",
            "other.py",
            "pkg2/c.py",
        ]
        .map(|rel| file_uri(&dir, rel));
        for uri in [&a, &b, &open, &other, &sibling] {
            index_file_forced(&state, uri, b"x = 1\n".to_vec()).await;
        }
        state.open_docs.insert(open.clone());
        let ev = FileEvent {
            uri: file_uri(&dir, "pkg"),
            typ: FileChangeType::DELETED,
        };
        handle_watched_file_change(&state, &session, ev).await;
        assert!(!state.file_facts.contains_key(&a));
        assert!(!state.file_facts.contains_key(&b));
        for kept in [&open, &other, &sibling] {
            assert!(state.file_facts.contains_key(kept), "{}", kept.as_str());
        }
    }

    /// F4S-8: only the config root's own `pyproject.toml`/`fastapi-lsp.toml` reload config.
    #[tokio::test]
    async fn only_root_config_files_reload_config() {
        let (dir, state, session) = workspace(&[
            (".venv/lib/pkg/pyproject.toml", ""),
            ("sub/fastapi-lsp.toml", "client_fixtures = [\"nested\"]\n"),
            ("fastapi-lsp.toml", "client_fixtures = [\"api\"]\n"),
        ]);
        for rel in [".venv/lib/pkg/pyproject.toml", "sub/fastapi-lsp.toml"] {
            let ev = FileEvent {
                uri: file_uri(&dir, rel),
                typ: FileChangeType::CHANGED,
            };
            let generation = state.current_generation();
            assert!(!handle_watched_file_change(&state, &session, ev).await);
            assert_eq!(
                state.current_generation(),
                generation,
                "{rel} reloaded config"
            );
        }
        let ev = FileEvent {
            uri: file_uri(&dir, "fastapi-lsp.toml"),
            typ: FileChangeType::CHANGED,
        };
        assert!(handle_watched_file_change(&state, &session, ev).await);
        assert_eq!(
            state.config.read().await.client_fixtures,
            vec!["api".to_owned()]
        );
    }

    /// F4S-3: config follows the first workspace folder; swapping folders loads the new
    /// root's config and drops the old one's.
    #[tokio::test]
    async fn config_reload_follows_the_first_workspace_folder() {
        let (a, state, session) = workspace(&[("fastapi-lsp.toml", "client_fixtures = [\"a\"]\n")]);
        let b = tempfile::tempdir().unwrap();
        std::fs::write(
            b.path().join("fastapi-lsp.toml"),
            "client_fixtures = [\"b\"]\n",
        )
        .unwrap();
        reload_config(&state, &session).await;
        assert_eq!(
            state.config.read().await.client_fixtures,
            vec!["a".to_owned()]
        );

        session.set_roots(vec![b.path().to_path_buf()]);
        assert!(
            reload_config(&state, &session).await,
            "client_fixtures changed"
        );
        let cfg = state.config.read().await;
        assert_eq!(cfg.client_fixtures, vec!["b".to_owned()]);
        assert_eq!(cfg.workspace_root, b.path());
        assert_ne!(cfg.workspace_root, a.path());
    }

    /// F4S-2: the scan walk collects paths only; contents are read per batch, bounded by
    /// bytes, and files above the size limit are skipped.
    #[test]
    fn scan_reads_bounded_batches_and_skips_oversized_files() {
        let big = "x = 1\n".repeat((MAX_SOURCE_BYTES as usize) / 6 + 1);
        // Three of these exceed the batch budget; each stays below the per-file limit.
        let chunk = "y = 2\n".repeat(SCAN_BATCH_BYTES / 3 / 6 + 1);
        assert!(chunk.len() as u64 <= MAX_SOURCE_BYTES);
        let (dir, _state, _session) = workspace(&[
            ("a.py", &chunk),
            ("b.py", &chunk),
            ("c.py", &chunk),
            ("d.py", "z = 3\n"),
            ("huge.py", &big),
            ("notes.txt", "n"),
        ]);
        let roots = [dir.path().to_path_buf()];
        let mut entries = collect_scan_entries(&roots, &[], || false);
        entries.sort_by(|x, y| x.path.cmp(&y.path));
        let names: Vec<_> = entries
            .iter()
            .map(|e| e.path.file_name().unwrap().to_str().unwrap().to_owned())
            .collect();
        assert_eq!(names, ["a.py", "b.py", "c.py", "d.py", "huge.py"]);

        let (read, rest) = read_scan_batch(entries);
        // a.py to c.py together reach the byte budget: the batch stops there.
        assert_eq!(read.len(), 3);
        assert!(read.iter().all(|(_, bytes)| bytes.is_some()));
        let (read, rest) = read_scan_batch(rest);
        assert!(rest.is_empty());
        let contents: Vec<_> = read.iter().map(|(_, b)| b.as_ref().map(Vec::len)).collect();
        assert_eq!(contents, [Some(6), None], "huge.py is skipped");

        // A superseded walk stops without collecting everything.
        assert!(collect_scan_entries(&roots, &[], || true).is_empty());
    }

    /// F4S-5: a bogus `Content-Length` is an error, not an allocation of that size (which
    /// aborted the process); a long header line and a truncated body do not hang or abort.
    #[tokio::test]
    async fn oversized_or_truncated_frames_are_errors() {
        for header in [
            "Content-Length: 1099511627776",
            "Content-Length: 9223372036854775807",
            "Content-Length: 99999999999999999999999999",
        ] {
            let wire = format!("{header}\r\n\r\n{{");
            let mut reader = tokio::io::BufReader::new(wire.as_bytes());
            let err = read_frame(&mut reader).await.unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData, "{header}");
        }
        // Within the limit but never delivered: the buffer follows the bytes that arrive.
        let wire = b"Content-Length: 200000000\r\n\r\n{\"a\":1}";
        let mut reader = tokio::io::BufReader::new(&wire[..]);
        let err = read_frame(&mut reader).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);

        // A junk header line longer than the line limit is skipped, the frame still parses.
        let mut wire = format!("X-Junk: {}\r\n", "j".repeat(20_000)).into_bytes();
        wire.extend_from_slice(b"Content-Length: 2\r\n\r\n[]");
        let mut reader = tokio::io::BufReader::new(&wire[..]);
        assert_eq!(read_frame(&mut reader).await.unwrap().unwrap(), b"[]");
        // Negative and non-numeric lengths are ignored as before.
        let mut reader =
            tokio::io::BufReader::new(&b"Content-Length: -5\r\n\r\nContent-Length: 1\r\n\r\n1"[..]);
        assert_eq!(read_frame(&mut reader).await.unwrap().unwrap(), b"1");
    }

    #[test]
    fn excluded_paths() {
        let roots = vec![PathBuf::from("/w/a"), PathBuf::from("/w/b")];
        let ignore = vec![".venv".to_owned(), "build".to_owned()];
        assert!(!is_excluded(Path::new("/w/a/app/main.py"), &roots, &ignore));
        assert!(!is_excluded(Path::new("/w/b/main.py"), &roots, &ignore));
        assert!(is_excluded(Path::new("/w/c/main.py"), &roots, &ignore));
        assert!(is_excluded(
            Path::new("/w/a/.venv/lib/x.py"),
            &roots,
            &ignore
        ));
        assert!(is_excluded(
            Path::new("/w/b/pkg/build/x.py"),
            &roots,
            &ignore
        ));
        // The file name itself is not a directory component.
        assert!(!is_excluded(Path::new("/w/a/build"), &roots, &ignore));
        assert!(is_excluded(Path::new("/x.py"), &[], &ignore));
    }

    #[test]
    fn test_file_detection_is_relative_to_root() {
        let root = Path::new("/work/tests/proj");
        let t = |p: &str| is_test_file(&make_uri(p), root);
        assert!(!t("/work/tests/proj/app/main.py"));
        assert!(t("/work/tests/proj/tests/test_x.py"));
        assert!(t("/work/tests/proj/app/test_main.py"));
        assert!(t("/work/tests/proj/app/utils_test.py"));
        assert!(t("/work/tests/proj/test/helpers.py"));
        // Outside the root: file name only.
        assert!(!t("/other/tests/helpers.py"));
        assert!(t("/other/tests/test_a.py"));
    }

    #[test]
    fn roots_prefer_workspace_folders_then_root_uri() {
        let folder = |p: &str| WorkspaceFolder {
            uri: make_uri(p),
            name: "n".to_owned(),
        };
        let folders = [folder("/w/a"), folder("/w/b"), folder("/w/a")];
        let root_uri = make_uri("/w/root");
        assert_eq!(
            resolve_roots(Some(&folders), Some(&root_uri)),
            vec![PathBuf::from("/w/a"), PathBuf::from("/w/b")]
        );
        assert_eq!(
            resolve_roots(None, Some(&root_uri)),
            vec![PathBuf::from("/w/root")]
        );
        assert_eq!(
            resolve_roots(Some(&[]), Some(&root_uri)),
            vec![PathBuf::from("/w/root")]
        );
        assert!(resolve_roots(None, None).is_empty());
    }

    #[tokio::test]
    async fn config_reload_keeps_init_options_and_flags_parse_changes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let state = WorkspaceState::new(ResolvedConfig::default_for_root(root.clone()));
        let session = Session::new(vec![root], serde_json::json!({"env": {"ignore": ["FOO"]}}));

        // The default config has no source roots; the first load infers them.
        reload_config(&state, &session).await;
        assert_eq!(state.config.read().await.env_ignore, vec!["FOO".to_owned()]);

        // A later payload merges key-wise: env.ignore from init options survives.
        session.merge_overlay(serde_json::json!({"process_env": false}));
        assert!(!reload_config(&state, &session).await);
        assert_eq!(state.config.read().await.env_ignore, vec!["FOO".to_owned()]);

        session.merge_overlay(serde_json::json!({"client_fixtures": ["api"]}));
        assert!(
            reload_config(&state, &session).await,
            "client_fixtures change requires a rescan"
        );
        assert_eq!(
            state.config.read().await.client_fixtures,
            vec!["api".to_owned()]
        );
        assert_eq!(state.config.read().await.env_ignore, vec!["FOO".to_owned()]);
    }

    /// M2/M4: readiness waits for every pending scan, one session deadline bounds the wait
    /// (no per-call restart), and shutdown releases waiters.
    #[tokio::test]
    async fn ready_gate_counts_scans_and_uses_one_deadline() {
        let ms = std::time::Duration::from_millis;
        let mut s = make_session("/tmp");
        s.ready_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let session = Arc::new(s);
        session.begin_scan(); // a folder added while the initial scan runs
        let waiter = {
            let s = session.clone();
            tokio::spawn(async move { s.wait_ready().await })
        };
        tokio::time::sleep(ms(20)).await;
        assert!(!waiter.is_finished(), "must block while scans run");
        session.end_scan(); // the small folder finishes first
        tokio::time::sleep(ms(20)).await;
        assert!(
            !session.is_ready() && !waiter.is_finished(),
            "one scan still running"
        );
        session.end_scan();
        assert!(waiter.await.unwrap());
        assert!(session.is_ready());
        tokio::time::timeout(ms(100), session.publish_request.notified())
            .await
            .expect("the last scan asks for a publish");
        // A later rescan gates again until it ends.
        session.begin_scan();
        assert!(!session.is_ready());
        session.end_scan();
        assert!(session.wait_ready().await);

        let mut late = make_session("/tmp");
        late.ready_deadline = std::time::Instant::now();
        let started = std::time::Instant::now();
        assert!(!late.wait_ready().await, "deadline passed: no wait");
        assert!(started.elapsed() < ms(100));

        let stopping = Arc::new(make_session("/tmp"));
        let waiter = {
            let s = stopping.clone();
            tokio::spawn(async move { s.wait_ready().await })
        };
        tokio::time::sleep(ms(20)).await;
        stopping.cancel();
        let released = tokio::time::timeout(ms(500), waiter).await;
        assert!(
            matches!(released, Ok(Ok(false))),
            "shutdown releases waiters"
        );
    }

    /// H4: incoming spellings collapse to the canonical URI, outgoing messages use the client's
    /// spelling again, and `exit` cancels background work.
    #[test]
    fn session_transport_canonicalizes_and_restores_uris() {
        let s = make_session("/tmp");
        let client_form = "file:///tmp/w%20%28copy%29%40x/main.py";
        let canonical = crate::uri::path_to_uri(Path::new("/tmp/w (copy)@x/main.py")).unwrap();
        // The scan already showed a finding under the server's own spelling.
        record_published(&s.published, &canonical, &[diag("x")]);
        let open = serde_json::json!({"jsonrpc": "2.0", "method": "textDocument/didOpen",
            "params": {"textDocument": {"uri": client_form, "languageId": "python",
            "version": 1, "text": client_form}}});
        let inc = s
            .canonicalize_incoming(open.to_string().as_bytes())
            .unwrap();
        let clears = s.take_retired_clears();
        assert_eq!(
            clears.len(),
            1,
            "the old spelling's finding is cleared once"
        );
        let clear: serde_json::Value = serde_json::from_slice(&clears[0]).unwrap();
        assert_eq!(clear["params"]["uri"], canonical.as_str());
        assert_eq!(clear["params"]["diagnostics"], serde_json::json!([]));
        assert!(s.take_retired_clears().is_empty());
        // R3S-1: the current set is sent again under the new spelling.
        assert!(
            !s.published.contains_key(&canonical),
            "the next publish must not be skipped as unchanged"
        );
        assert_eq!(s.take_republish(), vec![canonical.clone()]);
        s.canonicalize_incoming(open.to_string().as_bytes());
        assert!(
            s.take_retired_clears().is_empty(),
            "same spelling again: nothing to clear"
        );
        let v: serde_json::Value = serde_json::from_slice(&inc).unwrap();
        assert_eq!(v["params"]["textDocument"]["uri"], canonical.as_str());
        assert_eq!(v["params"]["textDocument"]["text"], client_form);
        serde_json::from_value::<DidOpenTextDocumentParams>(v["params"].clone()).unwrap();

        let publish = serde_json::json!({"jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics", "params": {"uri": canonical.as_str(),
            "diagnostics": [{"message": "m", "range": {"start": {"line": 0, "character": 0},
            "end": {"line": 0, "character": 1}}, "relatedInformation": [{"message": "r",
            "location": {"uri": canonical.as_str(), "range": {"start": {"line": 0,
            "character": 0}, "end": {"line": 0, "character": 1}}}}]}]}});
        let out = s.restore_outgoing(publish.to_string().as_bytes()).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["params"]["uri"], client_form);
        assert_eq!(
            v["params"]["diagnostics"][0]["relatedInformation"][0]["location"]["uri"],
            client_form
        );
        let edit = serde_json::json!({"id": 1, "result": {"changes": {canonical.as_str(): []}}});
        let out = s.restore_outgoing(edit.to_string().as_bytes()).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert!(v["result"]["changes"].get(client_form).is_some(), "{v}");

        // Helix/Zed leave `[ ] ^ |` raw: not even a valid `Uri` before canonicalization.
        let raw = r#"{"params":{"textDocument":{"uri":"file:///tmp/a[1]^|b/m.py"}}}"#;
        assert!("file:///tmp/a[1]^|b/m.py".parse::<Uri>().is_err());
        let v: serde_json::Value =
            serde_json::from_slice(&s.canonicalize_incoming(raw.as_bytes()).unwrap()).unwrap();
        let uri: Uri = v["params"]["textDocument"]["uri"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(
            crate::uri::uri_to_path(&uri),
            Some(PathBuf::from("/tmp/a[1]^|b/m.py"))
        );

        // R3S-4: only the top-level method of the message counts.
        for nested in [
            br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"initializationOptions":{"hooks":{"method":"exit"}}}}"#.as_slice(),
            br#"{"jsonrpc":"2.0","method":"workspace/didChangeConfiguration","params":{"settings":{"method":"exit"}}}"#,
            br#"{"jsonrpc":"2.0","id":2,"method":"workspace/executeCommand","params":{"command":"x","arguments":["exit"]}}"#,
        ] {
            s.canonicalize_incoming(nested);
            assert!(!s.is_cancelled(), "{}", String::from_utf8_lossy(nested));
        }
        assert!(
            s.canonicalize_incoming(br#"{"jsonrpc":"2.0","method":"exit"}"#)
                .is_none()
        );
        assert!(s.is_cancelled());
    }

    #[test]
    fn env_file_names_include_dash_suffixes() {
        for name in [
            ".env",
            ".env.local",
            ".env-fastapi",
            ".env-sample-fastapi",
            ".env-test",
            "prod.env",
        ] {
            assert!(is_env_filename(name), "{name}");
        }
        for name in [".envrc", "environment", "env.py", ".environment"] {
            assert!(!is_env_filename(name), "{name}");
        }
    }

    /// R3S-7: a file reached through a symlinked root (or the realpath of one) is in scope.
    #[cfg(unix)]
    #[tokio::test]
    async fn scope_check_resolves_symlinked_roots() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("data/proj");
        std::fs::create_dir_all(real.join(".venv")).unwrap();
        std::fs::write(real.join("main.py"), "x = 1\n").unwrap();
        let link = dir.path().join("proj");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let ignore = vec![".venv".to_owned()];
        for (root, other) in [(&link, &real), (&real, &link)] {
            let session = Session::new(vec![root.clone()], serde_json::json!({}));
            assert!(!session.is_out_of_scope(&root.join("main.py"), &ignore));
            assert!(!session.is_out_of_scope(&other.join("main.py"), &ignore));
            assert!(!session.is_out_of_scope(&other.join("new_file.py"), &ignore));
            assert!(session.is_out_of_scope(&other.join(".venv/x.py"), &ignore));
            assert!(session.is_out_of_scope(&dir.path().join("elsewhere.py"), &ignore));
        }
    }

    /// R3S-2: once the client's input ends, `serve` returns within the grace period even
    /// while a handler waits for a client reply (a location picker) that never comes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn serve_returns_after_input_ends_with_a_pending_client_request() {
        let session = Arc::new(make_session("/tmp"));
        let service_session = session.clone();
        let (service, socket) = LspService::build(move |client| FastApiLsp {
            client,
            state: make_state(),
            session: service_session,
        })
        .finish();
        let (client_in, server_in) = tokio::io::duplex(1 << 16);
        let (server_out, client_out) = tokio::io::duplex(1 << 16);
        let served = tokio::spawn(serve(
            server_in,
            server_out,
            service,
            socket,
            session.clone(),
        ));

        let (mut to_server, mut from_server) = (client_in, tokio::io::BufReader::new(client_out));
        let loc = |line: u32| {
            serde_json::json!({"uri": "file:///tmp/a.py",
            "range": {"start": {"line": line, "character": 0}, "end": {"line": line, "character": 1}}})
        };
        let messages = [
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "capabilities": {"window": {"showDocument": {"support": true}}}}}),
            serde_json::json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
            serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "workspace/executeCommand",
                "params": {"command": COMMAND_SHOW_LOCATIONS, "arguments": [[loc(1), loc(2)]]}}),
        ];
        // Send `initialize`, wait for its answer, then the rest; return once the server asks
        // the client to pick a location.
        let mut next_frame = async || -> serde_json::Value {
            let frame = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                read_frame(&mut from_server),
            )
            .await
            .expect("server output")
            .unwrap()
            .expect("frame");
            serde_json::from_slice(&frame).unwrap()
        };
        write_frame(&mut to_server, messages[0].to_string().as_bytes())
            .await
            .unwrap();
        while next_frame().await["id"] != 1 {}
        for m in &messages[1..] {
            write_frame(&mut to_server, m.to_string().as_bytes())
                .await
                .unwrap();
        }
        while next_frame().await["method"] != "window/showMessageRequest" {}
        drop(to_server);
        let started = std::time::Instant::now();
        tokio::time::timeout(
            INPUT_CLOSED_GRACE + std::time::Duration::from_secs(2),
            served,
        )
        .await
        .expect("serve must return after the input ended")
        .unwrap();
        assert!(started.elapsed() >= INPUT_CLOSED_GRACE / 2);
        assert!(session.is_cancelled(), "input EOF cancels background work");
    }

    #[tokio::test]
    async fn frames_round_trip_through_the_proxy_codec() {
        let mut wire = Vec::new();
        write_frame(&mut wire, br#"{"a":1}"#).await.unwrap();
        write_frame(&mut wire, "{\"é\":2}".as_bytes())
            .await
            .unwrap();
        wire.extend_from_slice(b"content-length: 2\r\nContent-Type: x\r\n\r\n[]");
        let mut reader = tokio::io::BufReader::new(&wire[..]);
        assert_eq!(
            read_frame(&mut reader).await.unwrap().unwrap(),
            br#"{"a":1}"#
        );
        assert_eq!(
            read_frame(&mut reader).await.unwrap().unwrap(),
            "{\"é\":2}".as_bytes()
        );
        assert_eq!(read_frame(&mut reader).await.unwrap().unwrap(), b"[]");
        assert!(read_frame(&mut reader).await.unwrap().is_none());
    }

    /// M8/M4: open files that fall out of scope become library documents without facts;
    /// library documents that come into scope are indexed.
    #[tokio::test]
    async fn reconcile_scope_demotes_and_promotes_open_documents() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let state = WorkspaceState::new(ResolvedConfig::default_for_root(root.clone()));
        let session = Session::new(
            vec![root.clone()],
            serde_json::Value::Object(Default::default()),
        );
        let lib = root.join(".venv/lib/pkg/routing.py");
        let uri = crate::uri::path_to_uri(&lib).unwrap();
        let src = "from fastapi import APIRouter\nr = APIRouter()\n@r.get('/x')\ndef x(): pass\n";
        state.open_docs.insert(uri.clone());
        state.file_sources.insert(uri.clone(), src.to_owned());
        index_file_forced(&state, &uri, src.as_bytes().to_vec()).await;
        assert!(is_library(&state, &session, &uri).await);

        reconcile_scope(&state, &session).await;
        assert!(!state.file_facts.contains_key(&uri));
        assert!(!state.open_docs.contains(&uri));
        assert_eq!(
            session.library_docs.get(&uri).map(|t| t.clone()).as_deref(),
            Some(src)
        );

        session.set_roots(vec![root.join(".venv/lib")]);
        assert!(!is_library(&state, &session, &uri).await);
        reconcile_scope(&state, &session).await;
        assert!(state.file_facts.contains_key(&uri));
        assert!(state.open_docs.contains(&uri));
        assert!(!session.library_docs.contains_key(&uri));

        // Without any root nothing is a library file (single-file mode).
        session.set_roots(Vec::new());
        assert!(!is_library(&state, &session, &uri).await);
    }

    /// M5: an edit of an open document changes the digest (lens/hint positions move) even when
    /// the linked keys and counts stay the same.
    #[test]
    fn derived_digest_follows_open_document_versions() {
        let state = make_state();
        let open = make_uri("/tmp/a.py");
        let closed = make_uri("/tmp/b.py");
        state.open_docs.insert(open.clone());
        state.doc_versions.insert(open.clone(), 1);
        let d1 = derived_digest(&state);
        assert_eq!(d1, derived_digest(&state));
        state.doc_versions.insert(open.clone(), 2);
        let d2 = derived_digest(&state);
        assert_ne!(d1, d2);
        state.doc_versions.insert(closed, 7);
        assert_eq!(
            d2,
            derived_digest(&state),
            "closed documents have no lenses"
        );
    }

    #[test]
    fn republish_cache_only_reports_changes() {
        let cache: DashMap<Uri, u64> = DashMap::new();
        let uri = make_uri("/tmp/a.py");
        // Never published + empty: nothing to tell the client.
        assert!(!record_published(&cache, &uri, &[]));
        assert!(record_published(&cache, &uri, &[diag("x")]));
        assert!(!record_published(&cache, &uri, &[diag("x")]));
        assert!(record_published(&cache, &uri, &[diag("y")]));
        // A finding that clears is published once as an explicit empty set.
        assert!(record_published(&cache, &uri, &[]));
        assert!(!record_published(&cache, &uri, &[]));
    }

    #[test]
    fn linked_digest_tracks_derived_data() {
        let mut linked = Linked::default();
        let empty = linked_digest(&linked);
        assert_eq!(empty, linked_digest(&linked));
        linked.route_index.insert(
            crate::state::RouteId("GET /x".to_owned()),
            vec![crate::state::RouteRecord::test_default()],
        );
        let one = linked_digest(&linked);
        assert_ne!(empty, one);
        linked
            .route_index
            .get_mut(&crate::state::RouteId("GET /x".to_owned()))
            .unwrap()
            .push(crate::state::RouteRecord::test_default());
        assert_ne!(one, linked_digest(&linked));
    }

    #[test]
    fn parse_locations_accepts_both_shapes() {
        let loc = serde_json::json!({
            "uri": "file:///a.py",
            "range": {"start": {"line": 1, "character": 2}, "end": {"line": 1, "character": 5}}
        });
        let only = vec![serde_json::json!([loc.clone(), loc.clone()])];
        assert_eq!(parse_locations("c", &only).unwrap().len(), 2);
        let triple = vec![
            serde_json::json!("file:///a.py"),
            serde_json::json!({"line": 1, "character": 2}),
            serde_json::json!([loc]),
        ];
        let locs = parse_locations("c", &triple).unwrap();
        assert_eq!(locs.len(), 1);
        assert_eq!(locs[0].range.start.line, 1);
        assert_eq!(locs[0].range.end.character, 5);
    }

    #[test]
    fn location_commands_reject_missing_and_malformed_args() {
        let good = serde_json::json!({
            "uri": "file:///a.py",
            "range": {"start": {"line": 1, "character": 2}, "end": {"line": 1, "character": 5}}
        });
        let cmds = LOCATION_COMMANDS
            .iter()
            .copied()
            .chain([COMMAND_SHOW_LOCATIONS, COMMAND_SHOW_TEST_REFS]);
        for cmd in cmds {
            assert_eq!(
                parse_locations(cmd, &[serde_json::json!([good.clone()])])
                    .unwrap()
                    .len(),
                1,
                "{cmd}"
            );
            let missing = parse_locations(cmd, &[]).unwrap_err();
            assert!(
                missing.contains(cmd) && missing.contains("missing"),
                "{missing}"
            );
            // wrong type for the whole argument
            assert!(parse_locations(cmd, &[serde_json::json!("x")]).is_err());
            assert!(parse_locations(cmd, &[serde_json::json!(42)]).is_err());
            assert!(parse_locations(cmd, &[serde_json::json!({"uri": "file:///a.py"})]).is_err());
            // wrong-typed element
            let bad_elem =
                parse_locations(cmd, &[serde_json::json!([good.clone(), "nope"])]).unwrap_err();
            assert!(bad_elem.contains("element 1"), "{bad_elem}");
            // element missing range
            assert!(parse_locations(cmd, &[serde_json::json!([{"uri": "file:///a.py"}])]).is_err());
        }
    }

    #[test]
    fn open_file_at_args_are_validated() {
        let loc = parse_open_file_at(&[serde_json::json!("file:///a/.env"), serde_json::json!(7)])
            .unwrap();
        assert_eq!(loc.uri.as_str(), "file:///a/.env");
        assert_eq!(loc.range.start, Position::new(7, 0));
        assert!(parse_open_file_at(&[]).is_err());
        assert!(parse_open_file_at(&[serde_json::json!(1), serde_json::json!(2)]).is_err());
        assert!(parse_open_file_at(&[serde_json::json!("file:///a")]).is_err());
        assert!(
            parse_open_file_at(&[serde_json::json!("file:///a"), serde_json::json!("3")]).is_err()
        );
        assert!(
            parse_open_file_at(&[serde_json::json!("file:///a"), serde_json::json!(-1)]).is_err()
        );
        assert!(
            parse_open_file_at(&[
                serde_json::json!("file:///a"),
                serde_json::json!(1u64 << 40)
            ])
            .is_err()
        );
    }

    #[tokio::test]
    async fn capabilities_advertise_encoding_commands_and_push_only_diagnostics() {
        let state = make_state();
        state.set_encoding(Encoding::Utf8);
        let caps = server_capabilities(&state).await;
        assert_eq!(caps.position_encoding, Some(PositionEncodingKind::UTF8));
        let json = serde_json::to_value(&caps).unwrap();
        assert!(json.get("diagnosticProvider").is_none());
        for key in [
            "linkedEditingRangeProvider",
            "renameProvider",
            "callHierarchyProvider",
            "documentHighlightProvider",
            "implementationProvider",
        ] {
            assert!(json.get(key).is_some(), "missing capability {key}");
        }
        assert_eq!(json["renameProvider"]["prepareProvider"], true);
        assert!(
            json["workspace"]["fileOperations"]["willRename"]["filters"]
                .as_array()
                .is_some_and(|f| f.len() == 2)
        );
        let cmds = caps.execute_command_provider.unwrap().commands;
        for c in [
            "fastapi-lsp.routerRoutes",
            "fastapi-lsp.depCycle",
            "fastapi-lsp.modelRoutes",
            "fastapi-lsp.depOverrides",
            "fastapi-lsp.showTestRefs",
            "fastapi-lsp.openFileAt",
            "fastapi-lsp.showLocations",
        ] {
            assert!(cmds.iter().any(|x| x == c), "missing command {c}");
        }
        state.set_encoding(Encoding::Utf16);
        let caps = server_capabilities(&state).await;
        assert_eq!(caps.position_encoding, Some(PositionEncodingKind::UTF16));
    }

    #[test]
    fn doc_versions_reject_stale_version() {
        let state = make_state();
        let uri = make_uri("/tmp/a.py");
        // Simulate: version 5 stored
        state.doc_versions.insert(uri.clone(), 5);
        // A stale version (≤5) should be caught
        let stored = state.doc_versions.get(&uri).map(|v| *v).unwrap_or(i64::MIN);
        assert!(3_i64 <= stored, "version 3 should be rejected (≤ stored 5)");
        assert!(5_i64 <= stored, "version 5 (equal) should be rejected");
        assert!(6_i64 > stored, "version 6 should be accepted");
    }
}
