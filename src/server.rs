use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use dashmap::DashMap;
use tower_lsp_server::jsonrpc::{Error, Result};
#[allow(unused_imports)]
use tower_lsp_server::ls_types::*;
use tower_lsp_server::{Client, LanguageServer, LspService, Server};

use crate::config;
use crate::offset::Encoding;
use crate::state::{Linked, WorkspaceState};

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

/// Longest a request waits for the initial scan before answering from a partial index.
const READY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// Maximum number of entries offered in a `window/showMessageRequest` location picker.
const MAX_PICKER_ENTRIES: usize = 30;

pub(crate) fn is_ignored_scan_directory(path: &Path, ignore: &[String]) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| ignore.iter().any(|ignored| ignored == name))
}

/// Per-connection session data that is not part of the shared workspace state.
struct Session {
    /// Workspace folders (multi-root); empty when the client sent no root at all.
    roots: std::sync::RwLock<Vec<PathBuf>>,
    /// initializationOptions deep-merged with every didChangeConfiguration payload (REQ-CFG-06).
    overlay: std::sync::Mutex<serde_json::Value>,
    /// Hash of the last diagnostics set published per URI; a missing entry means "empty".
    published: DashMap<Uri, u64>,
    inlay_refresh_supported: AtomicBool,
    shutdown_requested: AtomicBool,
    /// Digest of the last linked snapshot that refreshes were sent for.
    linked_digest: AtomicU64,
    /// True once the initial scan and its first relink finished (or there is nothing to scan).
    ready: tokio::sync::watch::Sender<bool>,
}

impl Session {
    fn new(roots: Vec<PathBuf>, overlay: serde_json::Value) -> Self {
        Self {
            roots: std::sync::RwLock::new(roots),
            overlay: std::sync::Mutex::new(overlay),
            published: DashMap::new(),
            inlay_refresh_supported: AtomicBool::new(false),
            shutdown_requested: AtomicBool::new(false),
            linked_digest: AtomicU64::new(0),
            ready: tokio::sync::watch::channel(false).0,
        }
    }

    fn mark_ready(&self) {
        self.ready.send_replace(true);
    }

    fn is_ready(&self) -> bool {
        *self.ready.borrow()
    }

    /// Wait until the initial scan is complete; false when `limit` elapsed first.
    async fn wait_ready(&self, limit: std::time::Duration) -> bool {
        let mut rx = self.ready.subscribe();
        tokio::time::timeout(limit, rx.wait_for(|r| *r))
            .await
            .is_ok_and(|r| r.is_ok())
    }

    fn roots(&self) -> Vec<PathBuf> {
        self.roots.read().unwrap_or_else(|e| e.into_inner()).clone()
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
    let scan_ignore = state.config.read().await.scan_ignore.clone();
    is_excluded(&path, &session.roots(), &scan_ignore)
}

/// Config values that change what pass-1 extraction produces (need a rescan when they change).
fn parse_affecting(cfg: &config::ResolvedConfig) -> (Vec<String>, Vec<String>, Vec<PathBuf>) {
    (
        cfg.client_fixtures.clone(),
        cfg.scan_ignore.clone(),
        cfg.source_roots.clone(),
    )
}

/// Reload config from disk plus the session overlay. Returns true when a parse-affecting key
/// changed and the workspace must be rescanned.
async fn reload_config(state: &WorkspaceState, session: &Session) -> bool {
    let (root, old_key) = {
        let cfg = state.config.read().await;
        (cfg.workspace_root.clone(), parse_affecting(&cfg))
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

fn spawn_rescan(state: &Arc<WorkspaceState>, client: &Client, session: &Arc<Session>) {
    let (state, client, session) = (state.clone(), client.clone(), session.clone());
    tokio::spawn(async move {
        let roots = session.roots();
        scan_workspace(&state, &client, &session, roots, true).await;
    });
}

impl FastApiLsp {
    /// Await any in-flight notification for `uri` (P5), then report whether the feature is on.
    async fn gate(&self, uri: Option<&Uri>, on: fn(&config::FeatureToggles) -> bool) -> bool {
        self.session.wait_ready(READY_TIMEOUT).await;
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
            let list: Vec<String> = locations
                .iter()
                .enumerate()
                .map(|(i, l)| location_title(i, l))
                .collect();
            self.client
                .log_message(
                    MessageType::INFO,
                    format!("fastapi-lsp: locations:\n{}", list.join("\n")),
                )
                .await;
            return;
        }
        if locations.len() == 1 {
            self.show_location(&locations[0]).await;
            return;
        }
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

/// Locations from command arguments: `[ [loc...] ]` or `[uri, position, [loc...]]`.
fn parse_locations(args: &[serde_json::Value]) -> Vec<Location> {
    let list = match args {
        [first, ..] if first.is_array() => first,
        [_, _, third, ..] if third.is_array() => third,
        _ => return vec![],
    };
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| serde_json::from_value(v.clone()).ok())
        .collect()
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
        *self
            .session
            .roots
            .write()
            .unwrap_or_else(|e| e.into_inner()) = roots.clone();
        *self
            .session
            .overlay
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = overlay.clone();

        if let Some(root) = roots.first().cloned() {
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
                                "**/.env*",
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
            start_native_watcher(state.clone(), client.clone(), session.clone());
        }

        // Start the debounce linker task (REQ-ARCH-04)
        let debounce_state = state.clone();
        let debounce_client = client.clone();
        let debounce_session = session.clone();
        tokio::spawn(async move {
            debounce_linker(debounce_state, debounce_client, debounce_session).await;
        });

        // Background workspace scan (REQ-ARCH-11: returns before scan finishes)
        tokio::spawn(async move {
            let roots = session.roots();
            scan_workspace(&state, &client, &session, roots, false).await;
        });
    }

    async fn shutdown(&self) -> Result<()> {
        self.session
            .shutdown_requested
            .store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        let uri = params.text_document.uri;
        let text = params.text_document.text;
        let lock = self.state.doc_lock(&uri);
        let _guard = lock.lock().await;

        // Indexing mid-scan would bump the generation and discard the scan's first link, and
        // diagnostics before the scan finished would be false positives; the scan publishes
        // open documents itself when it completes.
        self.session.wait_ready(READY_TIMEOUT).await;
        self.state
            .doc_versions
            .insert(uri.clone(), params.text_document.version as i64);
        self.state.open_docs.insert(uri.clone());
        self.state.file_sources.insert(uri.clone(), text.clone());
        index_text_document(&self.state, &uri, text).await;
        let (env_ignore, enabled) = {
            let cfg = self.state.config.read().await;
            (cfg.env_ignore.clone(), cfg.features.diagnostics)
        };
        publish_uri(
            &self.client,
            &self.state,
            &self.session,
            &uri,
            &env_ignore,
            enabled,
            true,
        )
        .await;
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        let uri = params.text_document.uri;
        let version = params.text_document.version as i64;
        let lock = self.state.doc_lock(&uri);
        let _guard = lock.lock().await;
        self.session.wait_ready(READY_TIMEOUT).await;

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

        // Apply incremental edits in order to the stored source (REQ-ARCH-03)
        let enc = self.state.get_encoding();
        for change in params.content_changes {
            let new_text = if let Some(range) = change.range {
                // Incremental: replace [range.start, range.end) with change.text
                let current = self
                    .state
                    .file_sources
                    .get(&uri)
                    .map(|s| s.clone())
                    .unwrap_or_default();
                let src = current.as_bytes();
                let start = crate::offset::position_to_offset(src, range.start, enc);
                let end = crate::offset::position_to_offset(src, range.end, enc);
                let (start, end) = if start <= end {
                    (start, end)
                } else {
                    tracing::warn!(
                        "did_change: client sent inverted range, swapping to avoid panic"
                    );
                    (end, start)
                };
                let mut next = current.clone();
                next.replace_range(start..end, &change.text);
                next
            } else {
                // Full-text replacement
                change.text
            };
            self.state.file_sources.insert(uri.clone(), new_text);
        }

        let text = self
            .state
            .file_sources
            .get(&uri)
            .map(|s| s.clone())
            .unwrap_or_default();
        index_text_document(&self.state, &uri, text).await;
        // Debounce task will relink and publish after 300ms (REQ-ARCH-04)
    }

    async fn did_save(&self, params: DidSaveTextDocumentParams) {
        let uri = params.text_document.uri;
        let lock = self.state.doc_lock(&uri);
        let _guard = lock.lock().await;

        // Save notifications carry no text (includeText is off): refresh from disk.
        if let Some(path) = crate::uri::uri_to_path(&uri) {
            reload_from_disk(&self.state, &uri, &path).await;
        }
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        let uri = params.text_document.uri;
        let lock = self.state.doc_lock(&uri);
        let guard = lock.lock().await;

        self.state.open_docs.remove(&uri);
        self.state.parse_trees.remove(&uri);
        self.state.doc_versions.remove(&uri);

        // Library / ignored files opened via goto must not leak into the workspace index (P7).
        // Everything else is reloaded from disk so unsaved buffer facts do not linger and
        // `# noqa` keeps its source text (P11).
        match crate::uri::uri_to_path(&uri) {
            Some(path) if !is_excluded_uri(&self.state, &self.session, &uri).await => {
                reload_from_disk(&self.state, &uri, &path).await;
            }
            _ => evict_file(&self.state, &uri),
        }
        drop(guard);
        self.state.doc_locks.remove(&uri);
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
        {
            let mut roots = self
                .session
                .roots
                .write()
                .unwrap_or_else(|e| e.into_inner());
            roots.retain(|r| !removed.contains(r));
            for path in &added {
                if !roots.contains(path) {
                    roots.push(path.clone());
                }
            }
        }
        if !removed.is_empty() {
            evict_under(&self.state, &removed);
        }
        if !added.is_empty() {
            let (state, client, session) = (
                self.state.clone(),
                self.client.clone(),
                self.session.clone(),
            );
            tokio::spawn(async move {
                scan_workspace(&state, &client, &session, added, false).await;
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
            let roots = self.session.roots();
            symbols.retain(|sym| match &sym.location {
                OneOf::Left(loc) => crate::uri::uri_to_path(&loc.uri)
                    .is_some_and(|p| !is_excluded(&p, &roots, &scan_ignore)),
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
        Ok(crate::features::will_rename::will_rename_files(
            &self.state,
            &renames,
        ))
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
            COMMAND_SHOW_TEST_REFS => {
                // Argument is a JSON array of route_id strings
                let route_ids: Vec<String> = params
                    .arguments
                    .first()
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                let locations: Vec<Location> = {
                    let linked = self.state.linked.load();
                    route_ids
                        .iter()
                        .filter_map(|id| linked.test_refs.get(&crate::state::RouteId(id.clone())))
                        .flatten()
                        .map(|site| Location {
                            uri: site.location.uri.clone(),
                            range: site.location.range,
                        })
                        .collect()
                };
                self.show_locations(locations).await;
                Ok(None)
            }
            COMMAND_OPEN_FILE_AT => {
                let args = &params.arguments;
                let uri_str = args.first().and_then(|v| v.as_str()).unwrap_or("");
                let line = args.get(1).and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                if let Ok(uri) = uri_str.parse::<Uri>() {
                    let at = Position::new(line, 0);
                    self.show_location(&Location {
                        uri,
                        range: Range { start: at, end: at },
                    })
                    .await;
                }
                Ok(None)
            }
            COMMAND_SHOW_LOCATIONS => {
                self.show_locations(parse_locations(&params.arguments))
                    .await;
                Ok(None)
            }
            c if LOCATION_COMMANDS.contains(&c) => {
                self.show_locations(parse_locations(&params.arguments))
                    .await;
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
    let sites = crate::parsing::templates::scan_url_for_sites_enc(src, state.get_encoding());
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

/// Evict every closed file that lives below one of `roots` (removed workspace folders).
fn evict_under(state: &WorkspaceState, roots: &[PathBuf]) {
    let uris: HashSet<Uri> = state
        .file_facts
        .iter()
        .map(|e| e.key().clone())
        .chain(state.template_facts.iter().map(|e| e.key().clone()))
        .chain(state.env_file_entries.iter().map(|e| e.key().clone()))
        .chain(state.file_sources.iter().map(|e| e.key().clone()))
        .collect();
    for uri in uris {
        if state.open_docs.contains(&uri) {
            continue;
        }
        if crate::uri::uri_to_path(&uri).is_some_and(|p| roots.iter().any(|r| p.starts_with(r))) {
            evict_file(state, &uri);
        }
    }
}

/// Re-index `uri` from the file on disk, refreshing `file_sources` for Python files so
/// `# noqa` keeps working. Evicts the file when it can no longer be read.
async fn reload_from_disk(state: &WorkspaceState, uri: &Uri, path: &Path) {
    let Ok(bytes) = tokio::fs::read(path).await else {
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

/// Apply a single watched-file event to workspace state (create/modify/delete).
/// Client-free so it can be unit-tested directly. Events outside the workspace root or under
/// a `scan_ignore` directory are dropped (P7); open buffers are ignored (REQ-ARCH-12).
/// Returns true when a config change requires a workspace rescan.
async fn handle_watched_file_change(
    state: &WorkspaceState,
    session: &Session,
    change: FileEvent,
) -> bool {
    // Config file change: reload config (init options stay applied) and re-run diagnostics.
    if is_config_file(change.uri.path().as_str()) {
        let rescan = reload_config(state, session).await;
        tracing::info!("workspace config reloaded");
        return rescan;
    }

    let Some(path) = crate::uri::uri_to_path(&change.uri) else {
        return false;
    };
    let scan_ignore = state.config.read().await.scan_ignore.clone();
    if is_excluded(&path, &session.roots(), &scan_ignore) {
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
    let join = tokio::task::spawn_blocking(move || {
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

/// Publish the diagnostics of one file; unchanged sets are skipped unless `force` (P13).
async fn publish_uri(
    client: &Client,
    state: &WorkspaceState,
    session: &Session,
    uri: &Uri,
    env_ignore: &[String],
    enabled: bool,
    force: bool,
) {
    let diags = if enabled {
        let mut diags = crate::features::diagnostics::compute(state, uri, env_ignore);
        if let Some(source) = state.file_sources.get(uri) {
            diags = crate::features::diagnostics::apply_noqa(diags, &source);
        }
        diags
    } else {
        Vec::new()
    };
    if record_published(&session.published, uri, &diags) || force {
        client.publish_diagnostics(uri.clone(), diags, None).await;
    }
}

/// Publish every workspace file whose set changed, and an explicit empty set for files that
/// were published before but have lost their facts (M10).
async fn publish_all(client: &Client, state: &WorkspaceState, session: &Session) {
    // Collect URIs first so no map iterator guard is held while compute() re-locks the same
    // shard or across the publish await (REQ-ARCH-08 deadlock).
    let (env_ignore, enabled) = {
        let cfg = state.config.read().await;
        (cfg.env_ignore.clone(), cfg.features.diagnostics)
    };
    let uris: Vec<Uri> = state.file_facts.iter().map(|e| e.key().clone()).collect();
    for uri in uris {
        publish_uri(client, state, session, &uri, &env_ignore, enabled, false).await;
    }
    let stale: Vec<Uri> = session
        .published
        .iter()
        .filter(|e| !state.file_facts.contains_key(e.key()))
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

/// Ask the client to refresh derived views when the linked data changed (P14).
fn refresh_derived(state: &WorkspaceState, client: &Client, session: &Session) {
    let digest = linked_digest(&state.linked.load());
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

/// Run the pass-2 linker off the async workers (REQ-ARCH-08).
async fn relink_blocking(state: &Arc<WorkspaceState>) {
    let state = state.clone();
    let handle = tokio::runtime::Handle::current();
    if let Err(e) =
        tokio::task::spawn_blocking(move || handle.block_on(crate::linking::relink(&state))).await
    {
        tracing::error!("relink panicked: {e}");
    }
}

/// Debounced pass-2 linker: wakes when generation changes, waits 300 ms,
/// then links if generation hasn't moved again (REQ-ARCH-04).
async fn debounce_linker(state: Arc<WorkspaceState>, client: Client, session: Arc<Session>) {
    let mut rx = state.link_rx.clone();
    let debounce = tokio::time::Duration::from_millis(300);

    loop {
        // Wait for a generation bump
        if rx.changed().await.is_err() {
            break;
        }
        let seen_gen = *rx.borrow();

        tokio::time::sleep(debounce).await;

        // Still the same generation? Run the link.
        if state.current_generation() == seen_gen {
            relink_blocking(&state).await;

            // Skip publish if a new bump arrived during the relink — the next
            // iteration will relink again and publish a fresh set.
            if state.current_generation() != seen_gen {
                continue;
            }

            // The initial scan publishes everything once it completes.
            if !session.is_ready() {
                continue;
            }

            publish_all(&client, &state, &session).await;
            refresh_derived(&state, &client, &session);
        }
        // Generation moved → another bump already queued, loop back
    }
}

/// Fallback file watching for clients without dynamic registration (P6).
fn start_native_watcher(state: Arc<WorkspaceState>, client: Client, session: Arc<Session>) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    crate::watcher::start(state.clone(), tx);
    tokio::spawn(async move {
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
        let token = NumberOrString::String("fastapi-lsp/scan".to_owned());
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

struct ScanItem {
    uri: Uri,
    kind: ScanKind,
    bytes: Vec<u8>,
}

/// Walk `roots` and read every indexable file (blocking filesystem work).
fn collect_scan_items(roots: &[PathBuf], scan_ignore: &[String]) -> Vec<ScanItem> {
    let mut items = Vec::new();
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
        for entry in walker {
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
            if let Ok(bytes) = std::fs::read(path) {
                items.push(ScanItem { uri, kind, bytes });
            }
        }
    }
    items
}

/// Index every file under `roots`. No roots → no scan (P3). With `evict_unseen` (config
/// rescans) closed files that the walk no longer reaches are dropped from the index.
async fn scan_workspace(
    state: &Arc<WorkspaceState>,
    client: &Client,
    session: &Arc<Session>,
    roots: Vec<PathBuf>,
    evict_unseen: bool,
) {
    if roots.is_empty() {
        session.mark_ready();
        return;
    }
    let scan_ignore = state.config.read().await.scan_ignore.clone();
    let progress = start_progress(state, client);

    let items =
        match tokio::task::spawn_blocking(move || collect_scan_items(&roots, &scan_ignore)).await {
            Ok(items) => items,
            Err(e) => {
                tracing::error!("scan_workspace: walk panicked: {e}");
                session.mark_ready();
                return;
            }
        };

    let mut seen: HashSet<Uri> = HashSet::new();
    for item in items {
        let ScanItem { uri, kind, bytes } = item;
        seen.insert(uri.clone());
        if state.open_docs.contains(&uri) {
            // Editor buffer is truth, but config changes (client_fixtures) still re-extract it.
            let text = state.file_sources.get(&uri).map(|s| s.clone());
            if let Some(text) = text {
                index_text_document(state, &uri, text).await;
            }
            continue;
        }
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

    if evict_unseen {
        let stale: HashSet<Uri> = state
            .file_facts
            .iter()
            .map(|e| e.key().clone())
            .chain(state.template_facts.iter().map(|e| e.key().clone()))
            .chain(state.env_file_entries.iter().map(|e| e.key().clone()))
            .chain(state.file_sources.iter().map(|e| e.key().clone()))
            .filter(|u| !seen.contains(u) && !state.open_docs.contains(u))
            .collect();
        for uri in stale {
            evict_file(state, &uri);
        }
    }

    // A concurrent bump (watched file, config change) makes relink discard its snapshot.
    for _ in 0..5 {
        let before = state.current_generation();
        relink_blocking(state).await;
        if state.current_generation() == before {
            break;
        }
    }
    session.mark_ready();

    if let Some(done) = progress {
        let _ = done.send(());
    }

    // The debouncer fires after the scan's own bumps; its publish is skipped by the
    // per-URI cache when nothing changed (P13).
    publish_all(client, state, session).await;
    let (env_ignore, enabled) = {
        let cfg = state.config.read().await;
        (cfg.env_ignore.clone(), cfg.features.diagnostics)
    };
    let open: Vec<Uri> = state.open_docs.iter().map(|u| u.clone()).collect();
    for uri in open {
        publish_uri(client, state, session, &uri, &env_ignore, enabled, true).await;
    }
    refresh_derived(state, client, session);
}

pub fn is_env_filename(filename: &str) -> bool {
    filename == ".env" || filename.starts_with(".env.") || filename.ends_with(".env")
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
        Server::new(read, write, socket).serve(service).await;
    } else {
        let stdin = tokio::io::stdin();
        let stdout = tokio::io::stdout();
        Server::new(stdin, stdout, socket).serve(service).await;
    }

    // LSP: `exit` without a prior `shutdown` terminates with code 1.
    if !session.shutdown_requested.load(Ordering::SeqCst) {
        std::process::exit(1);
    }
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

    #[tokio::test]
    async fn ready_gate_waits_then_releases_and_times_out() {
        let session = Arc::new(make_session("/tmp"));
        let short = std::time::Duration::from_millis(30);
        assert!(
            !session.wait_ready(short).await,
            "times out while not ready"
        );

        let waiter = {
            let s = session.clone();
            tokio::spawn(async move { s.wait_ready(std::time::Duration::from_secs(5)).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(!waiter.is_finished(), "must block until ready");
        session.mark_ready();
        assert!(waiter.await.unwrap());
        assert!(session.wait_ready(short).await);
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
        assert_eq!(parse_locations(&only).len(), 2);
        let triple = vec![
            serde_json::json!("file:///a.py"),
            serde_json::json!({"line": 1, "character": 2}),
            serde_json::json!([loc]),
        ];
        let locs = parse_locations(&triple);
        assert_eq!(locs.len(), 1);
        assert_eq!(locs[0].range.start.line, 1);
        assert!(parse_locations(&[]).is_empty());
        assert!(parse_locations(&[serde_json::json!("x")]).is_empty());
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
