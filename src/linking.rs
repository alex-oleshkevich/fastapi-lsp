use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tower_lsp_server::ls_types::{Position, Range, Uri};

use crate::state::{
    AppDecl, ChainLink, ClassStrAttrs, ClientCall, ClientCallSite, DepGraph, EnvEntry,
    FStringSegment, FileFacts, IncludeCall, Linked, Location, Method, MiddlewareCall, MwInit,
    MwKwarg, MwSource, NodeId, PathTrie, PendingDecl, PrefixPart, PrefixValue, ResolvedPath,
    RouteId, RouteRecord, RouterDecl, ScopedImports, SettingsClassDecl, SettingsField, TemplateDir,
    TrieNode, WorkspaceState,
};

pub async fn relink(state: &Arc<WorkspaceState>) {
    let generation_before = state.current_generation();
    let (configured_roots, workspace_root, settings_env_files) = {
        let cfg = state.config.read().await;
        (
            cfg.template_roots.clone(),
            cfg.workspace_root.clone(),
            cfg.settings_env_files.clone(),
        )
    };
    let new_linked = build(
        state,
        generation_before,
        &configured_roots,
        &workspace_root,
        &settings_env_files,
    );

    if state.current_generation() != generation_before {
        tracing::debug!("generation moved during link, discarding stale snapshot");
        return;
    }

    state.linked.store(Arc::new(new_linked));
    tracing::debug!("linked generation {generation_before}");
}

/// `(line, character)` of a position; source-order key.
type Pos = (u32, u32);

fn pos(p: Position) -> Pos {
    (p.line, p.character)
}

/// Sort key of a route record: records reached from an app first (apps by file and
/// position), then by the source positions of the include calls / route down the chain
/// (= FastAPI registration order), then by handler file.
type OrderKey = (bool, Option<(String, Pos)>, Vec<Pos>, String);

/// Link `state`'s facts synchronously (tests of consumers that need real extraction).
#[cfg(test)]
pub(crate) fn link_for_test(state: &WorkspaceState) -> Linked {
    build(state, 1, &[], Path::new(""), &[])
}

/// Like [`link_for_test`], with the template roots derived from the facts as `relink` does.
#[cfg(test)]
pub(crate) fn link_with_template_roots_for_test(
    state: &WorkspaceState,
    workspace_root: &Path,
) -> Linked {
    build(state, 1, &[], workspace_root, &[])
}

/// Source-order key of each route. Stacked decorators of one handler arrive in registration
/// order (bottom decorator first, descending source position); the group's positions are
/// handed out ascending in that order, so the first-registered route keeps the earliest slot
/// relative to include calls while path anchors stay untouched.
fn stacked_route_positions(routes: &[crate::state::RouteFact]) -> Vec<Pos> {
    let own: Vec<Pos> = routes
        .iter()
        .map(|r| pos(r.path_range.map_or(r.handler_range.start, |p| p.start)))
        .collect();
    let mut out = own.clone();
    let mut i = 0;
    while i < routes.len() {
        let mut j = i + 1;
        while j < routes.len()
            && routes[j].handler_range == routes[i].handler_range
            && routes[j].handler_name == routes[i].handler_name
        {
            j += 1;
        }
        if j - i > 1 {
            let mut group = own[i..j].to_vec();
            group.sort_unstable();
            out[i..j].copy_from_slice(&group);
        }
        i = j;
    }
    out
}

fn build(
    state: &WorkspaceState,
    generation: u64,
    configured_roots: &[PathBuf],
    workspace_root: &Path,
    settings_env_files: &[String],
) -> Linked {
    // Collect all facts into indexed lookups
    let ctx = LinkContext::from_state(state);

    let mut route_names: HashMap<String, Vec<RouteId>> = HashMap::new();
    let mut staged: Vec<(OrderKey, RouteRecord)> = Vec::new();
    let mut id_counts: HashMap<RouteId, u32> = HashMap::new();
    let mut has_unresolved_routes = false;

    // DashMap iteration order is non-deterministic (hash-dependent); sort by URI so that
    // everything derived from it (RouteId suffixes, ties in the order key) is stable.
    let mut all_facts: Vec<_> = state.file_facts.iter().collect();
    all_facts.sort_by(|a, b| a.key().as_str().cmp(b.key().as_str()));

    for entry in all_facts {
        let facts = entry.value();
        let route_positions = stacked_route_positions(&facts.routes);
        for (route_index, route) in facts.routes.iter().enumerate() {
            let route_pos = route_positions[route_index];
            // A path naming imported constants or settings attributes folds at link time.
            let folded_path;
            let route_path = match (&route.path, facts.route_path_parts.get(&route_index)) {
                (PrefixValue::Unresolved, Some(parts)) => match ctx.fold_parts(parts, &facts.uri) {
                    Some(p) => {
                        folded_path = PrefixValue::Literal(p);
                        &folded_path
                    }
                    None => &route.path,
                },
                _ => &route.path,
            };
            // Follow the include chain — may branch when a router is included in
            // multiple places (xrm.3).
            let resolutions = ctx.resolve_route(
                &facts.uri,
                route.scope.as_deref(),
                &route.object_name,
                route_path,
                route_pos,
            );
            has_unresolved_routes |= resolutions.iter().any(|r| r.blocked);
            let route_name = route
                .route_name
                .clone()
                .unwrap_or_else(|| route.handler_name.clone());
            let decorator_path = match route_path {
                PrefixValue::Literal(p) => p.clone(),
                PrefixValue::Unresolved => String::new(),
            };
            for method in &route.methods {
                // Stacked decorators on one handler share (uri, handler, method): the first
                // keeps the plain id, later ones get a `#n` suffix so records stay distinct.
                let base = RouteId::new(&facts.uri, &route.handler_name, method);
                let seen = id_counts.entry(base.clone()).or_insert(0);
                let id = if *seen == 0 {
                    base
                } else {
                    RouteId(format!("{}#{}", base.0, seen))
                };
                *seen += 1;
                // MOUNT routes only enter route_names when explicitly named — unnamed
                // terminal mounts would otherwise pollute route_names with handler class
                // names like "StaticFiles", triggering false url/unknown-name suppressions.
                let add_to_route_names = *method != Method::Mount || route.route_name.is_some();

                for res in &resolutions {
                    let name = format!("{}{}", res.name_prefix, route_name);
                    // Path params are the ones the handler can bind: those of the path below
                    // the innermost Mount (a mounted app's own routes never see the mount
                    // prefix's params). `resolved_path` keeps the full path.
                    let known_path = res.local_path.as_str();
                    if add_to_route_names {
                        let ids = route_names.entry(name.clone()).or_default();
                        if !ids.contains(&id) {
                            ids.push(id.clone());
                        }
                    }
                    let record = RouteRecord {
                        id: id.clone(),
                        ordinal: 0,
                        name,
                        method: method.clone(),
                        resolved_path: res.path.clone(),
                        decorator_path: decorator_path.clone(),
                        chain: res.chain.clone(),
                        handler: Location {
                            uri: facts.uri.clone(),
                            range: route.handler_range,
                        },
                        path_params: crate::util::extract_path_params(known_path),
                        response_model: route.response_model.clone(),
                        response_model_range: route.response_model_range,
                        return_annotation: route.return_annotation.clone(),
                        dependencies: res
                            .dependencies
                            .iter()
                            .chain(&route.dependencies)
                            .cloned()
                            .collect(),
                        middleware: res.middleware.clone(),
                        path_range: route.path_range,
                        path_quote_width: route.path_quote_width,
                        handler_params: route.handler_params.clone(),
                        handler_param_ranges: route.handler_param_ranges.clone(),
                        param_insert: route.param_insert.clone(),
                        block_range: route.block_range,
                        operation_id: route.operation_id.clone(),
                        operation_id_range: route.operation_id_range,
                        tags: res.tags.iter().chain(&route.tags).cloned().collect(),
                        param_markers: route.param_markers.clone(),
                        root_app: res.root.as_ref().map(|(key, _)| key.clone()),
                        handler_has_splat_args: route.handler_has_splat_args,
                        handler_params_known: route.handler_params_known,
                    };
                    let key: OrderKey = (
                        res.root.is_none(),
                        res.root.clone(),
                        res.order.clone(),
                        facts.uri.as_str().to_owned(),
                    );
                    staged.push((key, record));
                }
            }
        }
    }

    // Ordinals follow include order (REQ-DIAG-05), not file-name order.
    staged.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.id.cmp(&b.1.id)));
    let mut route_index: HashMap<RouteId, Vec<RouteRecord>> = HashMap::new();
    for (ordinal, (_, mut record)) in staged.into_iter().enumerate() {
        record.ordinal = ordinal as u32;
        route_index
            .entry(record.id.clone())
            .or_default()
            .push(record);
    }

    // Sort route_names vecs so lookup order is deterministic (RouteId Ord = lexicographic on URI)
    for ids in route_names.values_mut() {
        ids.sort_unstable();
    }

    let env_index = build_env_index(state);
    let env_file_keys = build_env_file_keys(state, settings_env_files);
    let middleware_classes = build_middleware_classes(state);
    let dep_graph = build_dep_graph(state);
    let dep_cycle_map = build_cycle_map(&dep_graph);
    let path_trie = build_path_trie(&route_index);
    let (test_refs, ambiguous_client_calls) = build_test_refs(state, &path_trie, &route_index);

    // Inverted index: call-site location → RouteIds (O(1) goto lookup)
    let mut call_site_index: HashMap<(Uri, Range), Vec<RouteId>> = HashMap::new();
    for (route_id, sites) in &test_refs {
        for site in sites {
            call_site_index
                .entry((site.location.uri.clone(), site.location.range))
                .or_default()
                .push(route_id.clone());
        }
    }

    let model_index = build_model_index(state);
    let mut scans = TemplateScans::default();
    let template_roots = effective_template_roots(state, workspace_root, configured_roots);
    let template_index = scans.index(&template_roots);
    let template_envs = build_template_envs(state, workspace_root, configured_roots, &mut scans);
    let (proven_dep_names, dep_params) = build_dep_caches(state);
    let (sig_deps_map, dep_type_aliases, plain_typed_params) = build_param_check_caches(state);

    Linked {
        generation,
        route_index,
        route_names,
        path_trie,
        dep_graph,
        dep_cycle_map,
        template_index,
        template_envs,
        template_roots,
        model_index,
        env_index,
        env_file_keys,
        middleware_classes,
        test_refs,
        call_site_index,
        ambiguous_client_calls,
        proven_dep_names,
        dep_params,
        sig_deps_map,
        dep_type_aliases,
        plain_typed_params,
        included_routers: ctx.included.clone(),
        has_unresolved_include: ctx.has_unresolved_include,
        unresolved_include_names: ctx.unresolved_include_names.clone(),
        unresolvable_mounts: ctx.unresolvable_mounts,
        has_unresolved_routes,
        has_dynamic_include: ctx.has_dynamic_include,
        promoted_decls: ctx.promoted.clone(),
        link_ctx: Some(Arc::new(ctx)),
    }
}

/// Resolve one loader directory to an absolute path. `None` when it is computed at
/// runtime, or when it escapes the workspace (absolute outside it, `..` out of it, `/`,
/// `$HOME`): such roots are never scanned.
fn resolve_template_dir(
    dir: &TemplateDir,
    workspace_root: &Path,
    file_dir: Option<&Path>,
) -> Option<PathBuf> {
    let path = match dir {
        TemplateDir::Literal(s) => normalize_path(&workspace_root.join(s)),
        TemplateDir::FileRelative(s) => normalize_path(&file_dir?.join(s)),
        TemplateDir::Unresolved => return None,
    };
    is_safe_template_root(&path, workspace_root).then_some(path)
}

fn is_safe_template_root(root: &Path, workspace_root: &Path) -> bool {
    if workspace_root.as_os_str().is_empty() || root.parent().is_none() {
        return false;
    }
    let ws = normalize_path(workspace_root);
    if !root.starts_with(&ws) {
        tracing::warn!(
            "template root outside the workspace ignored: {}",
            root.display()
        );
        return false;
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
        && (root == home || normalize_path(&home) == root)
    {
        tracing::warn!("template root is $HOME, ignored");
        return false;
    }
    // A symlink inside the workspace must not lead out of it.
    if let (Ok(real), Ok(real_ws)) = (root.canonicalize(), ws.canonicalize())
        && !real.starts_with(&real_ws)
    {
        tracing::warn!(
            "template root resolves outside the workspace, ignored: {}",
            root.display()
        );
        return false;
    }
    true
}

/// Template roots in loader precedence: statically resolved loader directories found in
/// code (literals against the workspace root, file-relative ones against the declaring
/// file's directory) first — they are what the app really loads — then the
/// configured/auto-detected roots. Duplicates keep their first position. Code-derived
/// roots that leave the workspace are dropped.
fn effective_template_roots(
    state: &WorkspaceState,
    workspace_root: &Path,
    configured: &[PathBuf],
) -> Vec<PathBuf> {
    let mut per_file: Vec<(String, Vec<PathBuf>)> = state
        .file_facts
        .iter()
        .filter(|e| !e.value().template_envs.is_empty())
        .map(|e| {
            let file_dir =
                crate::uri::uri_to_path(e.key()).and_then(|p| p.parent().map(Path::to_path_buf));
            let dirs = e
                .value()
                .template_envs
                .iter()
                .flat_map(|env| env.dir_exprs.iter())
                .filter_map(|d| resolve_template_dir(d, workspace_root, file_dir.as_deref()))
                .collect();
            (e.key().as_str().to_owned(), dirs)
        })
        .collect();
    per_file.sort_by(|a, b| a.0.cmp(&b.0));

    let mut roots: Vec<PathBuf> = Vec::new();
    for dir in per_file
        .into_iter()
        .flat_map(|(_, dirs)| dirs)
        .chain(configured.iter().cloned())
    {
        if !roots.contains(&dir) {
            roots.push(dir);
        }
    }
    roots
}

/// One index per `(file, env variable)`: that env's own safe directories, then the
/// configured roots.
fn build_template_envs(
    state: &WorkspaceState,
    workspace_root: &Path,
    configured: &[PathBuf],
    scans: &mut TemplateScans,
) -> HashMap<(Uri, String), crate::state::TemplateEnvIndex> {
    let mut out = HashMap::new();
    for entry in state.file_facts.iter() {
        let facts = entry.value();
        if facts.template_envs.is_empty() {
            continue;
        }
        let file_dir =
            crate::uri::uri_to_path(entry.key()).and_then(|p| p.parent().map(Path::to_path_buf));
        let mut by_var: HashMap<&str, Vec<&crate::state::TemplateEnvDecl>> = HashMap::new();
        for env in &facts.template_envs {
            by_var.entry(env.var_name.as_str()).or_default().push(env);
        }
        for (var, decls) in by_var {
            let mut roots: Vec<PathBuf> = Vec::new();
            let mut resolved = true;
            for decl in decls {
                resolved &= decl.dirs_resolved();
                for d in &decl.dir_exprs {
                    match resolve_template_dir(d, workspace_root, file_dir.as_deref()) {
                        Some(p) => {
                            if !roots.contains(&p) {
                                roots.push(p);
                            }
                        }
                        None => resolved = false,
                    }
                }
            }
            for p in configured {
                if !roots.contains(p) {
                    roots.push(p.clone());
                }
            }
            let index = if resolved {
                scans.index(&roots)
            } else {
                HashMap::new()
            };
            out.insert(
                (entry.key().clone(), var.to_owned()),
                crate::state::TemplateEnvIndex {
                    roots,
                    resolved,
                    index,
                },
            );
        }
    }
    out
}

/// Lexically fold `.` and `..` components (no filesystem access).
fn normalize_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Workspace-wide lookups for `route/param-missing-arg`. Aggregated once per link so
/// diagnostics don't rescan every file's facts for every file they compute.
#[allow(clippy::type_complexity)]
pub(crate) fn build_param_check_caches(
    state: &WorkspaceState,
) -> (
    HashMap<String, Vec<String>>,
    HashMap<String, String>,
    HashMap<String, Vec<String>>,
) {
    let mut sig_deps: HashMap<String, Vec<String>> = HashMap::new();
    let mut aliases: HashMap<String, String> = HashMap::new();
    let mut plain_typed: HashMap<String, Vec<String>> = HashMap::new();
    let mut all_facts: Vec<_> = state.file_facts.iter().collect();
    all_facts.sort_by(|a, b| a.key().as_str().cmp(b.key().as_str()));
    for entry in all_facts {
        let facts = entry.value();
        for ap in &facts.annotated_params {
            if let Some(dep) = crate::features::diagnostics::annotated_dep_name(ap) {
                sig_deps
                    .entry(ap.containing_func.clone())
                    .or_default()
                    .push(dep);
            }
        }
        for (alias, dep_fn) in &facts.dep_type_aliases {
            aliases.insert(alias.clone(), dep_fn.clone());
        }
        for ptp in &facts.plain_typed_params {
            plain_typed
                .entry(ptp.containing_func.clone())
                .or_default()
                .push(ptp.type_name.clone());
        }
    }
    (sig_deps, aliases, plain_typed)
}

/// Python function name of the handler behind `record`, from its `RouteId`
/// (`"{uri}:{handler}:{METHOD}"`, optionally suffixed `#n`). `sig_deps_map` and
/// `plain_typed_params` are keyed by it, not by the (possibly `name=`-overridden) route name.
pub(crate) fn handler_func_name(record: &RouteRecord) -> &str {
    let id = record.id.0.as_str();
    match id.strip_prefix(record.handler.uri.as_str()) {
        Some(rest) => {
            let rest = rest.trim_start_matches(':');
            rest.rfind(':').map_or(rest, |i| &rest[..i])
        }
        None => &record.name,
    }
}

/// Names a handler already binds, i.e. path parameters that must NOT be reported as
/// missing by `route/param-missing-arg` and for which "Add parameter" must not be offered:
/// the handler's own parameters plus every parameter of the dependencies it reaches —
/// route/router/app-level `dependencies=`, signature `Depends(...)` (nested dependencies
/// followed through `sig_deps_map`), and plain-typed parameters whose type is a dep type
/// alias. Returns `None` when the handler takes `*args`/`**kwargs`: anything may be bound.
pub(crate) fn bound_params(
    linked: &Linked,
    record: &RouteRecord,
) -> Option<std::collections::HashSet<String>> {
    if record.handler_has_splat_args {
        return None;
    }
    let mut bound: std::collections::HashSet<String> =
        record.handler_params.iter().cloned().collect();
    let func = handler_func_name(record);

    let mut queue: std::collections::VecDeque<String> =
        record.dependencies.iter().cloned().collect();
    if let Some(sig_deps) = linked.sig_deps_map.get(func) {
        queue.extend(sig_deps.iter().cloned());
    }
    // `project: CurrentProject` where `CurrentProject = Annotated[T, Depends(fetch_project)]`
    if let Some(plain_types) = linked.plain_typed_params.get(func) {
        queue.extend(
            plain_types
                .iter()
                .filter_map(|t| linked.dep_type_aliases.get(t).cloned()),
        );
    }
    let mut visited: std::collections::HashSet<String> = std::collections::HashSet::new();
    while let Some(dep) = queue.pop_front() {
        if !visited.insert(dep.clone()) {
            continue;
        }
        if let Some(params) = linked.dep_params.get(&dep) {
            bound.extend(params.iter().cloned());
        }
        if let Some(nested) = linked.sig_deps_map.get(&dep) {
            queue.extend(nested.iter().cloned());
        }
    }
    Some(bound)
}

/// Build a set of env keys from files whose basename is in `settings_env_files`.
fn build_env_file_keys(
    state: &WorkspaceState,
    settings_env_files: &[String],
) -> std::collections::HashSet<String> {
    let mut keys = std::collections::HashSet::new();
    for entry in state.env_file_entries.iter() {
        let uri = entry.key();
        let filename = uri.as_str().rsplit('/').next().unwrap_or("");
        if settings_env_files.iter().any(|f| {
            std::path::Path::new(f)
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n == filename)
                .unwrap_or(false)
        }) {
            for dotenv_entry in entry.value().iter() {
                keys.insert(dotenv_entry.key.clone());
            }
        }
    }
    keys
}

fn build_dep_caches(
    state: &WorkspaceState,
) -> (
    std::collections::HashSet<String>,
    HashMap<String, Vec<String>>,
) {
    let mut proven = std::collections::HashSet::new();
    let mut dep_params: HashMap<String, Vec<String>> = HashMap::new();
    // Sorted so the first definition of a name is the same on every relink.
    let mut all_facts: Vec<_> = state.file_facts.iter().collect();
    all_facts.sort_by(|a, b| a.key().as_str().cmp(b.key().as_str()));
    for entry in all_facts {
        let facts = entry.value();
        for def in &facts.dep_defs {
            if def.has_yield {
                proven.insert(def.name.clone());
            }
            dep_params
                .entry(def.name.clone())
                .or_insert_with(|| def.param_names.clone());
        }
        for dep_ref in &facts.dep_refs {
            if !dep_ref.is_called && !dep_ref.name.is_empty() {
                proven.insert(dep_ref.name.clone());
            }
        }
        // Deps referenced only inside a type alias (e.g. `Alias = Annotated[T, Depends(fn)]`)
        // have no dep_refs, but are genuine deps — mark them proven via the alias map.
        for fn_name in facts.dep_type_aliases.values() {
            if !fn_name.is_empty() {
                proven.insert(fn_name.clone());
            }
        }
    }
    (proven, dep_params)
}

/// A class considered for the model index: direct pydantic subclasses start as models,
/// derived classes become models once a base resolves to a model (fixpoint).
struct ClassNode {
    file: usize,
    name: String,
    range: Range,
    /// Simple base names; empty for direct models.
    bases: Vec<String>,
    is_model: bool,
    is_settings: bool,
}

/// Import context of one file, cloned only for files that declare derived classes.
struct ClassFile {
    uri: Uri,
    imported_from: HashMap<String, String>,
    aliases: HashMap<String, String>,
}

/// Does some base of `classes[idx]` name a model? `Some(is_settings)` when it does.
/// Resolution prefers a same-file class, then classes in the imported-from module, then any
/// class with that name (ambiguous names count as a model if ANY candidate is one).
fn derived_model_status(
    classes: &[ClassNode],
    files: &[ClassFile],
    by_name: &HashMap<String, Vec<usize>>,
    idx: usize,
) -> Option<bool> {
    let cls = &classes[idx];
    let file = &files[cls.file];
    let mut found = false;
    let mut settings = false;
    for base in &cls.bases {
        let original = file.aliases.get(base).unwrap_or(base);
        let Some(cands) = by_name.get(original) else {
            continue;
        };
        let same_file: Vec<usize> = cands
            .iter()
            .copied()
            .filter(|&c| c != idx && classes[c].file == cls.file)
            .collect();
        let pool: Vec<usize> = if !same_file.is_empty() {
            same_file
        } else {
            let others: Vec<usize> = cands.iter().copied().filter(|&c| c != idx).collect();
            let by_module: Vec<usize> = match file.imported_from.get(base) {
                Some(module) => others
                    .iter()
                    .copied()
                    .filter(|&c| {
                        module_matches_file(module, &file.uri, &files[classes[c].file].uri)
                    })
                    .collect(),
                None => Vec::new(),
            };
            if by_module.is_empty() {
                others
            } else {
                by_module
            }
        };
        for c in pool {
            if classes[c].is_model {
                found = true;
                settings |= classes[c].is_settings;
            }
        }
    }
    found.then_some(settings)
}

fn build_model_index(state: &WorkspaceState) -> HashMap<String, Vec<crate::state::ModelRecord>> {
    let mut files: Vec<ClassFile> = Vec::new();
    let mut classes: Vec<ClassNode> = Vec::new();
    for entry in state.file_facts.iter() {
        let facts = entry.value();
        if facts.models.is_empty() && facts.derived_classes.is_empty() {
            continue;
        }
        let file = files.len();
        let has_derived = !facts.derived_classes.is_empty();
        files.push(ClassFile {
            uri: facts.uri.clone(),
            imported_from: if has_derived {
                facts.imported_from.clone()
            } else {
                HashMap::new()
            },
            aliases: if has_derived {
                facts.import_alias_originals.clone()
            } else {
                HashMap::new()
            },
        });
        for m in &facts.models {
            classes.push(ClassNode {
                file,
                name: m.name.clone(),
                range: m.range,
                bases: Vec::new(),
                is_model: true,
                is_settings: m.is_settings,
            });
        }
        for d in &facts.derived_classes {
            classes.push(ClassNode {
                file,
                name: d.name.clone(),
                range: d.range,
                bases: d.bases.clone(),
                is_model: false,
                is_settings: false,
            });
        }
    }

    let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, c) in classes.iter().enumerate() {
        by_name.entry(c.name.clone()).or_default().push(i);
    }

    // Fixpoint: each pass can only promote classes, so it ends after at most
    // `classes.len()` passes; inheritance cycles never gain a model base and stay out.
    loop {
        let mut changed = false;
        for i in 0..classes.len() {
            if classes[i].is_model {
                continue;
            }
            if let Some(settings) = derived_model_status(&classes, &files, &by_name, i) {
                classes[i].is_model = true;
                classes[i].is_settings = settings;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    let mut index: HashMap<String, Vec<crate::state::ModelRecord>> = HashMap::new();
    for c in classes.into_iter().filter(|c| c.is_model) {
        index
            .entry(c.name.clone())
            .or_default()
            .push(crate::state::ModelRecord {
                name: c.name,
                location: crate::state::Location {
                    uri: files[c.file].uri.clone(),
                    range: c.range,
                },
                is_settings: c.is_settings,
            });
    }
    index
}

/// Most files indexed under one template root; larger trees are truncated with a warning.
const MAX_TEMPLATE_FILES_PER_ROOT: usize = 20_000;

/// Root scans shared between the global index and the per-env indexes of one link.
#[derive(Default)]
struct TemplateScans {
    cache: HashMap<PathBuf, Vec<(String, Uri)>>,
}

impl TemplateScans {
    fn scan(&mut self, root: &Path) -> &[(String, Uri)] {
        self.cache
            .entry(root.to_path_buf())
            .or_insert_with(|| scan_template_root(root))
    }

    /// Root-relative path (with `/` separators) → file URI. Higher-precedence roots come
    /// first; first entry wins on path collision (Jinja2 first-match loader semantics,
    /// REQ-TPL-02).
    fn index(&mut self, roots: &[PathBuf]) -> HashMap<String, Uri> {
        let mut index: HashMap<String, Uri> = HashMap::new();
        for root in roots {
            for (rel, uri) in self.scan(root) {
                index.entry(rel.clone()).or_insert_with(|| uri.clone());
            }
        }
        index
    }
}

fn scan_template_root(root: &Path) -> Vec<(String, Uri)> {
    let mut files = Vec::new();
    if !root.is_dir() {
        return files;
    }
    for entry in walkdir::WalkDir::new(root)
        .follow_links(true)
        .into_iter()
        .filter_map(|e| match e {
            Ok(e) => Some(e),
            Err(err) => {
                tracing::warn!("template root scan error: {err}");
                None
            }
        })
        .filter(|e| e.file_type().is_file())
    {
        if files.len() >= MAX_TEMPLATE_FILES_PER_ROOT {
            tracing::warn!(
                "template root {} has more than {MAX_TEMPLATE_FILES_PER_ROOT} files; indexing truncated",
                root.display()
            );
            break;
        }
        if let Ok(rel) = entry.path().strip_prefix(root)
            && let Some(uri) = crate::uri::path_to_uri(entry.path())
        {
            files.push((rel.to_string_lossy().replace('\\', "/"), uri));
        }
    }
    files
}

// ── Link context: cross-file indexes ─────────────────────────────────────────

/// Per-file facts the include binder needs besides declarations and imports.
#[derive(Default)]
struct FileExtras {
    class_bases: HashMap<Uri, HashMap<String, Vec<String>>>,
    consts: HashMap<Uri, HashMap<String, String>>,
    /// file → module-level `name = Class(...)` bindings (name → class name)
    instances: HashMap<Uri, HashMap<String, String>>,
    /// class name → every definition's string class attributes and bases
    class_attrs: HashMap<String, Vec<(Uri, ClassStrAttrs)>>,
    /// file → imports made inside function/class bodies, by enclosing scope
    scoped: HashMap<Uri, HashMap<String, ScopedImports>>,
    /// file → function scope → its parameter names
    scope_params: HashMap<Uri, HashMap<String, HashSet<String>>>,
    /// file → every name its module-level imports bind (`import a.b` binds `a`)
    import_names: HashMap<Uri, HashSet<String>>,
    /// file → module-level factory functions that build an app (`true`) or a router
    ctor_defs: HashMap<Uri, HashMap<String, bool>>,
    /// file → scope names that are class bodies at module level
    class_scopes: HashMap<Uri, HashSet<String>>,
    /// assignments whose callee is an imported class/factory, to be confirmed
    pending: Vec<(PendingDecl, Uri)>,
}

/// Identity of a declared app or router: `(declaring file, variable name, enclosing
/// function)`. Two apps called `app` in different files — or in different test functions of
/// one file — are different objects and never cross-link (REQ-ROUTE-12).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ObjKey {
    uri: Uri,
    name: String,
    scope: Option<String>,
}

impl ObjKey {
    /// `"{uri}#{name}"` (`@{scope}` appended for function-local objects): the
    /// `RouteRecord::root_app` key.
    fn app_key(&self) -> String {
        match &self.scope {
            None => format!("{}#{}", self.uri.as_str(), self.name),
            Some(s) => format!("{}#{}@{s}", self.uri.as_str(), self.name),
        }
    }
}

struct DeclRef<'a> {
    uri: &'a Uri,
    name: &'a str,
    scope: Option<&'a str>,
    range: Range,
}

impl DeclRef<'_> {
    fn key(&self) -> ObjKey {
        ObjKey {
            uri: self.uri.clone(),
            name: self.name.to_owned(),
            scope: self.scope.map(str::to_owned),
        }
    }
}

enum Decl<'a> {
    App(&'a AppDecl),
    Router(&'a RouterDecl),
}

/// Where an include target expression comes from.
enum IncludeBinding {
    /// The import chain proves the declaring `(file, symbol)` pairs.
    Declared(Vec<(Uri, String)>),
    /// A bare name with no import: the declaration in the including file, or — when the file
    /// has `import *` — any other.
    Local(String),
    /// The chain cannot be followed (star import, too deep): any declaration of the name.
    Anywhere(String),
    /// Not a workspace declaration: library import, loop variable, parameter, dynamic value.
    Unbindable,
}

/// Where `from <module> import <symbol>` ends up.
enum Origin {
    /// Declared in these `(file, declared name)` pairs (the name differs from `symbol` when
    /// a package re-exports it under another name).
    Decl(Vec<(Uri, String)>),
    /// Not provable: the chain goes through a star import or is too deep.
    Unknown,
    /// No workspace file provides it (library module, unknown module).
    Missing,
}

/// One way a route is reachable from an app (or not), produced by [`LinkContext::resolve_route`].
struct Resolution {
    path: ResolvedPath,
    /// The part of the path below the innermost Mount (the whole path without mounts):
    /// what the handler's own parameters can bind.
    local_path: String,
    /// Unresolved although an app (or an undeclared receiver) is involved: an include or
    /// prefix on the way is unknown. False for plain orphan routers.
    blocked: bool,
    /// Hops outermost-first (root app first); for unresolved paths only the known suffix.
    chain: Vec<ChainLink>,
    /// `(root app key, declaration position)`; `None` when no app reaches the route.
    root: Option<(String, Pos)>,
    /// `"{mount}:"` per named Mount on the way, outermost first (REQ-ROUTE-10).
    name_prefix: String,
    tags: Vec<String>,
    dependencies: Vec<String>,
    middleware: Vec<String>,
    /// Source positions of the route and the include calls above it, outermost first.
    order: Vec<Pos>,
}

/// State accumulated while climbing from a route's object to the app that serves it.
/// Vectors are innermost-first and reversed by [`Climb::finish`].
#[derive(Clone, Default)]
struct Climb {
    segments: Vec<String>,
    chain: Vec<ChainLink>,
    names: Vec<String>,
    tags: Vec<Vec<String>>,
    deps: Vec<Vec<String>>,
    mw: Vec<Vec<String>>,
    order: Vec<Pos>,
    /// Set after crossing a Starlette `mount`: the parent's tags/dependencies do not apply to
    /// the mounted app's routes.
    frozen: bool,
    /// `segments.len()` when the innermost Mount was crossed; the segments before it are
    /// the path inside the mounted app.
    mount_cut: Option<usize>,
    /// The climb ended on something unknown, not on an orphan router.
    blocked: bool,
}

impl Climb {
    fn finish(mut self, root: Option<(String, Pos)>) -> Resolution {
        self.segments.reverse();
        self.chain.reverse();
        self.names.reverse();
        self.order.reverse();
        self.tags.reverse();
        self.deps.reverse();
        self.mw.reverse();
        let total = self.segments.len();
        let inner = self.mount_cut.map_or(total, |c| c.min(total));
        let local_path = join_path_segments(&self.segments[total - inner..]);
        Resolution {
            path: if root.is_some() {
                ResolvedPath::Resolved(join_path_segments(&self.segments))
            } else {
                ResolvedPath::Unresolved
            },
            local_path,
            blocked: self.blocked,
            chain: self.chain,
            root,
            name_prefix: self.names.iter().map(|n| format!("{n}:")).collect(),
            tags: self.tags.concat(),
            dependencies: self.deps.concat(),
            middleware: self.mw.concat(),
            order: self.order,
        }
    }

    fn unresolved(self) -> Resolution {
        self.finish(None)
    }

    /// Unresolved because the include/prefix/receiver on the way is unknown.
    fn stuck(mut self) -> Resolution {
        self.blocked = true;
        self.finish(None)
    }
}

pub struct LinkContext {
    /// router variable name → all declarations with that name
    routers: HashMap<String, Vec<(RouterDecl, Uri)>>,
    /// app variable name (FastAPI / Starlette instance) → all declarations with that name
    apps: HashMap<String, Vec<(AppDecl, Uri)>>,
    /// every `include_router` / `mount` call, in (file, source) order
    includes: Vec<(IncludeCall, Uri)>,
    /// file → (imported symbol → dotted source module), from `from X import Y [as Z]`.
    /// Lets include resolution tell apart same-named routers declared in different files.
    imports: HashMap<Uri, HashMap<String, String>>,
    /// file → (alias → original symbol) for `from X import Y as Z`.
    aliases: HashMap<Uri, HashMap<String, String>>,
    /// file → function/class scope → imports made there. Looked up before `imports`, so a
    /// lazy import is visible only inside the function that makes it.
    scoped_imports: HashMap<Uri, HashMap<String, ScopedImports>>,
    /// file → function scope → its parameter names (they shadow module-level imports)
    scope_params: HashMap<Uri, HashMap<String, HashSet<String>>>,
    /// file → names bound by module-level imports, `import a.b` included
    import_names: HashMap<Uri, HashSet<String>>,
    /// file → module-level factory functions that build an app (`true`) or a router
    ctor_defs: HashMap<Uri, HashMap<String, bool>>,
    /// file → scope names that are class bodies at module level
    class_scopes: HashMap<Uri, HashSet<String>>,
    /// files with `from X import *`: names they use may come from anywhere.
    star_imports: HashSet<Uri>,
    /// workspace file → directory and module path components (computed once)
    mods: HashMap<Uri, ModInfo>,
    /// last module component → workspace files with it (sorted by URI)
    files_by_last: HashMap<String, Vec<Uri>>,
    // ── derived by `index` ──
    /// object → indexes (into `includes`) of the include/mount calls that attach it
    binds: HashMap<ObjKey, Vec<usize>>,
    /// include index → the object the call is made on (`app` in `app.include_router(...)`)
    receivers: Vec<Option<ObjKey>>,
    /// object → its middleware registrations in source order
    middlewares: HashMap<ObjKey, Vec<MiddlewareCall>>,
    included: HashSet<(Uri, String)>,
    has_unresolved_include: bool,
    /// Some include/mount target names no identifiable candidate (REQ-DIAG-08).
    has_dynamic_include: bool,
    /// declarations confirmed from `pending_decls`, by file
    promoted: HashMap<Uri, crate::state::PromotedDecls>,
    unresolvable_mounts: bool,
    /// Last segment of every include target that bound to nothing.
    unresolved_include_names: HashSet<String>,
    /// file → class name → base class names (as written, last dotted segment)
    class_bases: HashMap<Uri, HashMap<String, Vec<String>>>,
    /// file → module-level string constants
    consts: HashMap<Uri, HashMap<String, String>>,
    /// file → module-level instance bindings (name → class name)
    instances: HashMap<Uri, HashMap<String, String>>,
    /// class name → every definition's class-level string defaults and bases
    class_attrs: HashMap<String, Vec<(Uri, ClassStrAttrs)>>,
}

/// Dotted module of `recv` (`books` / `a.b.c`): `from pkg import books` makes `books.router`
/// live in `pkg.books`; with a plain `import a.b.c` nothing is recorded and `a.b.c` itself is
/// the module. Aliased modules (`from pkg import routes as r`) map back to `routes`.
fn dotted_module(
    imports: &HashMap<String, String>,
    aliases: &HashMap<String, String>,
    recv: &str,
) -> String {
    let first = recv.split('.').next().unwrap_or("");
    let original = aliases.get(first).map(String::as_str).unwrap_or(first);
    let recv = format!("{original}{}", &recv[first.len()..]);
    match imports.get(first) {
        Some(base) if base.ends_with('.') => format!("{base}{recv}"),
        Some(base) => format!("{base}.{recv}"),
        None => recv,
    }
}

impl LinkContext {
    fn from_state(state: &WorkspaceState) -> Self {
        let mut imports: HashMap<Uri, HashMap<String, String>> = HashMap::new();
        let mut aliases: HashMap<Uri, HashMap<String, String>> = HashMap::new();
        let mut star_imports = HashSet::new();
        let mut routers = Vec::new();
        let mut apps = Vec::new();
        let mut includes = Vec::new();
        let mut mws = Vec::new();
        let mut class_bases: HashMap<Uri, HashMap<String, Vec<String>>> = HashMap::new();
        let mut consts: HashMap<Uri, HashMap<String, String>> = HashMap::new();
        let mut instances: HashMap<Uri, HashMap<String, String>> = HashMap::new();
        let mut class_attrs: HashMap<String, Vec<(Uri, ClassStrAttrs)>> = HashMap::new();
        let mut scoped: HashMap<Uri, HashMap<String, ScopedImports>> = HashMap::new();
        let mut scope_params: HashMap<Uri, HashMap<String, HashSet<String>>> = HashMap::new();
        let mut import_names: HashMap<Uri, HashSet<String>> = HashMap::new();
        let mut ctor_defs: HashMap<Uri, HashMap<String, bool>> = HashMap::new();
        let mut pending: Vec<(PendingDecl, Uri)> = Vec::new();
        let mut class_scopes: HashMap<Uri, HashSet<String>> = HashMap::new();

        for entry in state.file_facts.iter() {
            let facts: &FileFacts = entry.value();
            let uri = entry.key();

            if !facts.scope_params.is_empty() {
                scope_params.insert(uri.clone(), facts.scope_params.clone());
            }
            if !facts.scoped_imports.is_empty() {
                scoped.insert(uri.clone(), facts.scoped_imports.clone());
            }
            if !facts.imported_names.is_empty() {
                import_names.insert(uri.clone(), facts.imported_names.iter().cloned().collect());
            }
            if !facts.class_scopes.is_empty() {
                class_scopes.insert(uri.clone(), facts.class_scopes.clone());
            }
            if !facts.ctor_defs.is_empty() {
                ctor_defs.insert(uri.clone(), facts.ctor_defs.clone());
            }
            pending.extend(facts.pending_decls.iter().map(|p| (p.clone(), uri.clone())));

            if !facts.imported_from.is_empty() {
                imports.insert(uri.clone(), facts.imported_from.clone());
            }
            if !facts.import_alias_originals.is_empty() {
                aliases.insert(uri.clone(), facts.import_alias_originals.clone());
            }
            if facts.imported_names.iter().any(|n| n == "*") {
                star_imports.insert(uri.clone());
            }
            if !facts.derived_classes.is_empty() {
                class_bases.insert(
                    uri.clone(),
                    facts
                        .derived_classes
                        .iter()
                        .map(|c| (c.name.clone(), c.bases.clone()))
                        .collect(),
                );
            }
            if !facts.module_consts.is_empty() {
                consts.insert(uri.clone(), facts.module_consts.clone());
            }
            if !facts.module_instances.is_empty() {
                instances.insert(uri.clone(), facts.module_instances.clone());
            }
            for (name, attrs) in &facts.class_str_attrs {
                class_attrs
                    .entry(name.clone())
                    .or_default()
                    .push((uri.clone(), attrs.clone()));
            }
            routers.extend(facts.routers.iter().map(|r| (r.clone(), uri.clone())));
            apps.extend(facts.apps.iter().map(|a| (a.clone(), uri.clone())));
            includes.extend(facts.includes.iter().map(|i| (i.clone(), uri.clone())));
            for (idx, route) in facts.routes.iter().enumerate() {
                if route.methods.contains(&Method::Mount)
                    && let Some(callee) = &route.mount_callee
                {
                    includes.push((
                        IncludeCall {
                            target: format!("{callee}()"),
                            prefix: route.path.clone(),
                            prefix_parts: facts.route_path_parts.get(&idx).cloned(),
                            app_name: route.object_name.clone(),
                            is_mount: true,
                            mount_name: route.route_name.clone(),
                            scope: route.scope.clone(),
                            from_factory_call: true,
                            range: route.block_range,
                            ..Default::default()
                        },
                        uri.clone(),
                    ));
                }
            }
            mws.extend(facts.middlewares.iter().map(|m| (m.clone(), uri.clone())));
        }
        let files: Vec<Uri> = state.file_facts.iter().map(|e| e.key().clone()).collect();
        Self::new(
            routers,
            apps,
            includes,
            mws,
            imports,
            aliases,
            star_imports,
            files,
            FileExtras {
                class_bases,
                consts,
                instances,
                class_attrs,
                scoped,
                scope_params,
                import_names,
                ctor_defs,
                class_scopes,
                pending,
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new(
        routers: Vec<(RouterDecl, Uri)>,
        apps: Vec<(AppDecl, Uri)>,
        mut includes: Vec<(IncludeCall, Uri)>,
        mws: Vec<(MiddlewareCall, Uri)>,
        imports: HashMap<Uri, HashMap<String, String>>,
        aliases: HashMap<Uri, HashMap<String, String>>,
        star_imports: HashSet<Uri>,
        files: Vec<Uri>,
        extras: FileExtras,
    ) -> Self {
        // DashMap iteration order is per-process random; lookups that pick "the"
        // declaration or walk include sites must not depend on it.
        let mut routers_by_name: HashMap<String, Vec<(RouterDecl, Uri)>> = HashMap::new();
        for (r, u) in routers {
            routers_by_name
                .entry(r.name.clone())
                .or_default()
                .push((r, u));
        }
        for decls in routers_by_name.values_mut() {
            decls.sort_by(|a, b| {
                (a.1.as_str(), pos(a.0.range.start)).cmp(&(b.1.as_str(), pos(b.0.range.start)))
            });
        }
        let mut apps_by_name: HashMap<String, Vec<(AppDecl, Uri)>> = HashMap::new();
        for (a, u) in apps {
            apps_by_name.entry(a.name.clone()).or_default().push((a, u));
        }
        for decls in apps_by_name.values_mut() {
            decls.sort_by(|a, b| {
                (a.1.as_str(), pos(a.0.range.start)).cmp(&(b.1.as_str(), pos(b.0.range.start)))
            });
        }
        includes.sort_by(|a, b| {
            (a.1.as_str(), pos(a.0.range.start)).cmp(&(b.1.as_str(), pos(b.0.range.start)))
        });

        // Every workspace file we know of: scanned files plus anything the facts mention.
        let mut file_set: HashSet<Uri> = files.into_iter().collect();
        file_set.extend(routers_by_name.values().flatten().map(|(_, u)| u.clone()));
        file_set.extend(apps_by_name.values().flatten().map(|(_, u)| u.clone()));
        file_set.extend(includes.iter().map(|(_, u)| u.clone()));
        file_set.extend(imports.keys().cloned());
        file_set.extend(star_imports.iter().cloned());
        let mut file_list: Vec<Uri> = file_set.into_iter().collect();
        file_list.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        let mut mods: HashMap<Uri, ModInfo> = HashMap::new();
        let mut files_by_last: HashMap<String, Vec<Uri>> = HashMap::new();
        for u in file_list {
            let info = mod_info(u.path().as_str());
            if let Some(last) = info.comps.last() {
                files_by_last
                    .entry(last.clone())
                    .or_default()
                    .push(u.clone());
            }
            mods.insert(u, info);
        }

        let mut ctx = Self {
            routers: routers_by_name,
            apps: apps_by_name,
            includes,
            imports,
            aliases,
            scoped_imports: extras.scoped,
            scope_params: extras.scope_params,
            import_names: extras.import_names,
            ctor_defs: extras.ctor_defs,
            class_scopes: extras.class_scopes,
            star_imports,
            mods,
            files_by_last,
            binds: HashMap::new(),
            receivers: Vec::new(),
            middlewares: HashMap::new(),
            included: HashSet::new(),
            has_unresolved_include: false,
            has_dynamic_include: false,
            promoted: HashMap::new(),
            unresolvable_mounts: false,
            unresolved_include_names: HashSet::new(),
            class_bases: extras.class_bases,
            consts: extras.consts,
            instances: extras.instances,
            class_attrs: extras.class_attrs,
        };
        ctx.promote_pending(extras.pending);
        ctx.index(mws);
        ctx
    }

    /// Turn the assignments whose callee is an imported class/factory into declarations when
    /// the import reaches a workspace class deriving from `FastAPI`/`APIRouter`/`Starlette`
    /// or a factory that builds one. Anything else (`from litellm import Router`) is no
    /// declaration. A factory's arguments are its own, so its router has an unknown prefix;
    /// so does a class instantiated without `prefix=` (its default is not tracked).
    fn promote_pending(&mut self, pending: Vec<(PendingDecl, Uri)>) {
        let mut touched_routers: HashSet<String> = HashSet::new();
        let mut touched_apps: HashSet<String> = HashSet::new();
        for (p, uri) in pending {
            let Some((is_app, direct)) = self.pending_kind(&p, &uri) else {
                continue;
            };
            if is_app {
                let mut app = p.app;
                if !direct {
                    app.dependencies.clear();
                    app.tags.clear();
                }
                touched_apps.insert(app.name.clone());
                self.promoted
                    .entry(uri.clone())
                    .or_default()
                    .apps
                    .push(app.clone());
                self.apps
                    .entry(app.name.clone())
                    .or_default()
                    .push((app, uri));
            } else {
                let mut router = p.router;
                if !direct {
                    router.dependencies.clear();
                    router.tags.clear();
                }
                if !direct || !p.has_prefix_kw {
                    router.prefix = PrefixValue::Unresolved;
                    router.prefix_range = None;
                    router.prefix_parts = None;
                }
                touched_routers.insert(router.name.clone());
                self.promoted
                    .entry(uri.clone())
                    .or_default()
                    .routers
                    .push(router.clone());
                self.routers
                    .entry(router.name.clone())
                    .or_default()
                    .push((router, uri));
            }
        }
        for name in touched_routers {
            if let Some(v) = self.routers.get_mut(&name) {
                v.sort_by(|a, b| {
                    (a.1.as_str(), pos(a.0.range.start)).cmp(&(b.1.as_str(), pos(b.0.range.start)))
                });
            }
        }
        for name in touched_apps {
            if let Some(v) = self.apps.get_mut(&name) {
                v.sort_by(|a, b| {
                    (a.1.as_str(), pos(a.0.range.start)).cmp(&(b.1.as_str(), pos(b.0.range.start)))
                });
            }
        }
    }

    /// `(is_app, direct)` of the workspace class/factory a pending declaration's callee
    /// imports: `direct` for a class, not for a factory function.
    fn pending_kind(&self, p: &PendingDecl, uri: &Uri) -> Option<(bool, bool)> {
        let scope = p.scope.as_deref();
        let (module, symbol) = match p.callee.rsplit_once('.') {
            Some((recv, last)) => (self.module_of_dotted(uri, recv, scope), last),
            None => {
                let (module, orig) = self.import_of(uri, scope, &p.callee)?;
                (module.to_owned(), orig)
            }
        };
        self.ctor_kind(&module, uri, symbol, 0)
    }

    /// What `symbol`, imported from `module` by `from`, builds: the kind all candidate
    /// definitions agree on.
    fn ctor_kind(&self, module: &str, from: &Uri, symbol: &str, depth: u8) -> Option<(bool, bool)> {
        if depth > 4 {
            return None;
        }
        let mut kinds: Vec<(bool, bool)> = Vec::new();
        for f in self.module_files(module, from) {
            if let Some(&is_app) = self.ctor_defs.get(f).and_then(|m| m.get(symbol)) {
                kinds.push((is_app, false));
            } else if let Some(is_app) = self.class_ctor_kind(f, symbol, 0) {
                kinds.push((is_app, true));
            } else if let Some(next) = self.imports.get(f).and_then(|m| m.get(symbol)) {
                kinds.extend(self.ctor_kind(next, f, self.original_name(f, symbol), depth + 1));
            }
        }
        let first = *kinds.first()?;
        kinds.iter().all(|k| *k == first).then_some(first)
    }

    /// `Some(is_app)` when class `class` of file `file` derives (through workspace classes)
    /// from an app/router constructor.
    fn class_ctor_kind(&self, file: &Uri, class: &str, depth: u8) -> Option<bool> {
        use crate::parsing::routes::{APP_CTORS, ROUTER_CTORS};
        if depth > 8 {
            return None;
        }
        let classes = self.class_bases.get(file)?;
        classes.get(class)?.iter().find_map(|base| {
            let orig = self.original_name(file, base);
            if APP_CTORS.contains(&orig) {
                Some(true)
            } else if ROUTER_CTORS.contains(&orig) {
                Some(false)
            } else if classes.contains_key(orig) {
                self.class_ctor_kind(file, orig, depth + 1)
            } else {
                let module = self.imports.get(file)?.get(base)?;
                self.module_files(module, file)
                    .into_iter()
                    .find_map(|g| self.class_ctor_kind(g, orig, depth + 1))
            }
        })
    }

    /// Bind every include/mount call to the objects it attaches (and the object it is
    /// called on) once, so route resolution never rescans include sites by bare name.
    fn index(&mut self, mut mws: Vec<(MiddlewareCall, Uri)>) {
        let mut binds: HashMap<ObjKey, Vec<usize>> = HashMap::new();
        let mut receivers = Vec::with_capacity(self.includes.len());
        let mut included = HashSet::new();
        let mut has_unresolved_include = false;
        let mut has_dynamic_include = false;
        let mut unresolvable_mounts = false;
        let mut unresolved_include_names = HashSet::new();

        self.fold_prefix_constants();

        for (i, (inc, uri)) in self.includes.iter().enumerate() {
            receivers.push(self.lookup_obj(&inc.app_name, uri, inc.scope.as_deref()));
            let keys = self.bind_include(inc, uri);
            if keys.is_empty() && inc.from_factory_call {
                continue;
            }
            if keys.is_empty() {
                has_dynamic_include |= self.include_is_dynamic(inc, uri);
                if inc.is_mount {
                    unresolvable_mounts = true;
                } else {
                    has_unresolved_include = true;
                    let last = inc.target.rsplit('.').next().unwrap_or("");
                    let last = last.split('(').next().unwrap_or(last);
                    unresolved_include_names.insert(last.to_owned());
                }
                continue;
            }
            for key in keys {
                included.insert((key.uri.clone(), key.name.clone()));
                let slot = binds.entry(key).or_default();
                if !slot.contains(&i) {
                    slot.push(i);
                }
            }
        }

        mws.sort_by(|a, b| {
            (a.1.as_str(), pos(a.0.range.start)).cmp(&(b.1.as_str(), pos(b.0.range.start)))
        });
        let mut middlewares: HashMap<ObjKey, Vec<MiddlewareCall>> = HashMap::new();
        for (mw, uri) in mws {
            if let Some(key) = self.lookup_obj(&mw.app_name, &uri, mw.scope.as_deref()) {
                middlewares.entry(key).or_default().push(mw);
            }
        }

        self.binds = binds;
        self.receivers = receivers;
        self.middlewares = middlewares;
        self.included = included;
        self.has_unresolved_include = has_unresolved_include;
        self.has_dynamic_include = has_dynamic_include;
        self.unresolved_include_names = unresolved_include_names;
        self.unresolvable_mounts = unresolvable_mounts;
    }

    /// Resolve include prefixes that name imported constants (`f"{API}/v1"`, `API + "/v1"`)
    /// now that every file's constants and import chains are known.
    fn fold_prefix_constants(&mut self) {
        let mut folded: Vec<(usize, String)> = Vec::new();
        for (i, (inc, uri)) in self.includes.iter().enumerate() {
            if let Some(parts) = &inc.prefix_parts
                && let Some(value) = self.fold_parts(parts, uri)
            {
                folded.push((i, value));
            }
        }
        for (i, value) in folded {
            self.includes[i].0.prefix = PrefixValue::Literal(value);
        }
        let mut router_folded: Vec<(String, usize, String)> = Vec::new();
        for (name, decls) in &self.routers {
            for (i, (router, uri)) in decls.iter().enumerate() {
                if let Some(parts) = &router.prefix_parts
                    && let Some(value) = self.fold_parts(parts, uri)
                {
                    router_folded.push((name.clone(), i, value));
                }
            }
        }
        for (name, i, value) in router_folded {
            if let Some(decls) = self.routers.get_mut(&name) {
                decls[i].0.prefix = PrefixValue::Literal(value);
            }
        }
    }

    /// Concatenate prefix pieces used in `uri`; `None` when a named constant is unknown.
    fn fold_parts(&self, parts: &[PrefixPart], uri: &Uri) -> Option<String> {
        let mut value = String::new();
        for part in parts {
            match part {
                PrefixPart::Lit(l) => value.push_str(l),
                PrefixPart::Name(name) => value.push_str(&self.const_value(name, uri)?),
            }
        }
        Some(value)
    }

    /// String constant `name` (`API`, `consts.API`, `settings.API`, `config.settings.API`)
    /// denotes where it is used in `uri`: a once-assigned module-level literal, or a class
    /// attribute default of the settings object, reached through the import chain.
    fn const_value(&self, name: &str, uri: &Uri) -> Option<String> {
        let direct = match name.rsplit_once('.') {
            Some((recv, last)) => Some((self.module_of_dotted(uri, recv, None), last)),
            None => self
                .imports
                .get(uri)
                .and_then(|m| m.get(name))
                .map(|module| (module.clone(), self.original_name(uri, name))),
        };
        direct
            .and_then(|(module, symbol)| self.const_in(&module, uri, symbol, 0))
            .or_else(|| self.settings_attr(name, uri))
    }

    fn const_in(&self, module: &str, from: &Uri, symbol: &str, depth: u8) -> Option<String> {
        if depth > 4 {
            return None;
        }
        let mut found: Option<String> = None;
        for file in self.module_files(module, from) {
            let value = match self.consts.get(file).and_then(|m| m.get(symbol)) {
                Some(v) => Some(v.clone()),
                None => self
                    .imports
                    .get(file)
                    .and_then(|m| m.get(symbol))
                    .and_then(|next| {
                        self.const_in(next, file, self.original_name(file, symbol), depth + 1)
                    }),
            };
            match (value, &found) {
                (Some(v), None) => found = Some(v),
                (Some(v), Some(f)) if *f != v => return None,
                _ => {}
            }
        }
        found
    }

    /// `settings.X` / `config.settings.X`: attribute `X` of the module-level instance
    /// `settings = Settings()` defined in another file, read from the class-level string
    /// default (own or inherited). An environment override of the setting cannot be known
    /// statically, so the declared default stands.
    fn settings_attr(&self, name: &str, uri: &Uri) -> Option<String> {
        let (recv, attr) = name.rsplit_once('.')?;
        let (module, symbol) = match recv.rsplit_once('.') {
            Some((module_path, instance)) => {
                (self.module_of_dotted(uri, module_path, None), instance)
            }
            None => (
                self.imports.get(uri)?.get(recv)?.clone(),
                self.original_name(uri, recv),
            ),
        };
        let (class, home) = self.instance_in(&module, uri, symbol, 0)?;
        self.class_attr(&class, Some(&home), attr, &mut HashSet::new())
    }

    /// Class and defining file of the module-level instance `symbol` of `module`.
    fn instance_in(
        &self,
        module: &str,
        from: &Uri,
        symbol: &str,
        depth: u8,
    ) -> Option<(String, Uri)> {
        if depth > 4 {
            return None;
        }
        let mut found: Option<(String, Uri)> = None;
        for file in self.module_files(module, from) {
            let value = match self.instances.get(file).and_then(|m| m.get(symbol)) {
                Some(class) => Some((class.clone(), file.clone())),
                None => self
                    .imports
                    .get(file)
                    .and_then(|m| m.get(symbol))
                    .and_then(|next| {
                        self.instance_in(next, file, self.original_name(file, symbol), depth + 1)
                    }),
            };
            match (value, &found) {
                (Some(v), None) => found = Some(v),
                (Some(v), Some(f)) if *f != v => return None,
                _ => {}
            }
        }
        found
    }

    /// String default of `attr` on `class` or the first base that has one (MRO order),
    /// preferring the definition in `home`. Same-named classes that disagree resolve to
    /// nothing; inheritance cycles end at the repeated class.
    fn class_attr(
        &self,
        class: &str,
        home: Option<&Uri>,
        attr: &str,
        seen: &mut HashSet<String>,
    ) -> Option<String> {
        if !seen.insert(class.to_owned()) {
            return None;
        }
        let decls = self.class_attrs.get(class)?;
        let local: Vec<&(Uri, ClassStrAttrs)> = decls
            .iter()
            .filter(|(file, _)| home.is_some_and(|h| h == file))
            .collect();
        let chosen: Vec<&(Uri, ClassStrAttrs)> = if local.is_empty() {
            decls.iter().collect()
        } else {
            local
        };
        let mut found: Option<String> = None;
        for (file, decl) in chosen {
            let value = decl.attrs.get(attr).cloned().or_else(|| {
                decl.bases
                    .iter()
                    .find_map(|base| self.class_attr(base, Some(file), attr, seen))
            });
            match (value, &found) {
                (Some(v), None) => found = Some(v),
                (Some(v), Some(f)) if *f != v => return None,
                _ => {}
            }
        }
        found
    }

    /// All declarations (routers and apps) of a variable called `name`, in every file.
    fn decls_named<'a>(&'a self, name: &str) -> Vec<DeclRef<'a>> {
        let routers = self
            .routers
            .get(name)
            .into_iter()
            .flatten()
            .map(|(r, u)| DeclRef {
                uri: u,
                name: &r.name,
                scope: r.scope.as_deref(),
                range: r.range,
            });
        let apps = self
            .apps
            .get(name)
            .into_iter()
            .flatten()
            .map(|(a, u)| DeclRef {
                uri: u,
                name: &a.name,
                scope: a.scope.as_deref(),
                range: a.range,
            });
        routers.chain(apps).collect()
    }

    /// Declarations of `name` in file `uri` only (declaration lists are sorted by file).
    fn decls_in<'a>(&'a self, name: &str, uri: &Uri) -> Vec<DeclRef<'a>> {
        let routers = self
            .routers
            .get(name)
            .map(|v| file_slice(v, uri))
            .into_iter()
            .flatten()
            .map(|(r, u)| DeclRef {
                uri: u,
                name: &r.name,
                scope: r.scope.as_deref(),
                range: r.range,
            });
        let apps = self
            .apps
            .get(name)
            .map(|v| file_slice(v, uri))
            .into_iter()
            .flatten()
            .map(|(a, u)| DeclRef {
                uri: u,
                name: &a.name,
                scope: a.scope.as_deref(),
                range: a.range,
            });
        routers.chain(apps).collect()
    }

    fn decl(&self, key: &ObjKey) -> Option<Decl<'_>> {
        if let Some((r, _)) = self.routers.get(&key.name).and_then(|v| {
            file_slice(v, &key.uri)
                .iter()
                .find(|(r, _)| r.scope == key.scope)
        }) {
            return Some(Decl::Router(r));
        }
        self.apps
            .get(&key.name)
            .and_then(|v| {
                file_slice(v, &key.uri)
                    .iter()
                    .find(|(a, _)| a.scope == key.scope)
            })
            .map(|(a, _)| Decl::App(a))
    }

    fn decl_range(&self, key: &ObjKey) -> Option<Range> {
        self.decls_in(&key.name, &key.uri)
            .into_iter()
            .find(|d| d.scope == key.scope.as_deref())
            .map(|d| d.range)
    }

    /// The app/router that the name `name` denotes where it is used (`uri`, inside function
    /// `scope`): a declaration in that file (innermost scope first), else the declaration
    /// the import chain leads to, else the only declaration of that name when the file
    /// imports it unprovably (`import *`). `None` when it cannot be pinned down or the
    /// import leaves the workspace.
    fn lookup_obj(&self, name: &str, uri: &Uri, scope: Option<&str>) -> Option<ObjKey> {
        let local = self.decls_in(name, uri);
        if !local.is_empty() {
            let by_scope = |s: Option<&str>| local.iter().find(|d| d.scope == s).map(|d| d.key());
            return scope
                .and_then(|s| by_scope(Some(s)))
                .or_else(|| by_scope(None))
                .or_else(|| match local.as_slice() {
                    // The one declaration: not when it is local to another function (a
                    // parameter named like it is a different object). `self.x` attributes
                    // are shared by all methods of the class.
                    [d] if scope.is_none() || d.scope.is_none() || name.starts_with("self.") => {
                        Some(d.key())
                    }
                    _ => None,
                });
        }

        let imported = self.import_of(uri, scope, name);
        let orig = imported.map_or(name, |(_, orig)| orig);
        if let Some((module, _)) = imported {
            match self.origin(module, uri, orig, 0) {
                Origin::Decl(found) => {
                    if let [(file, sym)] = found.as_slice() {
                        let in_file = self.decls_in(sym, file);
                        return in_file
                            .iter()
                            .find(|d| d.scope.is_none())
                            .or(match in_file.as_slice() {
                                [d] => Some(d),
                                _ => None,
                            })
                            .map(DeclRef::key);
                    }
                }
                Origin::Missing => return None,
                Origin::Unknown => {}
            }
        }
        if imported.is_some() || self.star_imports.contains(uri) {
            let global = self.decls_named(orig);
            if let [d] = global.as_slice() {
                return Some(d.key());
            }
        }
        None
    }

    /// Middleware names registered on `obj`, outermost first. `add_middleware` /
    /// `@middleware` calls prepend (so they run in reverse registration order) and the
    /// constructor list `FastAPI(middleware=[...])` keeps its order after them (REQ-MW-04).
    fn middleware_names(&self, obj: &ObjKey) -> Vec<String> {
        let Some(mws) = self.middlewares.get(obj) else {
            return vec![];
        };
        let name = |m: &MiddlewareCall| match &m.source {
            MwSource::Class(n) | MwSource::DecoratorFn(n) => n.clone(),
        };
        let mut out: Vec<String> = mws
            .iter()
            .filter(|m| !m.from_constructor)
            .map(name)
            .collect();
        out.reverse();
        out.extend(mws.iter().filter(|m| m.from_constructor).map(name));
        out
    }

    /// All ways a route registered on `object_name` (used in `route_uri`, inside function
    /// `scope`) with decorator `path` is reachable from an app: one [`Resolution`] per
    /// include/mount site chain (a router included twice yields two — REQ-ROUTE-12 / xrm.3).
    fn resolve_route(
        &self,
        route_uri: &Uri,
        scope: Option<&str>,
        object_name: &str,
        path: &PrefixValue,
        route_pos: Pos,
    ) -> Vec<Resolution> {
        let mut st = Climb::default();
        st.order.push(route_pos);
        if let PrefixValue::Literal(p) = path {
            st.segments.push(p.clone());
        }
        let Some(obj) = self.lookup_obj(object_name, route_uri, scope) else {
            // A receiver nobody declared at module level (factory app, subclass, library
            // object) may be a real app; one inside a function is a fixture or parameter.
            let module_level = scope.is_none_or(|s| {
                self.class_scopes
                    .get(route_uri)
                    .is_some_and(|c| c.contains(s))
            });
            return vec![if module_level {
                st.stuck()
            } else {
                st.unresolved()
            }];
        };
        let mut out = Vec::new();
        self.climb(&obj, st, 0, &mut HashSet::new(), &mut out);
        if matches!(path, PrefixValue::Unresolved) {
            for r in &mut out {
                r.path = ResolvedPath::Unresolved;
                r.blocked |= r.root.is_some();
            }
        }
        out
    }

    fn climb(
        &self,
        obj: &ObjKey,
        st: Climb,
        depth: usize,
        visiting: &mut HashSet<ObjKey>,
        out: &mut Vec<Resolution>,
    ) {
        if depth > 32 || !visiting.insert(obj.clone()) {
            out.push(st.stuck());
            return;
        }
        self.climb_object(obj, st, depth, visiting, out);
        visiting.remove(obj);
    }

    /// Add `obj`'s own contribution (prefix, tags, dependencies, middleware) to `st`, then
    /// continue to every call that attaches it; an app nobody mounts is the root.
    fn climb_object(
        &self,
        obj: &ObjKey,
        mut st: Climb,
        depth: usize,
        visiting: &mut HashSet<ObjKey>,
        out: &mut Vec<Resolution>,
    ) {
        let (own_prefix, tags, deps, app_range) = match self.decl(obj) {
            Some(Decl::Router(r)) => (r.prefix.clone(), &r.tags, &r.dependencies, None),
            Some(Decl::App(a)) => (
                PrefixValue::Literal(String::new()),
                &a.tags,
                &a.dependencies,
                Some(a.range),
            ),
            None => {
                out.push(st.stuck());
                return;
            }
        };
        let PrefixValue::Literal(own) = own_prefix else {
            // An orphan router with an unknown prefix is still just an orphan.
            let attached = self.binds.get(obj).is_some_and(|s| !s.is_empty());
            out.push(if attached {
                st.stuck()
            } else {
                st.unresolved()
            });
            return;
        };
        if !own.is_empty() {
            st.segments.push(own.clone());
        }
        if !st.frozen {
            st.tags.push(tags.clone());
            st.deps.push(deps.clone());
        }
        st.mw.push(self.middleware_names(obj));

        let sites = self.binds.get(obj).map(Vec::as_slice).unwrap_or(&[]);
        if sites.is_empty() {
            st.chain.push(ChainLink {
                prefix: own,
                object_name: obj.name.clone(),
            });
            // An app nobody mounts is a root; a router nobody includes is an orphan
            // (REQ-ROUTE-05).
            out.push(match app_range {
                Some(range) => st.finish(Some((obj.app_key(), pos(range.start)))),
                None => st.unresolved(),
            });
            return;
        }

        for &i in sites {
            let Some((inc, _)) = self.includes.get(i) else {
                continue;
            };
            let mut b = st.clone();
            b.order.push(pos(inc.range.start));
            // Named mounts qualify route names even when their prefix is unknown.
            if inc.is_mount
                && let Some(name) = &inc.mount_name
            {
                b.names.push(name.clone());
            }
            match &inc.prefix {
                PrefixValue::Literal(p) => {
                    if inc.is_mount && b.mount_cut.is_none() {
                        b.mount_cut = Some(b.segments.len());
                    }
                    if !p.is_empty() {
                        b.segments.push(p.clone());
                    }
                    b.chain.push(ChainLink {
                        prefix: join_path_segments(&[p.clone(), own.clone()]),
                        object_name: obj.name.clone(),
                    });
                }
                PrefixValue::Unresolved => {
                    b.chain.push(ChainLink {
                        prefix: own.clone(),
                        object_name: obj.name.clone(),
                    });
                    out.push(b.stuck());
                    continue;
                }
            }
            if inc.is_mount {
                b.frozen = true;
            } else if !b.frozen {
                b.tags.push(inc.tags.clone());
                b.deps.push(inc.dependencies.clone());
            }
            match self.receivers.get(i).and_then(Option::as_ref) {
                Some(recv) => self.climb(recv, b, depth + 1, visiting, out),
                None => out.push(b.stuck()),
            }
        }
    }

    /// `name` as spelled in the module it was imported from (`from m import orig as name`).
    fn original_name<'a>(&'a self, uri: &Uri, name: &'a str) -> &'a str {
        self.aliases
            .get(uri)
            .and_then(|m| m.get(name))
            .map(String::as_str)
            .unwrap_or(name)
    }

    /// `(module, name as spelled there)` that `name` is bound to by an import visible in
    /// `scope` of `uri`: the function's own lazy imports first, then the module level.
    fn import_of<'a>(
        &'a self,
        uri: &Uri,
        scope: Option<&str>,
        name: &'a str,
    ) -> Option<(&'a str, &'a str)> {
        if let Some(layer) = scope.and_then(|s| self.scoped_imports.get(uri)?.get(s))
            && let Some(module) = layer.from.get(name)
        {
            let orig = layer.aliases.get(name).map_or(name, String::as_str);
            return Some((module.as_str(), orig));
        }
        let module = self.imports.get(uri)?.get(name)?;
        Some((module.as_str(), self.original_name(uri, name)))
    }

    /// `callee()` naming a workspace factory (`def make(): sub = FastAPI(); ...; return sub`):
    /// the single app (else the single router) declared in the factory's body. Nothing when
    /// the factory is unknown or the returned object cannot be pinned.
    fn bind_factory_call(&self, callee: &str, uri: &Uri, scope: Option<&str>) -> Vec<ObjKey> {
        let (files, symbol): (Vec<Uri>, &str) = match callee.rsplit_once('.') {
            Some((recv, last)) => {
                let module = self.module_of_dotted(uri, recv, scope);
                let files = self
                    .module_files(&module, uri)
                    .into_iter()
                    .cloned()
                    .collect();
                (files, last)
            }
            None => {
                if self
                    .ctor_defs
                    .get(uri)
                    .is_some_and(|m| m.contains_key(callee))
                    && self.import_of(uri, scope, callee).is_none()
                {
                    (vec![uri.clone()], callee)
                } else {
                    let Some((module, orig)) = self.import_of(uri, scope, callee) else {
                        return vec![];
                    };
                    let mut files = Vec::new();
                    let mut sym = orig;
                    self.factory_files(module, uri, &mut sym, 0, &mut files);
                    (files, sym)
                }
            }
        };
        let mut keys: Vec<ObjKey> = Vec::new();
        for f in files.iter().filter(|f| {
            self.ctor_defs
                .get(*f)
                .is_some_and(|m| m.contains_key(symbol))
        }) {
            let in_body = |scope_name: Option<&str>, u: &Uri| u == f && scope_name == Some(symbol);
            let apps: Vec<ObjKey> = self
                .apps
                .values()
                .flatten()
                .filter(|(a, u)| in_body(a.scope.as_deref(), u))
                .map(|(a, u)| ObjKey {
                    uri: u.clone(),
                    name: a.name.clone(),
                    scope: a.scope.clone(),
                })
                .collect();
            let routers: Vec<ObjKey> = self
                .routers
                .values()
                .flatten()
                .filter(|(r, u)| in_body(r.scope.as_deref(), u))
                .map(|(r, u)| ObjKey {
                    uri: u.clone(),
                    name: r.name.clone(),
                    scope: r.scope.clone(),
                })
                .collect();
            match (apps.as_slice(), routers.as_slice()) {
                ([one], _) | ([], [one]) => keys.push(one.clone()),
                _ => return vec![],
            }
        }
        keys.sort_by(|a, b| (a.uri.as_str(), &a.name).cmp(&(b.uri.as_str(), &b.name)));
        keys.dedup();
        keys
    }

    /// Files defining the factory `symbol` imported from `module`, following re-exports.
    fn factory_files<'a>(
        &'a self,
        module: &str,
        from: &Uri,
        symbol: &mut &'a str,
        depth: u8,
        out: &mut Vec<Uri>,
    ) {
        if depth > 4 {
            return;
        }
        for f in self.module_files(module, from) {
            if self
                .ctor_defs
                .get(f)
                .is_some_and(|m| m.contains_key(*symbol))
            {
                out.push(f.clone());
            } else if let Some(next) = self.imports.get(f).and_then(|m| m.get(*symbol)) {
                let orig = self.original_name(f, symbol);
                let mut inner = orig;
                self.factory_files(next, f, &mut inner, depth + 1, out);
            }
        }
    }

    /// Is the head name of `target` a parameter of the enclosing function? It shadows any
    /// same-named import, so the include target is a runtime value.
    fn is_scope_param(&self, uri: &Uri, scope: Option<&str>, target: &str) -> bool {
        let head = target.split('.').next().unwrap_or("");
        scope
            .and_then(|s| self.scope_params.get(uri)?.get(s))
            .is_some_and(|p| p.contains(head))
    }

    /// Does `scope` of `uri` bind `name` through any import (plain `import a.b` included)?
    fn imports_name(&self, uri: &Uri, scope: Option<&str>, name: &str) -> bool {
        scope
            .and_then(|s| self.scoped_imports.get(uri)?.get(s))
            .is_some_and(|l| l.names.iter().any(|n| n == name))
            || self
                .import_names
                .get(uri)
                .is_some_and(|names| names.contains(name))
    }

    fn info<'a>(&'a self, uri: &Uri) -> std::borrow::Cow<'a, ModInfo> {
        match self.mods.get(uri) {
            Some(m) => std::borrow::Cow::Borrowed(m),
            None => std::borrow::Cow::Owned(mod_info(uri.path().as_str())),
        }
    }

    /// Of `files` matching the absolute module `wanted`, those whose implied source root is
    /// closest to `from` (longest shared directory prefix). Two services with identical
    /// `app/api/items.py` layouts never answer for each other; with no root information
    /// every candidate stays.
    fn narrow<'a>(&self, files: Vec<&'a Uri>, wanted: &[&str], from: &ModInfo) -> Vec<&'a Uri> {
        if files.len() < 2 {
            return files;
        }
        // A copy whose implied root is an ancestor of the importing file's directory is on
        // the import path of that file; a copy under another tree (`legacy/routers/users.py`
        // for `from routers import users`) only matches by suffix. Without any such copy the
        // closest source root wins.
        let scores: Vec<(bool, usize)> = files
            .iter()
            .map(|u| {
                let info = self.info(u);
                match implied_root(&info.comps, wanted) {
                    Some(r) if from.dir.starts_with(r) => (true, r.len()),
                    Some(r) => (false, common_prefix(r, &from.dir)),
                    None => (false, 0),
                }
            })
            .collect();
        let best = scores.iter().copied().max().unwrap_or((false, 0));
        files
            .into_iter()
            .zip(scores)
            .filter(|(_, s)| *s == best)
            .map(|(u, _)| u)
            .collect()
    }

    /// Workspace files that `module` (as written in `from`) names exactly.
    fn module_files(&self, module: &str, from: &Uri) -> Vec<&Uri> {
        let (dots, rest) = split_module(module);
        let from_info = self.info(from);
        if dots == 0 {
            let Some(last) = rest.last() else {
                return vec![];
            };
            let files: Vec<&Uri> = self
                .files_by_last
                .get(*last)
                .into_iter()
                .flatten()
                .filter(|u| parts_end_with(&self.info(u).comps, &rest))
                .collect();
            return self.narrow(files, &rest, &from_info);
        }
        let Some(base) = relative_base(&from_info, dots, &rest) else {
            return vec![];
        };
        let Some(last) = base.last() else {
            return vec![];
        };
        self.files_by_last
            .get(last)
            .into_iter()
            .flatten()
            .filter(|u| self.info(u).comps == base)
            .collect()
    }

    /// Declarations among `decls` living in a file `module` names (exactly or as a package
    /// containing it), narrowed to the closest source root.
    fn files_matching<'b, 'a>(
        &self,
        module: &str,
        from: &Uri,
        decls: &'b [DeclRef<'a>],
    ) -> Vec<&'b DeclRef<'a>> {
        let from_info = self.info(from);
        let matched: Vec<&DeclRef> = decls
            .iter()
            .filter(|d| module_match_info(module, &from_info, &self.info(d.uri)) != ModuleMatch::No)
            .collect();
        let (dots, rest) = split_module(module);
        if dots != 0 || matched.len() < 2 {
            return matched;
        }
        let keep = self.narrow(matched.iter().map(|d| d.uri).collect(), &rest, &from_info);
        matched
            .into_iter()
            .filter(|d| keep.contains(&d.uri))
            .collect()
    }

    /// Follow `from <module> import <symbol>` (made in `from`) to the file(s) declaring the
    /// router/app, through re-exports — also under another name (`from .users import router
    /// as users_router`).
    fn origin(&self, module: &str, from: &Uri, symbol: &str, depth: u8) -> Origin {
        if depth > 4 {
            return Origin::Unknown;
        }
        let files = self.module_files(module, from);
        let mut found: Vec<(Uri, String)> = Vec::new();
        let mut unknown = false;
        for f in &files {
            if !self.decls_in(symbol, f).is_empty() {
                found.push(((*f).clone(), symbol.to_owned()));
            } else if let Some(next) = self.imports.get(*f).and_then(|m| m.get(symbol)) {
                match self.origin(next, f, self.original_name(f, symbol), depth + 1) {
                    Origin::Decl(v) => found.extend(v),
                    Origin::Unknown => unknown = true,
                    Origin::Missing => {}
                }
            } else if self.star_imports.contains(*f) {
                unknown = true;
            }
        }
        if files.is_empty() {
            // No file is the module: a namespace package holding the declaring file.
            let decls = self.decls_named(symbol);
            for d in self.files_matching(module, from, &decls) {
                found.push((d.uri.clone(), symbol.to_owned()));
            }
        }
        found.sort_by(|a, b| (a.0.as_str(), &a.1).cmp(&(b.0.as_str(), &b.1)));
        found.dedup();
        if !found.is_empty() {
            Origin::Decl(found)
        } else if unknown {
            Origin::Unknown
        } else {
            Origin::Missing
        }
    }

    fn module_of_dotted(&self, uri: &Uri, recv: &str, scope: Option<&str>) -> String {
        let empty = HashMap::new();
        let first = recv.split('.').next().unwrap_or("");
        if let Some(layer) = scope.and_then(|s| self.scoped_imports.get(uri)?.get(s))
            && layer.from.contains_key(first)
        {
            return dotted_module(&layer.from, &layer.aliases, recv);
        }
        dotted_module(
            self.imports.get(uri).unwrap_or(&empty),
            self.aliases.get(uri).unwrap_or(&empty),
            recv,
        )
    }

    /// The objects the include/mount target expression of `inc` (made in `inc_uri`) can
    /// denote. Only declarations the import chain reaches are bound; a module that is no
    /// workspace file (library), a loop variable or a function parameter binds nothing.
    /// A chain that cannot be followed (star import) accepts every same-named declaration.
    fn bind_include(&self, inc: &IncludeCall, inc_uri: &Uri) -> Vec<ObjKey> {
        let target = inc.target.as_str();
        if let Some(keys) = self.bind_instance_attr(target, inc_uri, inc.scope.as_deref()) {
            return keys;
        }
        let is_ident =
            |s: &str| !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || c == '_');
        if let Some(callee) = target.strip_suffix("()")
            && callee.split('.').all(is_ident)
        {
            return self.bind_factory_call(callee, inc_uri, inc.scope.as_deref());
        }
        if !target.split('.').all(is_ident) {
            return vec![];
        }
        let inc_scope = inc.scope.as_deref();
        if self.is_scope_param(inc_uri, inc_scope, target) {
            return vec![];
        }
        let class_attr = self.bind_class_attr(target, inc_uri, inc_scope);
        if !class_attr.is_empty() {
            return class_attr;
        }
        // A function-local declaration is visible only inside its function and shadows a
        // module-level one there.
        let pick = |symbol: &str, decls: Vec<DeclRef>| -> Vec<ObjKey> {
            let shadowed = inc_scope.is_some_and(|s| {
                self.decls_in(symbol, inc_uri)
                    .iter()
                    .any(|d| d.scope == Some(s))
            });
            decls
                .iter()
                .filter(|d| match d.scope {
                    Some(s) => d.uri == inc_uri && inc_scope == Some(s),
                    None => !shadowed,
                })
                .map(DeclRef::key)
                .collect()
        };
        match self.include_binding(inc_uri, target, inc_scope) {
            IncludeBinding::Unbindable => vec![],
            IncludeBinding::Declared(found) => found
                .iter()
                .flat_map(|(file, sym)| pick(sym, self.decls_in(sym, file)))
                .collect(),
            IncludeBinding::Anywhere(name) => pick(&name, self.decls_named(&name)),
            IncludeBinding::Local(name) => {
                let local = pick(&name, self.decls_in(&name, inc_uri));
                if local.is_empty() && self.star_imports.contains(inc_uri) {
                    pick(&name, self.decls_named(&name))
                } else {
                    local
                }
            }
        }
    }

    /// An include/mount target that bound nothing and names no identifiable candidate set: a
    /// loop variable, parameter, local variable, subscript or call result, an attribute of
    /// such a value, or an instance attribute that cannot be pinned. Not so: a name or
    /// module the file imports (a library object), or one a star import may provide.
    fn include_is_dynamic(&self, inc: &IncludeCall, uri: &Uri) -> bool {
        let target = inc.target.as_str();
        let scope = inc.scope.as_deref();
        if self.bind_instance_attr(target, uri, scope).is_some() {
            return true;
        }
        let is_ident =
            |s: &str| !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || c == '_');
        if !target.split('.').all(is_ident) {
            return true;
        }
        let head = target.split('.').next().unwrap_or("");
        if self.is_scope_param(uri, scope, target) {
            return true;
        }
        match self.include_binding(uri, target, scope) {
            IncludeBinding::Local(_) => !self.star_imports.contains(uri),
            IncludeBinding::Unbindable => {
                !self.imports_name(uri, scope, head) && !self.star_imports.contains(uri)
            }
            IncludeBinding::Declared(_) | IncludeBinding::Anywhere(_) => false,
        }
    }

    /// `Class.attr` include targets: the router assigned in the body of `Class` (written in
    /// the including file, or imported from another).
    fn bind_class_attr(&self, target: &str, inc_uri: &Uri, scope: Option<&str>) -> Vec<ObjKey> {
        let Some((class_ref, attr)) = target.rsplit_once('.') else {
            return vec![];
        };
        if class_ref.contains('.') {
            return vec![];
        }
        let (class, files) = self.class_home(class_ref, inc_uri, scope);
        files
            .iter()
            .flat_map(|f| self.decls_in(attr, f))
            .filter(|d| d.scope == Some(class.as_str()))
            .map(|d| d.key())
            .collect()
    }

    fn include_binding(&self, inc_uri: &Uri, target: &str, scope: Option<&str>) -> IncludeBinding {
        let (module, symbol) = match target.rsplit_once('.') {
            Some((recv, last)) => (self.module_of_dotted(inc_uri, recv, scope), last),
            // Bare target: the object's own name, or an alias of it (`router as x_router`).
            None => match self.import_of(inc_uri, scope, target) {
                Some((module, orig)) => (module.to_owned(), orig),
                None => return IncludeBinding::Local(target.to_owned()),
            },
        };
        match self.origin(&module, inc_uri, symbol, 0) {
            Origin::Decl(found) => IncludeBinding::Declared(found),
            Origin::Unknown => IncludeBinding::Anywhere(symbol.to_owned()),
            Origin::Missing => IncludeBinding::Unbindable,
        }
    }

    /// Targets that live on an instance (REQ-ROUTE-13): `self.router` binds to the
    /// `self.router = APIRouter()` assigned in the including class (or a same-workspace base
    /// class), `Resource().router` to the one assigned in `Resource` or its bases (declared
    /// or imported). `None` for other expressions; `Some(vec![])` when the instance
    /// attribute cannot be pinned to a declaration.
    fn bind_instance_attr(
        &self,
        target: &str,
        inc_uri: &Uri,
        inc_scope: Option<&str>,
    ) -> Option<Vec<ObjKey>> {
        let (recv, attr) = target.rsplit_once('.')?;
        let is_self = matches!(recv, "self" | "cls");
        let callee = recv
            .strip_suffix(')')
            .and_then(|r| r.split_once('('))
            .map(|(callee, _)| callee);
        if !is_self && callee.is_none() {
            return None;
        }
        let wanted = format!("self.{attr}");
        let is_ident =
            |s: &str| !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || c == '_');
        if let Some(callee) = callee
            && !callee.split('.').all(is_ident)
        {
            return Some(vec![]);
        }

        // Class-aware: the class the attribute is read from, then its base chain.
        let class_hit = if is_self {
            inc_scope
                .and_then(scope_class)
                .map(|class| (class.to_owned(), vec![inc_uri.clone()]))
        } else {
            callee.map(|callee| self.class_home(callee, inc_uri, inc_scope))
        };
        if let Some((class, files)) = class_hit {
            let mut found = Vec::new();
            self.class_attr_decls(&class, &wanted, &files, 0, &mut found);
            found.sort_by(|a, b| {
                (a.uri.as_str(), &a.scope, &a.name).cmp(&(b.uri.as_str(), &b.scope, &b.name))
            });
            found.dedup();
            if !found.is_empty() {
                return Some(found);
            }
        }

        // Fallback: the only matching declaration in the file the class lives in.
        let decls = self.decls_named(&wanted);
        let candidates: Vec<&DeclRef> = if is_self {
            decls.iter().filter(|d| d.uri == inc_uri).collect()
        } else {
            let callee = callee.unwrap_or_default();
            // Module of the class: its import, or (dotted) the module path before it.
            let module = match callee.rsplit_once('.') {
                Some((module, _class)) => Some(self.module_of_dotted(inc_uri, module, inc_scope)),
                None => self
                    .import_of(inc_uri, inc_scope, callee)
                    .map(|(module, _)| module.to_owned()),
            };
            match &module {
                Some(m) => self.files_matching(m, inc_uri, &decls),
                None => decls.iter().filter(|d| d.uri == inc_uri).collect(),
            }
        };
        Some(match candidates.as_slice() {
            [d] => vec![d.key()],
            _ => vec![],
        })
    }

    /// Class name and candidate files of the class a `Class(...)` / `mod.Class(...)` callee
    /// written in `from` names: the import's module (or the module path before the class),
    /// else the file itself.
    fn class_home(&self, callee: &str, from: &Uri, scope: Option<&str>) -> (String, Vec<Uri>) {
        match callee.rsplit_once('.') {
            Some((recv, class)) => {
                let module = self.module_of_dotted(from, recv, scope);
                let files = self
                    .module_files(&module, from)
                    .into_iter()
                    .cloned()
                    .collect();
                (class.to_owned(), files)
            }
            None => match self.import_of(from, scope, callee) {
                Some((module, orig)) => {
                    let files = self
                        .module_files(module, from)
                        .into_iter()
                        .cloned()
                        .collect();
                    (orig.to_owned(), files)
                }
                None => (callee.to_owned(), vec![from.clone()]),
            },
        }
    }

    /// Declarations of `wanted` (`self.router`) assigned inside a method of `class`, looked
    /// up in `files`; when the class itself assigns none, in its base classes (bases are
    /// found in the same file or through the file's imports) and through re-exports.
    fn class_attr_decls(
        &self,
        class: &str,
        wanted: &str,
        files: &[Uri],
        depth: u8,
        out: &mut Vec<ObjKey>,
    ) {
        if depth > 6 {
            return;
        }
        for f in files {
            let own: Vec<ObjKey> = self
                .decls_in(wanted, f)
                .iter()
                .filter(|d| d.scope.and_then(scope_class) == Some(class))
                .map(DeclRef::key)
                .collect();
            if !own.is_empty() {
                out.extend(own);
                continue;
            }
            let bases = self.class_bases.get(f).and_then(|m| m.get(class));
            match bases {
                Some(bases) => {
                    for base in bases {
                        let mut next = vec![f.clone()];
                        let mut name = base.as_str();
                        if let Some(module) = self.imports.get(f).and_then(|m| m.get(base)) {
                            next.extend(self.module_files(module, f).into_iter().cloned());
                            name = self.original_name(f, base);
                        }
                        self.class_attr_decls(name, wanted, &next, depth + 1, out);
                    }
                }
                // Not defined here: a re-export of the class from another module.
                None => {
                    if let Some(module) = self.imports.get(f).and_then(|m| m.get(class)) {
                        let next: Vec<Uri> =
                            self.module_files(module, f).into_iter().cloned().collect();
                        let name = self.original_name(f, class);
                        self.class_attr_decls(name, wanted, &next, depth + 1, out);
                    }
                }
            }
        }
    }
}

/// Class a qualified function scope (`Class.method`) belongs to.
fn scope_class(scope: &str) -> Option<&str> {
    let mut parts = scope.rsplit('.');
    parts.next()?;
    parts.next()
}

/// Declarations of the router/app that include-target expression `target` (as written in
/// file `from`: bare, aliased, dotted `pkg.router`, `self.router`, `Class().router`) names.
/// Import-bound result; every candidate when truly ambiguous; empty when none.
pub(crate) fn resolve_include_target(
    state: &WorkspaceState,
    from: &Uri,
    target: &str,
) -> Vec<Location> {
    // Reuse the current link's context; only hand-built snapshots build one per call.
    let linked = state.linked.load();
    let built;
    let ctx: &LinkContext = match &linked.link_ctx {
        Some(c) => c.as_ref(),
        None => {
            built = LinkContext::from_state(state);
            &built
        }
    };
    let inc = IncludeCall {
        target: target.to_owned(),
        ..Default::default()
    };
    ctx.bind_include(&inc, from)
        .iter()
        .filter_map(|key| {
            ctx.decl_range(key).map(|range| Location {
                uri: key.uri.clone(),
                range,
            })
        })
        .collect()
}

/// Definitions of the dependency `name` (as written inside `Depends(...)` in file `from`:
/// bare, aliased, or dotted `deps.get_db`). A same-file definition wins; otherwise the
/// definitions in the file(s) the import path names (exact module before package); when none
/// is provably bound, every definition of that name.
pub(crate) fn resolve_dep_target(state: &WorkspaceState, from: &Uri, name: &str) -> Vec<Location> {
    let (imports, aliases) = {
        let Some(facts) = state.file_facts.get(from) else {
            return vec![];
        };
        (
            facts.imported_from.clone(),
            facts.import_alias_originals.clone(),
        )
    };
    let (orig, module) = match name.rsplit_once('.') {
        None => (
            aliases.get(name).map_or(name, String::as_str),
            imports.get(name).cloned(),
        ),
        Some((recv, last)) => (last, Some(dotted_module(&imports, &aliases, recv))),
    };

    let mut defs: Vec<(Uri, Location)> = Vec::new();
    for entry in state.file_facts.iter() {
        for def in entry.value().dep_defs.iter().filter(|d| d.name == orig) {
            defs.push((
                entry.key().clone(),
                Location {
                    uri: def.node_id.uri.clone(),
                    range: def.node_id.range,
                },
            ));
        }
    }
    defs.sort_by(|a, b| {
        (a.0.as_str(), pos(a.1.range.start)).cmp(&(b.0.as_str(), pos(b.1.range.start)))
    });

    let pick = |defs: Vec<&(Uri, Location)>| -> Vec<Location> {
        defs.into_iter().map(|(_, loc)| loc.clone()).collect()
    };
    if !name.contains('.') {
        let local: Vec<_> = defs.iter().filter(|(u, _)| u == from).collect();
        if !local.is_empty() {
            return pick(local);
        }
    }
    if let Some(module) = &module {
        let matched: Vec<_> = defs
            .iter()
            .map(|d| (d, module_match(module, from, &d.0)))
            .filter(|(_, m)| *m != ModuleMatch::No)
            .collect();
        let exact: Vec<_> = matched
            .iter()
            .filter(|(_, m)| *m == ModuleMatch::Exact)
            .map(|(d, _)| *d)
            .collect();
        if !exact.is_empty() {
            return pick(exact);
        }
        if !matched.is_empty() {
            return pick(matched.into_iter().map(|(d, _)| d).collect());
        }
    }
    pick(defs.iter().collect())
}

/// Directory and dotted-module components of a file path (`.py` and a trailing `__init__`
/// removed from the module): `/app/pkg/books/__init__.py` → dir `[app, pkg, books]`,
/// module `[app, pkg, books]`.
#[derive(Clone)]
struct ModInfo {
    dir: Vec<String>,
    comps: Vec<String>,
}

fn mod_info(path: &str) -> ModInfo {
    let mut dir: Vec<String> = path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    let file = dir.pop().unwrap_or_default();
    let stem = file.strip_suffix(".py").unwrap_or(&file);
    let mut comps = dir.clone();
    if stem != "__init__" && !stem.is_empty() {
        comps.push(stem.to_owned());
    }
    ModInfo { dir, comps }
}

/// Declarations of one file within a list sorted by file URI.
fn file_slice<'a, T>(v: &'a [(T, Uri)], uri: &Uri) -> &'a [(T, Uri)] {
    let lo = v.partition_point(|(_, u)| u.as_str() < uri.as_str());
    let hi = lo + v[lo..].partition_point(|(_, u)| u.as_str() == uri.as_str());
    &v[lo..hi]
}

/// Leading dot count and components of a dotted module (`..a.b` → 2, [a, b]).
fn split_module(module: &str) -> (usize, Vec<&str>) {
    let dots = module.chars().take_while(|c| *c == '.').count();
    let rest = module[dots..]
        .split('.')
        .filter(|s| !s.is_empty())
        .collect();
    (dots, rest)
}

fn parts_end_with(comps: &[String], wanted: &[&str]) -> bool {
    comps.len() >= wanted.len()
        && comps[comps.len() - wanted.len()..]
            .iter()
            .zip(wanted)
            .all(|(a, b)| a == b)
}

/// Components before the first place where `wanted` occurs as a contiguous run (the end
/// preferred): the source root the absolute module `wanted` implies for this file.
fn implied_root<'a>(comps: &'a [String], wanted: &[&str]) -> Option<&'a [String]> {
    if wanted.is_empty() || comps.len() < wanted.len() {
        return None;
    }
    if parts_end_with(comps, wanted) {
        return Some(&comps[..comps.len() - wanted.len()]);
    }
    (0..=comps.len() - wanted.len())
        .find(|&i| {
            comps[i..i + wanted.len()]
                .iter()
                .zip(wanted)
                .all(|(a, b)| a == b)
        })
        .map(|i| &comps[..i])
}

fn common_prefix(a: &[String], b: &[String]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x == y).count()
}

/// Components of the package a relative module (`dots` leading dots, then `rest`) names,
/// starting in the importing file's package.
fn relative_base(from: &ModInfo, dots: usize, rest: &[&str]) -> Option<Vec<String>> {
    let keep = from.dir.len().checked_sub(dots.saturating_sub(1))?;
    let mut base = from.dir[..keep].to_vec();
    base.extend(rest.iter().map(|s| (*s).to_owned()));
    Some(base)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ModuleMatch {
    No,
    /// `decl` lives inside the package the module names.
    Package,
    /// The module names `decl` itself.
    Exact,
}

/// Could `module` (a dotted `from <module> import …` path, possibly relative to `from`)
/// denote `decl` or a package containing it? Absolute modules match any contiguous run of
/// path components, so source roots (`src/`) don't matter.
fn module_match_info(module: &str, from: &ModInfo, decl: &ModInfo) -> ModuleMatch {
    let (dots, rest) = split_module(module);
    if dots == 0 {
        if rest.is_empty() {
            return ModuleMatch::No;
        }
        return if parts_end_with(&decl.comps, &rest) {
            ModuleMatch::Exact
        } else if implied_root(&decl.comps, &rest).is_some() {
            ModuleMatch::Package
        } else {
            ModuleMatch::No
        };
    }
    let Some(base) = relative_base(from, dots, &rest) else {
        return ModuleMatch::No;
    };
    if decl.comps == base {
        ModuleMatch::Exact
    } else if decl.comps.starts_with(&base) {
        ModuleMatch::Package
    } else {
        ModuleMatch::No
    }
}

fn module_match(module: &str, from: &Uri, decl: &Uri) -> ModuleMatch {
    module_match_info(
        module,
        &mod_info(from.path().as_str()),
        &mod_info(decl.path().as_str()),
    )
}

/// Does `from`'s `module` name exactly the file `decl` (not just a package holding it)?
pub(crate) fn module_names_file(module: &str, from: &Uri, decl: &Uri) -> bool {
    module_match(module, from, decl) == ModuleMatch::Exact
}

fn module_matches_file(module: &str, from: &Uri, decl: &Uri) -> bool {
    module_match(module, from, decl) != ModuleMatch::No
}

/// Join path segments, collapsing any doubled `//` at joins (REQ-ROUTE-04).
fn join_path_segments(segments: &[String]) -> String {
    let mut result = String::new();
    for seg in segments {
        if result.is_empty() {
            result.push_str(seg);
        } else if result.ends_with('/') && seg.starts_with('/') {
            result.push_str(&seg[1..]);
        } else if !result.ends_with('/') && !seg.starts_with('/') {
            result.push('/');
            result.push_str(seg);
        } else {
            result.push_str(seg);
        }
    }
    result
}

// ── Path parameter extraction ─────────────────────────────────────────────────
// (also registered in util.rs)

// ── Env index ────────────────────────────────────────────────────────────────

fn build_env_index(state: &WorkspaceState) -> HashMap<String, EnvEntry> {
    let mut index: HashMap<String, EnvEntry> = HashMap::new();

    // Sort by URI for deterministic first-wins precedence (mirrors template_index behaviour)
    let mut entries: Vec<_> = state.env_file_entries.iter().collect();
    entries.sort_by(|a, b| a.key().as_str().cmp(b.key().as_str()));

    for entry in entries {
        let uri = entry.key();
        let dotenv_entries = entry.value();
        for (key, new_entry) in crate::parsing::dotenv::into_env_entries(dotenv_entries, uri) {
            index
                .entry(key)
                .and_modify(|existing| existing.locations.extend(new_entry.locations.clone()))
                .or_insert(new_entry);
        }
    }

    // Build a cross-file map of settings class name → (uri, decl) for inheritance resolution.
    let class_map: HashMap<String, (String, SettingsClassDecl)> = state
        .file_facts
        .iter()
        .flat_map(|entry| {
            let uri = entry.key().as_str().to_owned();
            entry
                .value()
                .settings_classes
                .iter()
                .map(|cls| (cls.class_name.clone(), (uri.clone(), cls.clone())))
                .collect::<Vec<_>>()
        })
        .collect();

    // For each settings class, collect own + inherited fields (cycle-safe) and index by env key.
    for class_name in class_map.keys() {
        let mut visited = std::collections::HashSet::new();
        for (uri_str, field) in collect_settings_fields(class_name, &class_map, &mut visited) {
            let Some(key) = &field.env_key else { continue };
            let Ok(field_uri) = uri_str.parse::<Uri>() else {
                continue;
            };
            let new_entry = EnvEntry {
                value: String::new(),
                locations: vec![Location {
                    uri: field_uri,
                    range: field.range,
                }],
                from_process_env: false,
            };
            index
                .entry(key.clone())
                .and_modify(|e| {
                    if !e.locations.iter().any(|l| {
                        l.range == new_entry.locations[0].range
                            && l.uri == new_entry.locations[0].uri
                    }) {
                        e.locations.extend(new_entry.locations.clone());
                    }
                })
                .or_insert(new_entry);
        }
    }

    index
}

/// Recursively collect fields from a settings class and its recognized superclasses.
/// `visited` prevents cycles in the inheritance graph.
fn collect_settings_fields(
    class_name: &str,
    class_map: &HashMap<String, (String, SettingsClassDecl)>,
    visited: &mut std::collections::HashSet<String>,
) -> Vec<(String, SettingsField)> {
    if !visited.insert(class_name.to_owned()) {
        return vec![];
    }
    let Some((uri_str, cls)) = class_map.get(class_name) else {
        return vec![];
    };
    let mut fields: Vec<(String, SettingsField)> = cls
        .fields
        .iter()
        .map(|f| (uri_str.clone(), f.clone()))
        .collect();
    for parent in &cls.superclass_names {
        fields.extend(collect_settings_fields(parent, class_map, visited));
    }
    fields
}

// ── Middleware class index ────────────────────────────────────────────────────

fn build_middleware_classes(state: &WorkspaceState) -> HashMap<String, Vec<MwInit>> {
    let mut index: HashMap<String, Vec<MwInit>> = HashMap::new();

    for entry in state.file_facts.iter() {
        let facts = entry.value();
        for cls in &facts.mw_classes {
            index
                .entry(cls.class_name.clone())
                .or_default()
                .push(MwInit {
                    location: Location {
                        uri: facts.uri.clone(),
                        range: cls.range,
                    },
                    kwargs: cls.kwargs.clone(),
                });
        }
    }

    for (class_name, kwargs) in crate::parsing::middleware::STOCK_MIDDLEWARE {
        if !index.contains_key(*class_name)
            && let Ok(sentinel_uri) = "file:///builtins/starlette".parse::<Uri>()
        {
            index
                .entry(class_name.to_string())
                .or_default()
                .push(MwInit {
                    location: Location {
                        uri: sentinel_uri,
                        range: Default::default(),
                    },
                    kwargs: kwargs
                        .iter()
                        .map(|(name, detail)| MwKwarg {
                            name: name.to_string(),
                            detail: Some(detail.to_string()),
                        })
                        .collect(),
                });
        }
    }

    index
}

// ── Dep graph ────────────────────────────────────────────────────────────────

/// Build the bidirectional dependency graph (REQ-DI-02, REQ-IDX-04).
///
/// Name resolution is local-first then unique-workspace: if a name resolves to
/// exactly one definition in the workspace, that definition is used. Ambiguous
/// names (multiple definitions) and names not found in the workspace produce no
/// edge (P4 — unbindable names are silent).
fn build_dep_graph(state: &WorkspaceState) -> DepGraph {
    // Step 1: Build name → Vec<NodeId> index across the whole workspace.
    let mut def_index: HashMap<String, Vec<NodeId>> = HashMap::new();
    for entry in state.file_facts.iter() {
        let facts = entry.value();
        for def in &facts.dep_defs {
            def_index
                .entry(def.name.clone())
                .or_default()
                .push(def.node_id.clone());
        }
    }

    let mut uses: HashMap<NodeId, Vec<NodeId>> = HashMap::new();
    let mut used_by: HashMap<NodeId, Vec<NodeId>> = HashMap::new();

    for entry in state.file_facts.iter() {
        let facts = entry.value();

        for dep_ref in &facts.dep_refs {
            if dep_ref.name.is_empty() {
                continue;
            }
            let callee_id = match resolve_def(&dep_ref.name, &facts.uri, &def_index) {
                Some(id) => id,
                None => continue,
            };

            // Find the caller: prefer the precise NodeId emitted by the parser;
            // fall back to first-name-match for DepRefs constructed without it.
            let caller_id = if let Some(id) = dep_ref.caller_node_id.clone() {
                Some(id)
            } else {
                match &dep_ref.containing_func {
                    Some(fname) => facts
                        .dep_defs
                        .iter()
                        .find(|d| d.name == *fname)
                        .map(|d| d.node_id.clone()),
                    None => None,
                }
            };

            let caller_id = match caller_id {
                Some(id) => id,
                None => continue, // module-scope Depends or caller not found
            };

            uses.entry(caller_id.clone())
                .or_default()
                .push(callee_id.clone());
            used_by.entry(callee_id).or_default().push(caller_id);
        }
    }

    // Dedup edges — multiple Depends(same_fn) in one function would otherwise
    // insert the same target NodeId more than once.
    for v in uses.values_mut() {
        let mut seen = std::collections::HashSet::new();
        v.retain(|id| seen.insert(id.clone()));
    }
    for v in used_by.values_mut() {
        let mut seen = std::collections::HashSet::new();
        v.retain(|id| seen.insert(id.clone()));
    }

    // Build override_sites: dep NodeId → locations where it is overridden (REQ-DI-05)
    let mut override_sites: HashMap<NodeId, Vec<Location>> = HashMap::new();
    for entry in state.file_facts.iter() {
        let facts = entry.value();
        for site in &facts.override_sites {
            if let Some(node_id) = resolve_def(&site.name, &facts.uri, &def_index) {
                override_sites.entry(node_id).or_default().push(Location {
                    uri: facts.uri.clone(),
                    range: site.range,
                });
            }
        }
    }

    DepGraph {
        uses,
        used_by,
        override_sites,
    }
}

// ── Cycle detection (Tarjan's SCC) ───────────────────────────────────────────

/// Compute a map of cycle-member NodeId → ordered cycle (REQ-DI-04).
/// Only SCCs of size > 1 or self-loops are included.
pub fn build_cycle_map(dep_graph: &DepGraph) -> HashMap<NodeId, Vec<NodeId>> {
    let sccs = tarjan_sccs(&dep_graph.uses);
    let mut map = HashMap::new();
    for scc in sccs {
        for node in &scc {
            map.insert(node.clone(), scc.clone());
        }
    }
    map
}

fn tarjan_sccs(uses: &HashMap<NodeId, Vec<NodeId>>) -> Vec<Vec<NodeId>> {
    let mut state = TarjanState::default();
    // Visit all nodes that appear as sources or targets
    let all_nodes: std::collections::HashSet<&NodeId> =
        uses.keys().chain(uses.values().flatten()).collect();
    for node in all_nodes {
        if !state.indices.contains_key(node) {
            tarjan_visit(node, uses, &mut state);
        }
    }
    // Keep only cycles: SCCs of size > 1 or self-loops
    state
        .sccs
        .into_iter()
        .filter(|scc| {
            scc.len() > 1
                || uses
                    .get(&scc[0])
                    .map(|ns| ns.contains(&scc[0]))
                    .unwrap_or(false)
        })
        .collect()
}

#[derive(Default)]
struct TarjanState {
    counter: usize,
    stack: Vec<NodeId>,
    on_stack: std::collections::HashSet<NodeId>,
    indices: HashMap<NodeId, usize>,
    lowlinks: HashMap<NodeId, usize>,
    sccs: Vec<Vec<NodeId>>,
}

fn tarjan_visit(start: &NodeId, uses: &HashMap<NodeId, Vec<NodeId>>, s: &mut TarjanState) {
    struct Frame {
        v: NodeId,
        neighbors: Vec<NodeId>,
        ni: usize,
    }

    s.indices.insert(start.clone(), s.counter);
    s.lowlinks.insert(start.clone(), s.counter);
    s.counter += 1;
    s.stack.push(start.clone());
    s.on_stack.insert(start.clone());
    let mut work: Vec<Frame> = vec![Frame {
        neighbors: uses.get(start).cloned().unwrap_or_default(),
        v: start.clone(),
        ni: 0,
    }];

    loop {
        let step = match work.last_mut() {
            None => break,
            Some(frame) => {
                let v = frame.v.clone();
                if frame.ni < frame.neighbors.len() {
                    let w = frame.neighbors[frame.ni].clone();
                    frame.ni += 1;
                    (v, Some(w))
                } else {
                    (v, None)
                }
            }
        };
        match step {
            (v, Some(w)) => {
                if !s.indices.contains_key(&w) {
                    s.indices.insert(w.clone(), s.counter);
                    s.lowlinks.insert(w.clone(), s.counter);
                    s.counter += 1;
                    s.stack.push(w.clone());
                    s.on_stack.insert(w.clone());
                    work.push(Frame {
                        neighbors: uses.get(&w).cloned().unwrap_or_default(),
                        v: w,
                        ni: 0,
                    });
                } else if s.on_stack.contains(&w) {
                    let w_idx = s.indices[&w];
                    let v_ll = s.lowlinks[&v];
                    s.lowlinks.insert(v, v_ll.min(w_idx));
                }
            }
            (v, None) => {
                work.pop();
                if s.lowlinks[&v] == s.indices[&v] {
                    let mut scc = vec![];
                    loop {
                        let w = s.stack.pop().expect("Tarjan stack non-empty");
                        s.on_stack.remove(&w);
                        scc.push(w.clone());
                        if w == v {
                            break;
                        }
                    }
                    s.sccs.push(scc);
                }
                if let Some(parent) = work.last_mut() {
                    let v_ll = s.lowlinks[&v];
                    let p_ll = s.lowlinks[&parent.v];
                    s.lowlinks.insert(parent.v.clone(), p_ll.min(v_ll));
                }
            }
        }
    }
}

/// Resolve a dep name to a single NodeId: local file first, then unique workspace match.
fn resolve_def(
    name: &str,
    file_uri: &tower_lsp_server::ls_types::Uri,
    def_index: &HashMap<String, Vec<NodeId>>,
) -> Option<NodeId> {
    let candidates = def_index.get(name)?;

    // Local file takes priority.
    let local: Vec<_> = candidates.iter().filter(|id| &id.uri == file_uri).collect();
    if local.len() == 1 {
        return Some(local[0].clone());
    }

    // Fall back to unique workspace-wide match.
    if candidates.len() == 1 {
        return Some(candidates[0].clone());
    }

    // Ambiguous — no edge (P4).
    None
}

// ── Path trie (REQ-IDX-03) ───────────────────────────────────────────────────

/// Build a path trie from all resolved routes (REQ-IDX-03).
fn build_path_trie(route_index: &HashMap<RouteId, Vec<RouteRecord>>) -> PathTrie {
    let mut trie = PathTrie::default();
    for (id, records) in route_index {
        for record in records {
            if let ResolvedPath::Resolved(path) = &record.resolved_path {
                let segs = path_segments(path);
                trie_insert(&mut trie.root, &segs, id.clone());
            }
        }
    }
    trie
}

/// Insert a route at the path described by `segments`.
fn trie_insert(node: &mut TrieNode, segments: &[&str], id: RouteId) {
    if segments.is_empty() {
        node.routes.push(id);
        return;
    }
    let seg = segments[0];
    let rest = &segments[1..];

    if seg.starts_with('{') && seg.ends_with('}') {
        let inner = &seg[1..seg.len() - 1];
        if inner.ends_with(":path") {
            // {name:path} is a multi-segment wildcard; Starlette requires it to be
            // the last segment in a pattern, so rest is normally empty.
            let name = inner.strip_suffix(":path").unwrap_or(inner).to_owned();
            let (_, child) = node
                .path_param
                .get_or_insert_with(|| (name, Box::new(TrieNode::default())));
            trie_insert(child, rest, id);
        } else {
            // All single-segment wildcards ({id}, {id:int}, {id:uuid}, etc.) share
            // one param slot per trie level — the name is retained from first insert;
            // subsequent routes at the same level reuse the same child node (correct
            // for matching since param names are irrelevant for path matching).
            let name = inner.split(':').next().unwrap_or(inner).to_owned();
            let (_, child) = node
                .param
                .get_or_insert_with(|| (name, Box::new(TrieNode::default())));
            trie_insert(child, rest, id);
        }
    } else {
        let child = node.literal.entry(seg.to_owned()).or_default();
        trie_insert(child, rest, id);
    }
}

/// Concrete-path lookup: returns all route IDs whose resolved path matches
/// `segments`. `{param}` matches any single non-empty segment; `{p:path}`
/// matches any number of remaining segments (REQ-IDX-03).
fn trie_lookup(node: &TrieNode, segments: &[&str]) -> Vec<RouteId> {
    if segments.is_empty() {
        return node.routes.clone();
    }
    let seg = segments[0];
    let rest = &segments[1..];
    let mut matches = vec![];

    // Literal (including the trailing-slash empty-string segment)
    if let Some(child) = node.literal.get(seg) {
        matches.extend(trie_lookup(child, rest));
    }
    // Param only matches non-empty segments
    if !seg.is_empty() {
        if let Some((_, child)) = &node.param {
            matches.extend(trie_lookup(child, rest));
        }
        // path_param consumes this segment and all remaining
        if let Some((_, child)) = &node.path_param {
            matches.extend(child.routes.clone());
        }
    }

    matches
}

/// Split a URL path into trie segments. Strips query string, removes the
/// leading empty string from the leading `/`, but preserves the trailing
/// empty string that encodes a trailing slash (REQ-TLINK-02).
fn path_segments(path: &str) -> Vec<&str> {
    let path = path.split('?').next().unwrap_or(path);
    let mut segs: Vec<&str> = path.split('/').collect();
    if segs.first().copied() == Some("") {
        segs.remove(0);
    }
    segs
}

// ── Test refs index (REQ-TLINK-02) ───────────────────────────────────────────

/// Outcome of matching one client call against the routes.
enum ClientMatch {
    Linked(Vec<RouteId>),
    /// The path is too dynamic to say which route (or whether any) it hits: never reported
    /// as unmatched (REQ-TLINK-03/04).
    Ambiguous,
    Unmatched,
}

type TestRefs = (HashMap<RouteId, Vec<ClientCallSite>>, HashSet<(Uri, Range)>);

/// Match all `ClientCall` facts against the path trie and build the `test_refs` index
/// (route → list of call sites) plus the set of ambiguous call sites `(file, call range)`.
fn build_test_refs(
    state: &WorkspaceState,
    trie: &PathTrie,
    route_index: &HashMap<RouteId, Vec<RouteRecord>>,
) -> TestRefs {
    let mut test_refs: HashMap<RouteId, Vec<ClientCallSite>> = HashMap::new();
    let mut ambiguous: HashSet<(Uri, Range)> = HashSet::new();

    for entry in state.file_facts.iter() {
        let facts = entry.value();
        let file_uri = entry.key();

        for call in &facts.client_calls {
            let mut matched_ids = match match_client_call(trie, route_index, call) {
                ClientMatch::Linked(ids) => ids,
                ClientMatch::Ambiguous => {
                    ambiguous.insert((file_uri.clone(), call.range));
                    continue;
                }
                ClientMatch::Unmatched => continue,
            };
            matched_ids.sort();
            matched_ids.dedup();
            let site = ClientCallSite {
                method: call.method.clone(),
                path: call.path.clone(),
                location: Location {
                    uri: file_uri.clone(),
                    range: call.range,
                },
            };
            for id in matched_ids {
                test_refs.entry(id).or_default().push(site.clone());
            }
        }
    }

    (test_refs, ambiguous)
}

fn match_client_call(
    trie: &PathTrie,
    route_index: &HashMap<RouteId, Vec<RouteRecord>>,
    call: &ClientCall,
) -> ClientMatch {
    let ids = if let Some(segments) = &call.fstring_segments {
        if fstring_is_ambiguous(segments) {
            return ClientMatch::Ambiguous;
        }
        // REQ-TLINK-03: segment-by-segment matching — link only when exactly one route matches.
        let ids = match_fstring_segments(route_index, segments, &call.method);
        if ids.len() > 1 {
            return ClientMatch::Ambiguous;
        }
        ids
    } else if call.is_prefix {
        if call.path.is_empty() {
            return ClientMatch::Ambiguous;
        }
        match_prefix(route_index, &call.path, &call.method, call.path_depth)
    } else {
        match_call(trie, route_index, &call.path, &call.method)
    };
    if ids.is_empty() {
        ClientMatch::Unmatched
    } else {
        ClientMatch::Linked(ids)
    }
}

/// Look up matching route IDs for a client call path + method.
/// Tries exact path first, then a slash-insensitive retry (REQ-TLINK-02).
fn match_call(
    trie: &PathTrie,
    route_index: &HashMap<RouteId, Vec<RouteRecord>>,
    path: &str,
    method: &crate::state::Method,
) -> Vec<RouteId> {
    let segs = path_segments(path);
    let mut ids = filter_by_method(trie_lookup(&trie.root, &segs), route_index, method);

    if ids.is_empty() {
        // Slash-insensitive retry: toggle trailing slash.
        // Strip query string first so ?q=foo doesn't interfere with slash detection.
        let path_no_query = path.split('?').next().unwrap_or(path);
        let alt: String = if path_no_query.ends_with('/') {
            path_no_query.trim_end_matches('/').to_owned()
        } else {
            format!("{}/", path_no_query)
        };
        let alt_segs = path_segments(&alt);
        ids = filter_by_method(trie_lookup(&trie.root, &alt_segs), route_index, method);
    }

    ids
}

/// Find route IDs whose resolved path starts with `prefix` and match `method`.
/// When `path_depth` is provided, further filters to routes with the same segment count,
/// disambiguating cases like `/v1/projects/{}/documents` vs `/v1/projects/{}/installers/{}`.
fn match_prefix(
    route_index: &HashMap<RouteId, Vec<RouteRecord>>,
    prefix: &str,
    method: &crate::state::Method,
    path_depth: Option<usize>,
) -> Vec<RouteId> {
    if prefix.is_empty() {
        return vec![];
    }
    route_index
        .iter()
        .filter(|(_, records)| {
            records.iter().any(|rec| {
                &rec.method == method
                    && matches!(&rec.resolved_path, ResolvedPath::Resolved(path)
                    if path.starts_with(prefix)
                        && path_depth.is_none_or(|expected| {
                            path.trim_end_matches('/').split('/').count() == expected
                        }))
            })
        })
        .map(|(id, _)| id.clone())
        .collect()
}

/// Marks an interpolated expression inside an f-string pattern token.
const WC_SENTINEL: &str = "\x00";

/// Path pattern of an f-string call as `/`-separated tokens (leading `/` dropped, query
/// string removed); interpolations are [`WC_SENTINEL`]. A trailing `/` is a final `""` token.
fn fstring_pattern(fstring_segments: &[FStringSegment]) -> Vec<String> {
    let mut combined = String::new();
    for seg in fstring_segments {
        match seg {
            FStringSegment::Literal(s) => combined.push_str(s),
            FStringSegment::Wildcard => combined.push_str(WC_SENTINEL),
        }
    }
    let path = combined.split('?').next().unwrap_or_default();
    let mut tokens: Vec<String> = path.split('/').map(str::to_owned).collect();
    if tokens.first().is_some_and(String::is_empty) {
        tokens.remove(0);
    }
    tokens
}

/// An f-string whose first path segment is (partly) dynamic — `f"{base}/items"`,
/// `f"/{'users'}/{id}"`, `f"{url}"` — says nothing about which route it targets.
fn fstring_is_ambiguous(fstring_segments: &[FStringSegment]) -> bool {
    fstring_pattern(fstring_segments)
        .first()
        .is_none_or(|first| first.contains(WC_SENTINEL))
}

/// Does one f-string pattern token match one route segment? A bare interpolation matches
/// any segment that is not a `{name:path}` param; a token mixing literal text and
/// interpolations (`item_{n}`) matches a `{param}` segment or a literal with that shape.
fn segment_matches(pattern: &str, route_seg: &str) -> bool {
    if !pattern.contains(WC_SENTINEL) {
        return pattern == route_seg;
    }
    let is_param = route_seg.starts_with('{') && route_seg.ends_with('}');
    if is_param || pattern == WC_SENTINEL {
        return !route_seg.contains(":path");
    }
    let parts: Vec<&str> = pattern.split(WC_SENTINEL).collect();
    let (Some(first), Some(last)) = (parts.first(), parts.last()) else {
        return false;
    };
    let Some(mut rest) = route_seg.strip_prefix(first) else {
        return false;
    };
    for mid in &parts[1..parts.len() - 1] {
        match rest.find(mid) {
            Some(i) => rest = &rest[i + mid.len()..],
            None => return false,
        }
    }
    rest.ends_with(last)
}

/// Routes whose resolved path matches the token `pattern` (method-filtered).
fn match_pattern(
    route_index: &HashMap<RouteId, Vec<RouteRecord>>,
    pattern: &[String],
    method: &crate::state::Method,
) -> Vec<RouteId> {
    let mut ids: Vec<RouteId> = route_index
        .iter()
        .filter(|(_, records)| {
            records.iter().any(|rec| {
                let ResolvedPath::Resolved(path) = &rec.resolved_path else {
                    return false;
                };
                let route_segs = path_segments(path);
                &rec.method == method
                    && pattern.len() == route_segs.len()
                    && pattern
                        .iter()
                        .zip(route_segs.iter())
                        .all(|(p, r)| segment_matches(p, r))
            })
        })
        .map(|(id, _)| id.clone())
        .collect();
    ids.sort();
    ids
}

/// Match f-string paths against all routes using segment-by-segment comparison (REQ-TLINK-03).
/// A `Literal` segment must match exactly; a `Wildcard` matches any single path segment that is
/// NOT a `{name:path}` multi-segment param (which spans an unknown number of segments). The
/// query string is ignored and, when nothing matches, the trailing slash is toggled.
/// Returns all route IDs whose resolved path satisfies the full pattern.
fn match_fstring_segments(
    route_index: &HashMap<RouteId, Vec<RouteRecord>>,
    fstring_segments: &[FStringSegment],
    method: &crate::state::Method,
) -> Vec<RouteId> {
    let mut pattern = fstring_pattern(fstring_segments);
    let ids = match_pattern(route_index, &pattern, method);
    if !ids.is_empty() {
        return ids;
    }
    if pattern.last().is_some_and(String::is_empty) {
        pattern.pop();
    } else {
        pattern.push(String::new());
    }
    match_pattern(route_index, &pattern, method)
}

fn filter_by_method(
    ids: Vec<RouteId>,
    route_index: &HashMap<RouteId, Vec<RouteRecord>>,
    method: &crate::state::Method,
) -> Vec<RouteId> {
    ids.into_iter()
        .filter(|id| {
            route_index
                .get(id)
                .is_some_and(|recs| recs.iter().any(|rec| &rec.method == method))
        })
        .collect()
}

// ── Unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    #[test]
    fn join_path_no_double_slash() {
        assert_eq!(
            join_path_segments(&["/api".into(), "/books".into(), "/{id}".into()]),
            "/api/books/{id}"
        );
    }

    #[test]
    fn join_path_empty_segments_skipped() {
        assert_eq!(
            join_path_segments(&["".into(), "/books".into(), "/".into()]),
            "/books/"
        );
    }

    #[test]
    fn join_path_trailing_slash_preserved() {
        // Trailing slash is significant (REQ-ROUTE-04)
        assert_eq!(
            join_path_segments(&["/api".into(), "/books".into(), "/".into()]),
            "/api/books/"
        );
    }

    #[test]
    fn join_path_collapse_double_slash() {
        // "/api/" + "/books" → "/api/books"
        assert_eq!(
            join_path_segments(&["/api/".into(), "/books".into()]),
            "/api/books"
        );
    }

    fn make_fx(
        routers: &[(&str, &str)], // (name, prefix)
        apps: &[&str],
        includes: &[(&str, &str, &str)], // (target, prefix, app_name)
    ) -> Fx {
        let mut fx = Fx::default();
        for &(name, prefix) in routers {
            fx = fx.router(name, prefix, "file:///app/router.py");
        }
        for &app in apps {
            fx = fx.app(app, "file:///app/main.py");
        }
        for &(target, prefix, app_name) in includes {
            fx = fx.include(target, prefix, app_name, "file:///app/main.py");
            // `from router import <target>`: main.py reaches the routers through an import.
            if routers.iter().any(|&(name, _)| name == target) {
                fx = fx.import("file:///app/main.py", target, "router");
            }
        }
        fx
    }

    fn make_ctx(
        routers: &[(&str, &str)],
        apps: &[&str],
        includes: &[(&str, &str, &str)],
    ) -> LinkContext {
        make_fx(routers, apps, includes).build()
    }

    /// Resolved paths of a route on `object` declared in `/app/router.py`.
    fn route_paths(ctx: &LinkContext, object: &str, path: &str) -> Vec<ResolvedPath> {
        paths(ctx, "file:///app/router.py", object, path)
    }

    #[test]
    fn single_mount_resolves() {
        let ctx = make_ctx(
            &[("router", "/books")],
            &["app"],
            &[("router", "/v1", "app")],
        );
        let paths = route_paths(&ctx, "router", "/{id}");
        assert_eq!(paths.len(), 1);
        assert!(matches!(&paths[0], ResolvedPath::Resolved(p) if p == "/v1/books/{id}"));
    }

    #[test]
    fn multiple_mounts_produce_multiple_records() {
        // Same router included at /v1 and /v2
        let ctx = make_ctx(
            &[("router", "/books")],
            &["app"],
            &[("router", "/v1", "app"), ("router", "/v2", "app")],
        );
        let paths = route_paths(&ctx, "router", "/{id}");
        assert_eq!(paths.len(), 2);
        let resolved: Vec<_> = paths
            .iter()
            .filter_map(|p| {
                if let ResolvedPath::Resolved(s) = p {
                    Some(s.as_str())
                } else {
                    None
                }
            })
            .collect();
        assert!(resolved.contains(&"/v1/books/{id}"));
        assert!(resolved.contains(&"/v2/books/{id}"));
    }

    #[test]
    fn multi_mount_paths_contain_both_prefixes() {
        // Verifies that both mount points are present; no path is silently dropped.
        // This is a determinism guard: previously only includes[0] was followed.
        let ctx = make_ctx(
            &[("router", "")], // no router-level prefix
            &["app"],
            &[("router", "/v1", "app"), ("router", "/v2", "app")],
        );
        let paths = route_paths(&ctx, "router", "/items");
        assert_eq!(paths.len(), 2, "both mount points must produce a record");
        let strs: Vec<&str> = paths
            .iter()
            .filter_map(|p| {
                if let ResolvedPath::Resolved(s) = p {
                    Some(s.as_str())
                } else {
                    None
                }
            })
            .collect();
        assert!(strs.contains(&"/v1/items"), "/v1 mount should resolve");
        assert!(strs.contains(&"/v2/items"), "/v2 mount should resolve");
    }

    #[test]
    fn trailing_slash_preserved() {
        let ctx = make_ctx(
            &[("router", "/books/")],
            &["app"],
            &[("router", "/api", "app")],
        );
        let paths = route_paths(&ctx, "router", "/");
        assert_eq!(paths.len(), 1);
        assert!(matches!(&paths[0], ResolvedPath::Resolved(p) if p == "/api/books/"));
    }

    // ── dep_graph helpers ─────────────────────────────────────────────────────

    fn make_def_index(defs: &[(&str, &str)]) -> HashMap<String, Vec<NodeId>> {
        let mut index: HashMap<String, Vec<NodeId>> = HashMap::new();
        for &(name, uri_str) in defs {
            let uri: Uri = uri_str.parse().unwrap();
            let node_id = NodeId {
                uri,
                range: Default::default(),
            };
            index.entry(name.to_owned()).or_default().push(node_id);
        }
        index
    }

    // ── SCC / cycle tests ─────────────────────────────────────────────────────

    fn make_node(uri_str: &str) -> NodeId {
        NodeId {
            uri: uri_str.parse().unwrap(),
            range: Default::default(),
        }
    }

    fn make_uses(pairs: &[(&str, &str)]) -> HashMap<NodeId, Vec<NodeId>> {
        let mut map: HashMap<NodeId, Vec<NodeId>> = HashMap::new();
        for &(from, to) in pairs {
            map.entry(make_node(from)).or_default().push(make_node(to));
        }
        map
    }

    #[test]
    fn scc_no_cycle() {
        // A → B, no cycle
        let uses = make_uses(&[("file:///a.py", "file:///b.py")]);
        let sccs = tarjan_sccs(&uses);
        assert!(sccs.is_empty(), "no cycle expected");
    }

    #[test]
    fn scc_self_loop() {
        let uses = make_uses(&[("file:///a.py", "file:///a.py")]);
        let sccs = tarjan_sccs(&uses);
        assert_eq!(sccs.len(), 1);
        assert_eq!(sccs[0].len(), 1);
    }

    #[test]
    fn scc_two_node_cycle() {
        // A → B → A
        let uses = make_uses(&[
            ("file:///a.py", "file:///b.py"),
            ("file:///b.py", "file:///a.py"),
        ]);
        let sccs = tarjan_sccs(&uses);
        assert_eq!(sccs.len(), 1);
        assert_eq!(sccs[0].len(), 2);
        let sccs_flat: std::collections::HashSet<NodeId> = sccs.into_iter().flatten().collect();
        assert!(sccs_flat.contains(&make_node("file:///a.py")));
        assert!(sccs_flat.contains(&make_node("file:///b.py")));
    }

    #[test]
    fn scc_three_node_cycle() {
        // A → B → C → A
        let uses = make_uses(&[
            ("file:///a.py", "file:///b.py"),
            ("file:///b.py", "file:///c.py"),
            ("file:///c.py", "file:///a.py"),
        ]);
        let sccs = tarjan_sccs(&uses);
        assert_eq!(sccs.len(), 1);
        assert_eq!(sccs[0].len(), 3);
    }

    #[test]
    fn scc_deep_linear_chain_no_stack_overflow() {
        // Build a chain of 10_000 nodes: n0 → n1 → … → n9999.
        // Recursive Tarjan would overflow; iterative should complete without panic.
        let mut pairs: Vec<(String, String)> = Vec::with_capacity(9_999);
        for i in 0..9_999usize {
            pairs.push((format!("file:///n{i}.py"), format!("file:///n{}.py", i + 1)));
        }
        let pair_refs: Vec<(&str, &str)> = pairs
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        let uses = make_uses(&pair_refs);
        let sccs = tarjan_sccs(&uses);
        assert!(sccs.is_empty(), "linear chain has no cycles");
    }

    #[test]
    fn scc_cycle_map_covers_all_members() {
        let uses = make_uses(&[
            ("file:///a.py", "file:///b.py"),
            ("file:///b.py", "file:///a.py"),
        ]);
        let dep_graph = DepGraph {
            uses,
            ..Default::default()
        };
        let cycle_map = build_cycle_map(&dep_graph);
        assert!(cycle_map.contains_key(&make_node("file:///a.py")));
        assert!(cycle_map.contains_key(&make_node("file:///b.py")));
    }

    #[test]
    fn override_sites_populated_from_file_facts() {
        // Verify build_dep_graph maps override sites to the correct NodeId
        let uri_app: Uri = "file:///app.py".parse().unwrap();
        let uri_test: Uri = "file:///tests/conftest.py".parse().unwrap();
        use crate::state::{DepDef, FileFacts, OverrideSite};
        use tower_lsp_server::ls_types::Position;

        let def_range = tower_lsp_server::ls_types::Range {
            start: Position::new(1, 4),
            end: Position::new(1, 10),
        };
        let override_range = tower_lsp_server::ls_types::Range {
            start: Position::new(5, 20),
            end: Position::new(5, 26),
        };

        let mut facts_app = FileFacts::new(uri_app.clone());
        facts_app.dep_defs.push(DepDef {
            is_class: false,
            name: "get_db".to_owned(),
            node_id: NodeId {
                uri: uri_app.clone(),
                range: def_range,
            },
            has_yield: true,
            param_names: vec![],
        });

        let mut facts_test = FileFacts::new(uri_test.clone());
        facts_test.override_sites.push(OverrideSite {
            name: "get_db".to_owned(),
            range: override_range,
        });

        // Use WorkspaceState directly
        let state = crate::state::WorkspaceState::new(
            crate::config::ResolvedConfig::default_for_root(std::path::PathBuf::from("/tmp")),
        );
        state.file_facts.insert(uri_app.clone(), facts_app);
        state.file_facts.insert(uri_test.clone(), facts_test);

        let dep_graph = build_dep_graph(&state);
        let def_node = NodeId {
            uri: uri_app.clone(),
            range: def_range,
        };
        assert!(dep_graph.override_sites.contains_key(&def_node));
        let sites = &dep_graph.override_sites[&def_node];
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0].uri, uri_test);
        assert_eq!(sites[0].range, override_range);
    }

    #[test]
    fn resolve_def_local_first() {
        let uri_a: Uri = "file:///a.py".parse().unwrap();
        let index = make_def_index(&[("get_db", "file:///a.py"), ("get_db", "file:///b.py")]);
        let result = resolve_def("get_db", &uri_a, &index).unwrap();
        assert_eq!(result.uri, uri_a);
    }

    #[test]
    fn resolve_def_unique_workspace_fallback() {
        let uri_a: Uri = "file:///a.py".parse().unwrap();
        let index = make_def_index(&[("get_db", "file:///b.py")]);
        let result = resolve_def("get_db", &uri_a, &index).unwrap();
        assert_eq!(result.uri, "file:///b.py".parse::<Uri>().unwrap());
    }

    #[test]
    fn resolve_def_ambiguous_returns_none() {
        let uri_a: Uri = "file:///a.py".parse().unwrap();
        let index = make_def_index(&[("get_db", "file:///b.py"), ("get_db", "file:///c.py")]);
        assert!(resolve_def("get_db", &uri_a, &index).is_none());
    }

    #[test]
    fn resolve_def_not_found_returns_none() {
        let uri_a: Uri = "file:///a.py".parse().unwrap();
        let index: HashMap<String, Vec<NodeId>> = HashMap::new();
        assert!(resolve_def("missing", &uri_a, &index).is_none());
    }

    fn make_ctx_with_mw(
        routers: &[(&str, &str)],
        apps: &[&str],
        includes: &[(&str, &str, &str)],
        mw: &[(&str, &str)], // (object_name, class_name)
    ) -> LinkContext {
        let mut fx = make_fx(routers, apps, includes);
        for (line, &(object, class_name)) in mw.iter().enumerate() {
            let file = if apps.contains(&object) {
                "file:///app/main.py"
            } else {
                "file:///app/router.py"
            };
            fx.mws.push((
                MiddlewareCall {
                    from_constructor: false,
                    app_name: object.to_owned(),
                    source: MwSource::Class(class_name.to_owned()),
                    range: at(line as u32),
                    kwargs_start: None,
                    present_kwargs: vec![],
                    scope: None,
                },
                uri(file),
            ));
        }
        fx.build()
    }

    /// Middleware chains of a route on `object`, one per path that reaches an app.
    fn middleware_chains(ctx: &LinkContext, object: &str) -> Vec<Vec<String>> {
        ctx.resolve_route(
            &uri("file:///app/router.py"),
            None,
            object,
            &PrefixValue::Literal("/x".into()),
            (0, 0),
        )
        .into_iter()
        .map(|r| r.middleware)
        .collect()
    }

    #[test]
    fn middleware_reversed_within_level() {
        // add_middleware(A), add_middleware(B) → B runs first (prepend semantics)
        let ctx = make_ctx_with_mw(&[], &["app"], &[], &[("app", "A"), ("app", "B")]);
        let chain = ctx.resolve_route(
            &uri("file:///app/main.py"),
            None,
            "app",
            &PrefixValue::Literal("/x".into()),
            (0, 0),
        );
        assert_eq!(chain[0].middleware, vec!["B", "A"]);
    }

    #[test]
    fn middleware_chain_visits_all_include_sites() {
        // Router mounted in both app1 (M1) and app2 (M2) — each path carries its own app's
        let ctx = make_ctx_with_mw(
            &[("router", "/books")],
            &["app1", "app2"],
            &[("router", "", "app1"), ("router", "", "app2")],
            &[("app1", "M1"), ("app2", "M2")],
        );
        let mut chains = middleware_chains(&ctx, "router");
        chains.sort();
        assert_eq!(chains, vec![vec!["M1"], vec!["M2"]]);
    }

    #[test]
    fn unincluded_router_is_unresolved() {
        let ctx = make_ctx(
            &[("router", "/books")],
            &["app"],
            &[], // no includes
        );
        let paths = route_paths(&ctx, "router", "/{id}");
        assert_eq!(paths.len(), 1);
        assert!(matches!(paths[0], ResolvedPath::Unresolved));
    }

    #[test]
    fn route_path_cycle_does_not_expand_exponentially() {
        // `router` includes itself twice: one unresolved path per include site, no blow-up.
        let f = "file:///app/router.py";
        let ctx = Fx::default()
            .router("router", "/api", f)
            .include("router", "/one", "router", f)
            .include("router", "/two", "router", f)
            .build();
        let paths = route_paths(&ctx, "router", "/items");

        assert_eq!(paths.len(), 2);
        assert!(
            paths
                .iter()
                .all(|path| matches!(path, ResolvedPath::Unresolved))
        );
    }

    // ── Trie tests ────────────────────────────────────────────────────────────

    fn rid(s: &str) -> RouteId {
        RouteId(s.to_owned())
    }

    fn make_route(
        id: &str,
        path: &str,
        method: crate::state::Method,
    ) -> (RouteId, Vec<RouteRecord>) {
        let route_id = rid(id);
        let record = RouteRecord {
            id: route_id.clone(),
            name: id.to_owned(),
            method,
            resolved_path: ResolvedPath::Resolved(path.to_owned()),
            decorator_path: path.to_owned(),
            ..RouteRecord::test_default()
        };
        (route_id, vec![record])
    }

    #[test]
    fn trie_literal_path_match() {
        let mut root = TrieNode::default();
        trie_insert(&mut root, &["api", "users"], rid("get_users"));
        assert_eq!(
            trie_lookup(&root, &["api", "users"]),
            vec![rid("get_users")]
        );
    }

    #[test]
    fn trie_literal_no_partial_match() {
        let mut root = TrieNode::default();
        trie_insert(&mut root, &["api", "users"], rid("get_users"));
        assert!(trie_lookup(&root, &["api"]).is_empty());
    }

    #[test]
    fn trie_param_matches_any_segment() {
        let mut root = TrieNode::default();
        trie_insert(&mut root, &["users", "{user_id}"], rid("get_user"));
        assert_eq!(trie_lookup(&root, &["users", "42"]), vec![rid("get_user")]);
        assert_eq!(trie_lookup(&root, &["users", "abc"]), vec![rid("get_user")]);
    }

    #[test]
    fn trie_param_does_not_match_empty_segment() {
        let mut root = TrieNode::default();
        trie_insert(&mut root, &["users", "{user_id}"], rid("get_user"));
        assert!(trie_lookup(&root, &["users", ""]).is_empty());
    }

    #[test]
    fn trie_path_param_matches_single_remaining_segment() {
        let mut root = TrieNode::default();
        trie_insert(&mut root, &["files", "{path:path}"], rid("get_file"));
        assert_eq!(
            trie_lookup(&root, &["files", "readme.txt"]),
            vec![rid("get_file")]
        );
    }

    #[test]
    fn trie_path_param_matches_multiple_remaining_segments() {
        let mut root = TrieNode::default();
        trie_insert(&mut root, &["files", "{path:path}"], rid("get_file"));
        assert_eq!(
            trie_lookup(&root, &["files", "a", "b", "c"]),
            vec![rid("get_file")]
        );
    }

    #[test]
    fn trie_trailing_slash_distinct() {
        let mut root = TrieNode::default();
        trie_insert(&mut root, &["items"], rid("no_slash"));
        trie_insert(&mut root, &["items", ""], rid("with_slash"));
        assert_eq!(trie_lookup(&root, &["items"]), vec![rid("no_slash")]);
        assert_eq!(trie_lookup(&root, &["items", ""]), vec![rid("with_slash")]);
    }

    #[test]
    fn path_segments_strips_query_string() {
        assert_eq!(path_segments("/api/users?page=1"), vec!["api", "users"]);
    }

    #[test]
    fn path_segments_preserves_trailing_slash() {
        assert_eq!(path_segments("/api/users/"), vec!["api", "users", ""]);
    }

    #[test]
    fn path_segments_no_trailing_slash() {
        assert_eq!(path_segments("/api/users"), vec!["api", "users"]);
    }

    #[test]
    fn match_call_slash_insensitive_retry() {
        // Route: /items (no trailing slash) — client calls /items/ (with slash)
        let id = rid("get_items:GET");
        let mut route_index = HashMap::new();
        route_index.insert(
            id.clone(),
            vec![RouteRecord {
                id: id.clone(),
                name: "get_items".into(),
                resolved_path: ResolvedPath::Resolved("/items".into()),
                decorator_path: "/items".into(),
                ..RouteRecord::test_default()
            }],
        );
        let trie = build_path_trie(&route_index);

        // Exact: /items/ does NOT match /items → retry fires and finds /items
        let matched = match_call(&trie, &route_index, "/items/", &crate::state::Method::Get);
        assert_eq!(matched, vec![id]);
    }

    #[test]
    fn trie_int_converter_goes_to_param_branch() {
        let mut root = TrieNode::default();
        trie_insert(&mut root, &["users", "{id:int}"], rid("get_user"));
        assert_eq!(trie_lookup(&root, &["users", "42"]), vec![rid("get_user")]);
        assert!(trie_lookup(&root, &["users", ""]).is_empty());
    }

    #[test]
    fn trie_uuid_converter_goes_to_param_branch() {
        let mut root = TrieNode::default();
        trie_insert(&mut root, &["items", "{item_id:uuid}"], rid("get_item"));
        assert_eq!(
            trie_lookup(&root, &["items", "abc-123"]),
            vec![rid("get_item")]
        );
    }

    #[test]
    fn path_segments_root_path() {
        // "/" → one empty segment
        assert_eq!(path_segments("/"), vec![""]);
        // and empty string
        assert_eq!(path_segments(""), Vec::<&str>::new());
    }

    #[test]
    fn match_call_slash_retry_with_query_string() {
        // Route: /items (no slash) — client calls /items/?page=1
        let id = rid("get_items:GET");
        let mut route_index = HashMap::new();
        route_index.insert(
            id.clone(),
            vec![RouteRecord {
                id: id.clone(),
                name: "get_items".into(),
                resolved_path: ResolvedPath::Resolved("/items".into()),
                decorator_path: "/items".into(),
                ..RouteRecord::test_default()
            }],
        );
        let trie = build_path_trie(&route_index);
        // Slash-insensitive retry must find /items despite the trailing /? in input
        let matched = match_call(
            &trie,
            &route_index,
            "/items/?page=1",
            &crate::state::Method::Get,
        );
        assert_eq!(matched, vec![id]);
    }

    #[test]
    fn match_call_method_filter() {
        // Route GET /users — POST call must not match
        let id = rid("list_users:GET");
        let mut route_index = HashMap::new();
        route_index.insert(
            id.clone(),
            vec![RouteRecord {
                id: id.clone(),
                name: "list_users".into(),
                resolved_path: ResolvedPath::Resolved("/users".into()),
                decorator_path: "/users".into(),
                ..RouteRecord::test_default()
            }],
        );
        let trie = build_path_trie(&route_index);

        assert!(match_call(&trie, &route_index, "/users", &crate::state::Method::Post).is_empty());
        assert_eq!(
            match_call(&trie, &route_index, "/users", &crate::state::Method::Get),
            vec![id]
        );
    }

    // ── route_names gate for MOUNT routes ─────────────────────────────────────

    fn make_mount_fact(
        app_name: &str,
        path: &str,
        route_name: Option<&str>,
    ) -> crate::state::RouteFact {
        crate::state::RouteFact {
            handler_name: route_name.unwrap_or("StaticFiles").to_owned(),
            object_name: app_name.to_owned(),
            methods: vec![Method::Mount],
            path: PrefixValue::Literal(path.to_owned()),
            route_name: route_name.map(|s| s.to_owned()),
            ..Default::default()
        }
    }

    #[test]
    fn named_mount_appears_in_route_names() {
        let uri: Uri = "file:///app.py".parse().unwrap();
        let state = crate::state::WorkspaceState::new(
            crate::config::ResolvedConfig::default_for_root(std::path::PathBuf::from("/tmp")),
        );
        let mut facts = crate::state::FileFacts::new(uri.clone());
        facts.apps.push(crate::state::AppDecl {
            name: "app".to_owned(),
            ..Default::default()
        });
        facts
            .routes
            .push(make_mount_fact("app", "/static", Some("static")));
        state.file_facts.insert(uri, facts);

        let linked = build(&state, 1, &[], Path::new(""), &[]);
        assert!(
            linked.route_names.contains_key("static"),
            "named mount should appear in route_names"
        );
    }

    #[test]
    fn unnamed_mount_not_in_route_names() {
        let uri: Uri = "file:///app.py".parse().unwrap();
        let state = crate::state::WorkspaceState::new(
            crate::config::ResolvedConfig::default_for_root(std::path::PathBuf::from("/tmp")),
        );
        let mut facts = crate::state::FileFacts::new(uri.clone());
        facts.apps.push(crate::state::AppDecl {
            name: "app".to_owned(),
            ..Default::default()
        });
        facts.routes.push(make_mount_fact("app", "/static", None));
        state.file_facts.insert(uri, facts);

        let linked = build(&state, 1, &[], Path::new(""), &[]);
        assert!(
            !linked.route_names.contains_key("StaticFiles"),
            "unnamed mount handler_name should NOT appear in route_names"
        );
    }

    // ── Template index tests ──────────────────────────────────────────────────

    fn tmp_tpl_dir() -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!(
            "fastapi-lsp-tpl-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos()
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn template_index_scans_files_in_root() {
        let root = tmp_tpl_dir();
        std::fs::write(root.join("index.html"), "").unwrap();
        std::fs::create_dir(root.join("emails")).unwrap();
        std::fs::write(root.join("emails").join("welcome.html"), "").unwrap();

        let index = TemplateScans::default().index(std::slice::from_ref(&root));
        let _ = std::fs::remove_dir_all(&root);

        assert!(index.contains_key("index.html"));
        assert!(index.contains_key("emails/welcome.html"));
    }

    #[test]
    fn template_index_first_root_wins_on_collision() {
        let root1 = tmp_tpl_dir();
        let root2 = tmp_tpl_dir();
        std::fs::write(root1.join("base.html"), "root1").unwrap();
        std::fs::write(root2.join("base.html"), "root2").unwrap();

        let index = TemplateScans::default().index(&[root1.clone(), root2.clone()]);
        let _ = std::fs::remove_dir_all(&root1);
        let _ = std::fs::remove_dir_all(&root2);

        let uri = index.get("base.html").expect("base.html must be in index");
        assert!(
            uri.path()
                .as_str()
                .contains(root1.file_name().unwrap().to_str().unwrap()),
            "higher-precedence root1 must win: got {uri:?}"
        );
    }

    #[test]
    fn template_index_nonexistent_root_skipped() {
        let missing = std::path::PathBuf::from("/tmp/fastapi-lsp-missing-tpl-dir-xyz");
        let index = TemplateScans::default().index(&[missing]);
        assert!(index.is_empty());
    }

    #[test]
    fn template_index_empty_when_no_roots() {
        let index = TemplateScans::default().index(&[]);
        assert!(index.is_empty());
    }

    #[test]
    fn router_name_collision_prefers_same_file() {
        // Two files each declare `router = APIRouter(prefix=...)`.
        // Routes from file_a should resolve using file_a's router prefix,
        // not file_b's prefix (which a last-write-wins map would give).
        let file_a = "file:///app/a.py";
        let file_b = "file:///app/b.py";
        let main = "file:///app/main.py";
        // Both files declare a variable named "router" with different prefixes and both
        // routers are included into the same app.
        let ctx = Fx::default()
            .router("router", "/a", file_a)
            .router("router", "/b", file_b)
            .app("app", main)
            .import(main, "a_router", "a")
            .alias(main, "a_router", "router")
            .import(main, "b_router", "b")
            .alias(main, "b_router", "router")
            .include("a_router", "", "app", main)
            .include("b_router", "", "app", main)
            .build();

        // Route in file_a on "router" should resolve using file_a's prefix "/a".
        assert_eq!(
            paths(&ctx, file_a, "router", "/items"),
            vec![ResolvedPath::Resolved("/a/items".to_owned())]
        );

        // Route in file_b on "router" should resolve using file_b's prefix "/b".
        assert_eq!(
            paths(&ctx, file_b, "router", "/items"),
            vec![ResolvedPath::Resolved("/b/items".to_owned())]
        );
    }

    // ── match_fstring_segments ────────────────────────────────────────────────

    fn flit(s: &str) -> FStringSegment {
        FStringSegment::Literal(s.to_owned())
    }

    #[test]
    fn fstring_segments_match_books_authors_unambiguous() {
        // f"/api/books/{book_id}/authors/{author_id}" should match exactly one route.
        let mut index = HashMap::new();
        let (id1, rec1) = make_route(
            "get_author",
            "/api/books/{book_id}/authors/{author_id}",
            crate::state::Method::Get,
        );
        let (id2, rec2) = make_route(
            "get_publisher",
            "/api/books/{book_id}/publishers/{pub_id}",
            crate::state::Method::Get,
        );
        index.insert(id1.clone(), rec1);
        index.insert(id2, rec2);

        let segs = vec![
            flit("/api/books/"),
            FStringSegment::Wildcard,
            flit("/authors/"),
            FStringSegment::Wildcard,
        ];
        let matched = match_fstring_segments(&index, &segs, &crate::state::Method::Get);
        assert_eq!(matched, vec![id1], "should match only the authors route");
    }

    #[test]
    fn fstring_segments_ambiguous_returns_all() {
        // Two routes with same depth but different param names at the same positions — both match.
        let mut index = HashMap::new();
        let (id1, rec1) = make_route("get_a", "/api/{a}", crate::state::Method::Get);
        let (id2, rec2) = make_route("get_b", "/api/{b}", crate::state::Method::Get);
        index.insert(id1.clone(), rec1);
        index.insert(id2.clone(), rec2);

        let segs = vec![flit("/api/"), FStringSegment::Wildcard];
        let matched = match_fstring_segments(&index, &segs, &crate::state::Method::Get);
        // Both match — caller is responsible for checking len==1.
        assert_eq!(matched.len(), 2);
    }

    #[test]
    fn fstring_segments_path_type_param_does_not_match() {
        // Wildcard must NOT match {path:path} multi-segment routes (spec edge case).
        let mut index = HashMap::new();
        let (id, rec) = make_route("get_file", "/files/{path:path}", crate::state::Method::Get);
        index.insert(id, rec);

        let segs = vec![flit("/files/"), FStringSegment::Wildcard];
        let matched = match_fstring_segments(&index, &segs, &crate::state::Method::Get);
        assert!(
            matched.is_empty(),
            "wildcard must not match {{path:path}} route"
        );
    }

    #[test]
    fn fstring_segments_method_filter() {
        let mut index = HashMap::new();
        let (id, rec) = make_route("get_items", "/api/items/{id}", crate::state::Method::Get);
        index.insert(id, rec);

        let segs = vec![flit("/api/items/"), FStringSegment::Wildcard];
        let matched = match_fstring_segments(&index, &segs, &crate::state::Method::Post);
        assert!(matched.is_empty(), "method mismatch must not match");
    }
}

#[cfg(test)]
mod test_support {
    use super::*;

    pub(super) fn uri(s: &str) -> Uri {
        s.parse().unwrap()
    }

    pub(super) fn at(line: u32) -> Range {
        Range::new(Position::new(line, 0), Position::new(line, 1))
    }

    /// Facts for a `LinkContext`, assembled with a builder and indexed once by `build`.
    #[derive(Default)]
    pub(super) struct Fx {
        pub routers: Vec<(RouterDecl, Uri)>,
        pub apps: Vec<(AppDecl, Uri)>,
        pub includes: Vec<(IncludeCall, Uri)>,
        pub mws: Vec<(MiddlewareCall, Uri)>,
        pub imports: HashMap<Uri, HashMap<String, String>>,
        pub aliases: HashMap<Uri, HashMap<String, String>>,
        pub class_bases: HashMap<Uri, HashMap<String, Vec<String>>>,
        pub consts: HashMap<Uri, HashMap<String, String>>,
    }

    impl Fx {
        pub fn router(mut self, name: &str, prefix: &str, file: &str) -> Self {
            self.routers.push((
                RouterDecl {
                    name: name.to_owned(),
                    prefix: PrefixValue::Literal(prefix.to_owned()),
                    ..Default::default()
                },
                uri(file),
            ));
            self
        }

        pub fn app(mut self, name: &str, file: &str) -> Self {
            self.apps.push((
                AppDecl {
                    name: name.to_owned(),
                    ..Default::default()
                },
                uri(file),
            ));
            self
        }

        /// `app_name.include_router(target, prefix=prefix)` made in `file`.
        pub fn include(mut self, target: &str, prefix: &str, app_name: &str, file: &str) -> Self {
            self.includes.push((
                IncludeCall {
                    target: target.to_owned(),
                    prefix: PrefixValue::Literal(prefix.to_owned()),
                    app_name: app_name.to_owned(),
                    ..Default::default()
                },
                uri(file),
            ));
            self
        }

        pub fn import(mut self, file: &str, symbol: &str, module: &str) -> Self {
            self.imports
                .entry(uri(file))
                .or_default()
                .insert(symbol.to_owned(), module.to_owned());
            self
        }

        pub fn alias(mut self, file: &str, alias: &str, original: &str) -> Self {
            self.aliases
                .entry(uri(file))
                .or_default()
                .insert(alias.to_owned(), original.to_owned());
            self
        }

        pub fn build(self) -> LinkContext {
            LinkContext::new(
                self.routers,
                self.apps,
                self.includes,
                self.mws,
                self.imports,
                self.aliases,
                HashSet::new(),
                Vec::new(),
                FileExtras {
                    class_bases: self.class_bases,
                    consts: self.consts,
                    ..Default::default()
                },
            )
        }
    }

    /// Resolved paths of a module-level route `path` on `object` declared in `file`.
    pub(super) fn paths(
        ctx: &LinkContext,
        file: &str,
        object: &str,
        path: &str,
    ) -> Vec<ResolvedPath> {
        ctx.resolve_route(
            &uri(file),
            None,
            object,
            &PrefixValue::Literal(path.to_owned()),
            (0, 0),
        )
        .into_iter()
        .map(|r| r.path)
        .collect()
    }
}

#[cfg(test)]
mod ambiguous_router_tests {
    use super::test_support::*;
    use super::*;

    /// `n` files each declare `router`; main.py imports each as `mK_router` (alias of
    /// `router`) and includes it with its own prefix.
    fn ctx_with_aliased_routers(n: usize) -> LinkContext {
        let main = "file:///w/main.py";
        let mut fx = Fx::default().app("app", main);
        for k in 0..n {
            let alias = format!("m{k}_router");
            fx = fx
                .router(
                    "router",
                    &format!("/r{k}"),
                    &format!("file:///w/pkg/m{k}/router.py"),
                )
                .import(main, &alias, &format!("pkg.m{k}.router"))
                .alias(main, &alias, "router")
                .include(&alias, &format!("/m{k}"), "app", main);
        }
        // Instance attribute include: can never bind to a module-level `router`.
        fx.include("Resource().router", "/res", "app", main).build()
    }

    #[test]
    fn same_named_routers_resolve_only_through_their_own_include() {
        let ctx = ctx_with_aliased_routers(40);
        for k in [0usize, 17, 39] {
            assert_eq!(
                paths(
                    &ctx,
                    &format!("file:///w/pkg/m{k}/router.py"),
                    "router",
                    "/items"
                ),
                vec![ResolvedPath::Resolved(format!("/m{k}/r{k}/items"))],
                "router in m{k} must resolve through exactly its own include"
            );
        }
        assert!(
            ctx.has_unresolved_include,
            "`Resource().router` binds to no router"
        );
    }

    #[test]
    fn relative_import_binds_to_sibling_module() {
        let a = "file:///w/pkg/a/router.py";
        let b = "file:///w/pkg/b/router.py";
        let main = "file:///w/pkg/main.py";
        let ctx = Fx::default()
            .app("app", main)
            .router("router", "/a", a)
            .router("router", "/b", b)
            .include("router", "", "app", main)
            .import(main, "router", ".a.router")
            .build();
        assert_eq!(
            paths(&ctx, a, "router", "/x"),
            vec![ResolvedPath::Resolved("/a/x".to_owned())]
        );
        assert_eq!(
            paths(&ctx, b, "router", "/x"),
            vec![ResolvedPath::Unresolved]
        );
    }
}

#[cfg(test)]
mod include_binding_regression_tests {
    use super::test_support::*;
    use super::*;

    const MAIN: &str = "file:///w/proj/main.py";

    /// Routers named `router` declared in each of `decl_files`, and one include of
    /// `target` into `app` made from `/w/proj/main.py` with prefix `/I`.
    fn fx(decl_files: &[&str], target: &str) -> Fx {
        let mut fx = Fx::default().app("app", MAIN);
        for f in decl_files {
            fx = fx.router("router", "", f);
        }
        fx.include(target, "/I", "app", MAIN)
    }

    fn resolve(c: &LinkContext, file: &str) -> Vec<ResolvedPath> {
        paths(c, file, "router", "/x")
    }

    const USERS: &str = "file:///w/proj/users/router.py";
    const ORDERS: &str = "file:///w/proj/orders/router.py";

    #[test]
    fn reexport_through_third_module_still_binds() {
        // main: `from proj.users.views import router as users_router` where views.py
        // re-exports users/router.py's router (`from .router import router`).
        let views = "file:///w/proj/users/views.py";
        let c = fx(&[USERS, ORDERS], "users_router")
            .import(MAIN, "users_router", "proj.users.views")
            .alias(MAIN, "users_router", "router")
            .import(views, "router", ".router")
            .build();
        assert_eq!(
            resolve(&c, USERS),
            vec![ResolvedPath::Resolved("/I/x".to_owned())]
        );
        assert_eq!(resolve(&c, ORDERS), vec![ResolvedPath::Unresolved]);
    }

    #[test]
    fn module_that_is_no_workspace_file_binds_nothing() {
        // `from external_pkg.routes import router`: a library, not either workspace router.
        let c = fx(&[USERS, ORDERS], "router")
            .import(MAIN, "router", "external_pkg.routes")
            .build();
        assert_eq!(resolve(&c, USERS), vec![ResolvedPath::Unresolved]);
        assert_eq!(resolve(&c, ORDERS), vec![ResolvedPath::Unresolved]);
        assert!(c.has_unresolved_include);
    }

    #[test]
    fn module_alias_resolves_through_original_name() {
        // `from proj.items import routes as items_routes` + `items_routes.router`
        let items = "file:///w/proj/items/routes.py";
        let orders = "file:///w/proj/orders/routes.py";
        let c = fx(&[items, orders], "items_routes.router")
            .import(MAIN, "items_routes", "proj.items")
            .alias(MAIN, "items_routes", "routes")
            .build();
        assert_eq!(
            resolve(&c, items),
            vec![ResolvedPath::Resolved("/I/x".to_owned())]
        );
        assert_eq!(resolve(&c, orders), vec![ResolvedPath::Unresolved]);
    }

    #[test]
    fn plain_dotted_import_binds_to_named_module_only() {
        // `import proj.admin.panel` + `proj.admin.panel.router`; no from-import recorded.
        let panel = "file:///w/proj/admin/panel.py";
        let other = "file:///w/proj/other/panel.py";
        let c = fx(&[panel, other], "proj.admin.panel.router").build();
        assert_eq!(
            resolve(&c, panel),
            vec![ResolvedPath::Resolved("/I/x".to_owned())]
        );
        assert_eq!(resolve(&c, other), vec![ResolvedPath::Unresolved]);
    }

    #[test]
    fn exact_module_beats_package_match_deterministically() {
        // `from pkg import router`: pkg/__init__.py declares one, pkg/sub/x.py another; the
        // module `pkg` names the first exactly, the second only as a package.
        let init = "file:///w/pkg/__init__.py";
        let sub = "file:///w/pkg/sub/x.py";
        let user = "file:///w/pkg/views.py";
        let c = fx(&[sub, init], "router")
            .import(user, "router", "pkg")
            .build();
        let key = c.lookup_obj("router", &uri(user), None);
        assert_eq!(key.map(|k| k.uri), Some(uri(init)));
    }
}

#[cfg(test)]
mod link_semantics_tests {
    use super::test_support::*;
    use super::*;
    use crate::state::{DepDef, RouteFact, TemplateEnvDecl};

    const MAIN: &str = "file:///w/main.py";

    fn lit(s: &str) -> PrefixValue {
        PrefixValue::Literal(s.to_owned())
    }

    fn facts(file: &str) -> FileFacts {
        FileFacts::new(uri(file))
    }

    fn app(name: &str, scope: Option<&str>) -> AppDecl {
        AppDecl {
            name: name.to_owned(),
            scope: scope.map(str::to_owned),
            ..Default::default()
        }
    }

    fn router(name: &str, prefix: &str) -> RouterDecl {
        RouterDecl {
            name: name.to_owned(),
            prefix: lit(prefix),
            ..Default::default()
        }
    }

    fn route(handler: &str, object: &str, path: &str) -> RouteFact {
        RouteFact {
            handler_name: handler.to_owned(),
            object_name: object.to_owned(),
            methods: vec![Method::Get],
            path: lit(path),
            ..Default::default()
        }
    }

    fn include(target: &str, prefix: &str, app_name: &str, line: u32) -> IncludeCall {
        IncludeCall {
            target: target.to_owned(),
            prefix: lit(prefix),
            app_name: app_name.to_owned(),
            range: at(line),
            ..Default::default()
        }
    }

    fn link(files: Vec<FileFacts>) -> Linked {
        let state = WorkspaceState::new(crate::config::ResolvedConfig::default_for_root(
            PathBuf::from("/tmp"),
        ));
        for f in files {
            state.file_facts.insert(f.uri.clone(), f);
        }
        build(&state, 1, &[], Path::new(""), &[])
    }

    /// Records of `handler`, in ordinal order.
    fn records<'a>(linked: &'a Linked, handler: &str) -> Vec<&'a RouteRecord> {
        let needle = format!(":{handler}:");
        let mut out: Vec<&RouteRecord> = linked
            .route_index
            .values()
            .flatten()
            .filter(|r| r.id.0.contains(&needle))
            .collect();
        out.sort_by_key(|r| r.ordinal);
        out
    }

    fn resolved(rec: &RouteRecord) -> &str {
        match &rec.resolved_path {
            ResolvedPath::Resolved(p) => p,
            ResolvedPath::Unresolved => "<unresolved>",
        }
    }

    // ── H4 / REQ-ROUTE-12 ─────────────────────────────────────────────────────

    #[test]
    fn same_named_apps_in_two_files_never_cross_link() {
        let mut a = facts("file:///w/test_a.py");
        a.apps.push(app("app", None));
        a.routes.push(route("test", "app", "/test"));
        let mut b = facts("file:///w/test_b.py");
        b.apps.push(app("app", None));
        b.routes.push(route("test", "app", "/test"));
        let linked = link(vec![a, b]);

        assert_eq!(linked.route_index.len(), 2, "one id per file");
        let mut roots: Vec<String> = linked
            .route_index
            .values()
            .map(|recs| {
                assert_eq!(recs.len(), 1, "each app's route has exactly one record");
                assert_eq!(resolved(&recs[0]), "/test");
                recs[0].root_app.clone().unwrap()
            })
            .collect();
        roots.sort();
        assert_eq!(
            roots,
            vec![
                "file:///w/test_a.py#app".to_owned(),
                "file:///w/test_b.py#app".to_owned()
            ]
        );
    }

    #[test]
    fn function_local_apps_in_one_file_are_distinct() {
        let mut f = facts("file:///w/test_x.py");
        f.apps.push(app("app", Some("test_one")));
        f.apps.push(app("app", Some("test_two")));
        let mut r1 = route("h1", "app", "/t");
        r1.scope = Some("test_one".to_owned());
        let mut r2 = route("h2", "app", "/t");
        r2.scope = Some("test_two".to_owned());
        f.routes.push(r1);
        f.routes.push(r2);
        let linked = link(vec![f]);

        let one = &records(&linked, "h1")[0].root_app;
        let two = &records(&linked, "h2")[0].root_app;
        assert_eq!(one.as_deref(), Some("file:///w/test_x.py#app@test_one"));
        assert_eq!(two.as_deref(), Some("file:///w/test_x.py#app@test_two"));
    }

    #[test]
    fn mounted_sub_app_gets_mount_prefix_and_qualified_name() {
        let mut f = facts(MAIN);
        f.apps.push(app("app", None));
        f.apps.push(app("v1", None));
        f.routes.push(route("sub", "v1", "/sub/{x}"));
        f.includes.push(IncludeCall {
            is_mount: true,
            mount_name: Some("api".to_owned()),
            ..include("v1", "/v1", "app", 5)
        });
        let linked = link(vec![f]);

        let rec = records(&linked, "sub")[0];
        assert_eq!(resolved(rec), "/v1/sub/{x}");
        assert_eq!(rec.name, "api:sub");
        assert_eq!(rec.root_app.as_deref(), Some("file:///w/main.py#app"));
        let hops: Vec<&str> = rec.chain.iter().map(|l| l.object_name.as_str()).collect();
        assert_eq!(hops, vec!["app", "v1"]);
        assert!(linked.route_names.contains_key("api:sub"));
        assert!(
            !linked.route_names.contains_key("sub"),
            "bare name is not valid under a named mount"
        );
        assert!(!linked.unresolvable_mounts);
        assert!(
            linked
                .included_routers
                .contains(&(uri(MAIN), "v1".to_owned()))
        );
    }

    #[test]
    fn mount_does_not_apply_parent_dependencies_or_tags() {
        let mut f = facts(MAIN);
        f.apps.push(AppDecl {
            dependencies: vec!["root_dep".into()],
            tags: vec!["root".into()],
            ..app("app", None)
        });
        f.apps.push(AppDecl {
            dependencies: vec!["v1_dep".into()],
            ..app("v1", None)
        });
        f.routes.push(route("sub", "v1", "/s"));
        f.includes.push(IncludeCall {
            is_mount: true,
            ..include("v1", "/v1", "app", 5)
        });
        let linked = link(vec![f]);
        let rec = records(&linked, "sub")[0];
        assert_eq!(rec.dependencies, vec!["v1_dep".to_owned()]);
        assert!(rec.tags.is_empty());
    }

    // ── ROUTE-02: dependency / tag order ──────────────────────────────────────

    #[test]
    fn app_include_router_route_dependencies_and_tags_in_fastapi_order() {
        let mut f = facts(MAIN);
        f.apps.push(AppDecl {
            dependencies: vec!["app_dep".into()],
            tags: vec!["app_tag".into()],
            ..app("app", None)
        });
        f.routers.push(RouterDecl {
            dependencies: vec!["router_dep".into()],
            tags: vec!["router_tag".into()],
            ..router("r", "/r")
        });
        f.includes.push(IncludeCall {
            dependencies: vec!["inc_dep".into()],
            tags: vec!["inc_tag".into()],
            ..include("r", "", "app", 3)
        });
        f.routes.push(RouteFact {
            dependencies: vec!["route_dep".into()],
            tags: vec!["route_tag".into()],
            ..route("h", "r", "/x")
        });
        let linked = link(vec![f]);
        let rec = records(&linked, "h")[0];
        assert_eq!(
            rec.dependencies,
            vec!["app_dep", "inc_dep", "router_dep", "route_dep"]
        );
        assert_eq!(
            rec.tags,
            vec!["app_tag", "inc_tag", "router_tag", "route_tag"]
        );
    }

    // ── H9: include order ─────────────────────────────────────────────────────

    #[test]
    fn ordinals_follow_include_order_not_file_name_order() {
        let mut main = facts(MAIN);
        main.apps.push(app("app", None));
        // `zparams` is included first although "a.py" sorts before "z.py".
        main.includes.push(include("z_router", "", "app", 1));
        main.includes.push(include("a_router", "", "app", 2));
        main.imported_from.insert("z_router".into(), "z".into());
        main.imported_from.insert("a_router".into(), "a".into());
        let mut a = facts("file:///w/a.py");
        a.routers.push(router("a_router", ""));
        a.routes
            .push(route("featured", "a_router", "/things/featured"));
        let mut z = facts("file:///w/z.py");
        z.routers.push(router("z_router", ""));
        z.routes
            .push(route("by_id", "z_router", "/things/{thing_id}"));
        let linked = link(vec![a, z, main]);

        let by_id = records(&linked, "by_id")[0].ordinal;
        let featured = records(&linked, "featured")[0].ordinal;
        assert!(by_id < featured, "{by_id} !< {featured}");
    }

    #[test]
    fn own_routes_interleave_with_includes_by_source_position() {
        let mut main = facts(MAIN);
        main.apps.push(app("app", None));
        let mut early = route("early", "app", "/early");
        early.path_range = Some(at(1));
        let mut late = route("late", "app", "/late");
        late.path_range = Some(at(9));
        main.routes.push(late);
        main.routes.push(early);
        main.includes.push(include("r", "/mid", "app", 5));
        main.imported_from.insert("r".into(), "r".into());
        let mut r = facts("file:///w/r.py");
        r.routers.push(router("r", ""));
        r.routes.push(route("mid", "r", "/x"));
        let linked = link(vec![main, r]);
        let ord = |h: &str| records(&linked, h)[0].ordinal;
        assert!(ord("early") < ord("mid") && ord("mid") < ord("late"));
    }

    // ── H6: path params from the resolved path ────────────────────────────────

    #[test]
    fn path_params_include_router_prefix_params() {
        let mut f = facts(MAIN);
        f.apps.push(app("app", None));
        f.routers.push(router("r", "/orgs/{org_id}"));
        f.includes.push(include("r", "/v1", "app", 2));
        f.routes.push(route("get_item", "r", "/items/{item_id}"));
        let linked = link(vec![f]);
        let rec = records(&linked, "get_item")[0];
        let names: Vec<&str> = rec.path_params.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["org_id", "item_id"]);
        assert_eq!(resolved(rec), "/v1/orgs/{org_id}/items/{item_id}");
    }

    // ── L4 / L5 ───────────────────────────────────────────────────────────────

    #[test]
    fn stacked_decorators_get_distinct_records() {
        let mut f = facts(MAIN);
        f.apps.push(app("app", None));
        f.routes.push(route("items", "app", "/items"));
        f.routes.push(route("items", "app", "/items/{item_id}"));
        let linked = link(vec![f]);
        assert_eq!(linked.route_index.len(), 2, "one RouteId per decorator");
        let recs = records(&linked, "items");
        assert_eq!(recs.len(), 2);
        assert_ne!(recs[0].id, recs[1].id);
        assert!(recs[0].path_params.is_empty());
        assert_eq!(recs[1].path_params[0].name, "item_id");
        assert_eq!(
            recs[0].id,
            RouteId::new(&uri(MAIN), "items", &Method::Get),
            "first decorator keeps the plain id"
        );
    }

    #[test]
    fn unresolved_route_keeps_known_router_prefix_in_chain() {
        let mut f = facts(MAIN);
        f.routers.push(router("r", "/users"));
        f.routes.push(route("get_user", "r", "/{user_id}"));
        let linked = link(vec![f]);
        let rec = records(&linked, "get_user")[0];
        assert_eq!(rec.resolved_path, ResolvedPath::Unresolved);
        assert_eq!(rec.chain.len(), 1);
        assert_eq!(rec.chain[0].prefix, "/users");
        assert_eq!(rec.chain[0].object_name, "r");
        assert_eq!(rec.path_params[0].name, "user_id");
        assert_eq!(rec.root_app, None);
    }

    // ── H11 ───────────────────────────────────────────────────────────────────

    #[test]
    fn included_routers_are_bound_by_declaring_file() {
        let mut main = facts(MAIN);
        main.apps.push(app("app", None));
        main.imported_from.insert("users".into(), "pkg".into());
        main.includes.push(include("users.router", "/u", "app", 3));
        let mut users = facts("file:///w/pkg/users.py");
        users.routers.push(router("router", ""));
        let mut orphan = facts("file:///w/pkg/orphan.py");
        orphan.routers.push(router("router", ""));
        let linked = link(vec![main, users, orphan]);

        assert!(
            linked
                .included_routers
                .contains(&(uri("file:///w/pkg/users.py"), "router".to_owned()))
        );
        assert!(
            !linked
                .included_routers
                .contains(&(uri("file:///w/pkg/orphan.py"), "router".to_owned())),
            "a same-named router in another file is not included"
        );
        assert!(!linked.has_unresolved_include);
    }

    #[test]
    fn undeclared_bare_include_target_is_unresolved() {
        let mut main = facts(MAIN);
        main.apps.push(app("app", None));
        main.includes.push(include("r", "", "app", 3));
        let linked = link(vec![main]);
        assert!(linked.has_unresolved_include);
    }

    #[test]
    fn instance_router_include_binds_to_self_router() {
        let mut api = facts("file:///w/api.py");
        api.apps.push(app("app", None));
        api.routers.push(router("admin_router", "/admin"));
        api.imported_from
            .insert("AdminResource".into(), "admin".into());
        api.includes.push(include("admin_router", "/api", "app", 5));
        api.includes
            .push(include("AdminResource().router", "/res", "admin_router", 3));
        let mut admin = facts("file:///w/admin.py");
        admin.routers.push(RouterDecl {
            scope: Some("__init__".to_owned()),
            ..router("self.router", "/items")
        });
        let mut list = route("list_items", "self.router", "/list");
        list.scope = Some("setup".to_owned());
        admin.routes.push(list);
        let linked = link(vec![api, admin]);

        assert_eq!(
            resolved(records(&linked, "list_items")[0]),
            "/api/admin/res/items/list"
        );
        assert!(
            linked
                .included_routers
                .contains(&(uri("file:///w/admin.py"), "self.router".to_owned()))
        );
        assert!(!linked.has_unresolved_include);
    }

    #[test]
    fn library_mount_target_is_an_unresolvable_mount() {
        let mut main = facts(MAIN);
        main.apps.push(app("app", None));
        main.includes.push(IncludeCall {
            is_mount: true,
            ..include("admin_app", "/ext", "app", 2)
        });
        let linked = link(vec![main]);
        assert!(linked.unresolvable_mounts);
        assert!(!linked.has_unresolved_include);
    }

    // ── H14 ───────────────────────────────────────────────────────────────────

    #[test]
    fn template_roots_include_literal_directory_values_first() {
        let state = WorkspaceState::new(crate::config::ResolvedConfig::default_for_root(
            PathBuf::from("/ws"),
        ));
        let mut f = facts(MAIN);
        f.template_envs.push(TemplateEnvDecl {
            dir_exprs: vec![
                TemplateDir::Literal("app/templates".into()),
                TemplateDir::Literal("/ws/abs/tpl".into()),
                TemplateDir::FileRelative("../ws/shared/tpl".into()),
                // Outside the workspace, `/` and `..` escapes are dropped.
                TemplateDir::Literal("/usr/lib".into()),
                TemplateDir::Literal("/".into()),
                TemplateDir::Literal("../../etc".into()),
                TemplateDir::FileRelative("../shared/tpl".into()),
                TemplateDir::Unresolved,
            ],
            var_name: "templates".into(),
            range: Range::default(),
        });
        state.file_facts.insert(f.uri.clone(), f);
        let configured = vec![
            PathBuf::from("/ws/templates"),
            PathBuf::from("/ws/app/templates"),
        ];
        assert_eq!(
            effective_template_roots(&state, Path::new("/ws"), &configured),
            vec![
                PathBuf::from("/ws/app/templates"),
                PathBuf::from("/ws/abs/tpl"),
                PathBuf::from("/ws/shared/tpl"),
                PathBuf::from("/ws/templates"),
            ]
        );
    }

    // ── M3 ────────────────────────────────────────────────────────────────────

    fn mw(app: &str, class: &str, line: u32, from_constructor: bool) -> (MiddlewareCall, Uri) {
        (
            MiddlewareCall {
                from_constructor,
                app_name: app.to_owned(),
                source: MwSource::Class(class.to_owned()),
                range: at(line),
                kwargs_start: None,
                present_kwargs: vec![],
                scope: None,
            },
            uri(MAIN),
        )
    }

    fn chain_of(ctx: &LinkContext, object: &str) -> Vec<String> {
        ctx.resolve_route(&uri(MAIN), None, object, &lit("/x"), (0, 0))
            .remove(0)
            .middleware
    }

    #[test]
    fn constructor_middleware_keeps_list_order_after_prepended_ones() {
        let mut fx = Fx::default().app("app", MAIN);
        fx.mws = vec![
            mw("app", "CORS", 1, true),
            mw("app", "GZip", 2, true),
            mw("app", "Timing", 5, false),
            mw("app", "Auth", 6, false),
        ];
        // add_middleware prepends (last added runs first); the constructor list follows in order.
        assert_eq!(
            chain_of(&fx.build(), "app"),
            vec!["Auth", "Timing", "CORS", "GZip"]
        );
    }

    #[test]
    fn app_middleware_is_outermost() {
        let mut fx = Fx::default()
            .app("app", MAIN)
            .router("router", "/books", MAIN)
            .include("router", "", "app", MAIN);
        fx.mws = vec![
            mw("app", "AppMw", 1, false),
            mw("router", "RouterMw", 2, false),
        ];
        assert_eq!(chain_of(&fx.build(), "router"), vec!["AppMw", "RouterMw"]);
    }

    #[test]
    fn include_cycle_terminates_unresolved() {
        let f = "file:///w/cycle.py";
        let ctx = Fx::default()
            .router("r1", "/a", f)
            .router("r2", "/b", f)
            .include("r2", "", "r1", f)
            .include("r1", "", "r2", f)
            .build();
        assert_eq!(paths(&ctx, f, "r1", "/x"), vec![ResolvedPath::Unresolved]);
    }

    // ── M4 ────────────────────────────────────────────────────────────────────

    fn flit(s: &str) -> FStringSegment {
        FStringSegment::Literal(s.to_owned())
    }

    fn index_of(path: &str) -> HashMap<RouteId, Vec<RouteRecord>> {
        let id = RouteId("r".to_owned());
        let rec = RouteRecord {
            id: id.clone(),
            resolved_path: ResolvedPath::Resolved(path.to_owned()),
            ..RouteRecord::test_default()
        };
        HashMap::from([(id, vec![rec])])
    }

    #[test]
    fn fstring_match_ignores_query_and_retries_trailing_slash() {
        let with_query = [
            flit("/items/"),
            FStringSegment::Wildcard,
            flit("?verbose=1"),
        ];
        assert_eq!(
            match_fstring_segments(&index_of("/items/{id}"), &with_query, &Method::Get).len(),
            1
        );
        let with_slash = [flit("/users/"), FStringSegment::Wildcard, flit("/")];
        assert_eq!(
            match_fstring_segments(&index_of("/users/{id}"), &with_slash, &Method::Get).len(),
            1
        );
    }

    #[test]
    fn fstring_with_dynamic_first_segment_is_ambiguous() {
        use FStringSegment::Wildcard;
        assert!(fstring_is_ambiguous(&[
            flit("/"),
            Wildcard,
            flit("/"),
            Wildcard
        ]));
        assert!(fstring_is_ambiguous(&[Wildcard, flit("/items")]));
        assert!(!fstring_is_ambiguous(&[flit("/items/"), Wildcard]));
    }

    #[test]
    fn ambiguous_client_calls_are_reported_not_linked() {
        let mut f = facts("file:///w/test_api.py");
        f.apps.push(app("app", None));
        f.routes.push(route("get_user", "app", "/users/{id}"));
        let call = |range: Range, segs: Vec<FStringSegment>| crate::state::ClientCall {
            fixture_name: "client".into(),
            method: Method::Get,
            path: String::new(),
            is_prefix: false,
            path_depth: None,
            fstring_segments: Some(segs),
            range,
            path_range: range,
        };
        use FStringSegment::Wildcard;
        f.client_calls
            .push(call(at(1), vec![flit("/"), Wildcard, flit("/"), Wildcard]));
        f.client_calls
            .push(call(at(2), vec![flit("/users/"), Wildcard]));
        f.client_calls
            .push(call(at(3), vec![flit("/nope/"), Wildcard]));
        let linked = link(vec![f]);

        let file = uri("file:///w/test_api.py");
        assert!(
            linked
                .ambiguous_client_calls
                .contains(&(file.clone(), at(1)))
        );
        assert!(
            !linked
                .ambiguous_client_calls
                .contains(&(file.clone(), at(2)))
        );
        assert!(
            !linked
                .ambiguous_client_calls
                .contains(&(file.clone(), at(3))),
            "a definite miss stays unmatched"
        );
        assert!(linked.call_site_index.contains_key(&(file.clone(), at(2))));
        assert!(!linked.call_site_index.contains_key(&(file, at(3))));
    }

    // ── L6 ────────────────────────────────────────────────────────────────────

    fn linked_for_bound() -> (Linked, RouteRecord) {
        let mut linked = Linked::default();
        linked
            .sig_deps_map
            .insert("get_book".into(), vec!["verify_owner".into()]);
        linked
            .sig_deps_map
            .insert("verify_owner".into(), vec!["inner".into()]);
        linked
            .plain_typed_params
            .insert("get_book".into(), vec!["CurrentProject".into()]);
        linked
            .dep_type_aliases
            .insert("CurrentProject".into(), "fetch_project".into());
        for (dep, params) in [
            ("verify_owner", "book_id"),
            ("inner", "owner_id"),
            ("fetch_project", "project_id"),
            ("router_dep", "tenant"),
        ] {
            linked.dep_params.insert(dep.into(), vec![params.into()]);
        }
        let rec = RouteRecord {
            id: RouteId::new(&uri(MAIN), "get_book", &Method::Get),
            name: "custom_name".into(),
            handler: Location {
                uri: uri(MAIN),
                range: Range::default(),
            },
            handler_params: vec!["a".into()],
            dependencies: vec!["router_dep".into()],
            ..RouteRecord::test_default()
        };
        (linked, rec)
    }

    #[test]
    fn bound_params_cover_signature_deps_aliases_and_router_deps() {
        let (linked, rec) = linked_for_bound();
        let bound = bound_params(&linked, &rec).unwrap();
        for p in ["a", "book_id", "owner_id", "project_id", "tenant"] {
            assert!(bound.contains(p), "{p} must be bound: {bound:?}");
        }
    }

    #[test]
    fn bound_params_is_none_for_splat_handlers() {
        let (linked, mut rec) = linked_for_bound();
        rec.handler_has_splat_args = true;
        assert!(bound_params(&linked, &rec).is_none());
    }

    #[test]
    fn handler_func_name_ignores_route_name_and_stack_suffix() {
        let (_, mut rec) = linked_for_bound();
        assert_eq!(handler_func_name(&rec), "get_book");
        rec.id = RouteId(format!("{}#2", rec.id.0));
        assert_eq!(handler_func_name(&rec), "get_book");
    }

    // ── goto helpers ──────────────────────────────────────────────────────────

    #[test]
    fn resolve_include_target_follows_import_alias_to_declaring_file() {
        let state = WorkspaceState::new(crate::config::ResolvedConfig::default_for_root(
            PathBuf::from("/tmp"),
        ));
        let mut users = facts("file:///w/users.py");
        users.routers.push(router("router", "/u"));
        let mut orders = facts("file:///w/orders.py");
        orders.routers.push(router("router", "/o"));
        let mut main = facts(MAIN);
        main.imported_from
            .insert("users_router".into(), "users".into());
        main.import_alias_originals
            .insert("users_router".into(), "router".into());
        for f in [users, orders, main] {
            state.file_facts.insert(f.uri.clone(), f);
        }
        let hits = resolve_include_target(&state, &uri(MAIN), "users_router");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].uri, uri("file:///w/users.py"));
    }

    #[test]
    fn resolve_dep_target_prefers_imported_module_over_same_name() {
        let state = WorkspaceState::new(crate::config::ResolvedConfig::default_for_root(
            PathBuf::from("/tmp"),
        ));
        let def = |file: &str| DepDef {
            is_class: false,
            name: "get_db".into(),
            node_id: NodeId {
                uri: uri(file),
                range: Range::default(),
            },
            has_yield: false,
            param_names: vec![],
        };
        let mut a = facts("file:///w/a/deps.py");
        a.dep_defs.push(def("file:///w/a/deps.py"));
        let mut b = facts("file:///w/b/deps.py");
        b.dep_defs.push(def("file:///w/b/deps.py"));
        let mut main = facts(MAIN);
        main.imported_from.insert("deps".into(), "a".into());
        for f in [a, b, main] {
            state.file_facts.insert(f.uri.clone(), f);
        }
        let hits = resolve_dep_target(&state, &uri(MAIN), "deps.get_db");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].uri, uri("file:///w/a/deps.py"));
        // Unbound bare name: every definition.
        assert_eq!(resolve_dep_target(&state, &uri(MAIN), "get_db").len(), 2);
    }

    // ── Transitive model inheritance ──────────────────────────────────────────

    /// Parse `src` as the file `path` with the real model extractor.
    fn parsed(path: &str, src: &str) -> FileFacts {
        let mut f = FileFacts::new(uri(path));
        let tree = crate::parsing::parse_file(src.as_bytes());
        crate::parsing::models::extract(
            src.as_bytes(),
            &tree,
            &mut f,
            crate::offset::Encoding::Utf8,
        );
        f
    }

    fn model_names(linked: &Linked) -> Vec<String> {
        let mut v: Vec<String> = linked.model_index.keys().cloned().collect();
        v.sort();
        v
    }

    #[test]
    fn transitive_chain_in_one_file_is_model() {
        let f = parsed(
            "file:///w/a.py",
            "import pydantic\nclass A(pydantic.BaseModel): pass\nclass B(A): pass\nclass C(B): pass\n",
        );
        let linked = link(vec![f]);
        assert_eq!(model_names(&linked), ["A", "B", "C"]);
    }

    #[test]
    fn transitive_chain_across_files_via_import() {
        let base = parsed("file:///w/pkg/base.py", "class Base(BaseModel): pass\n");
        let sub = parsed(
            "file:///w/pkg/sub.py",
            "from pkg.base import Base\nclass Sub(Base): pass\n",
        );
        let linked = link(vec![base, sub]);
        assert_eq!(model_names(&linked), ["Base", "Sub"]);
    }

    #[test]
    fn transitive_through_alias_import() {
        let base = parsed("file:///w/base.py", "class Base(BaseModel): pass\n");
        let sub = parsed(
            "file:///w/sub.py",
            "from base import Base as B\nclass Sub(B): pass\n",
        );
        let linked = link(vec![base, sub]);
        assert!(linked.model_index.contains_key("Sub"));
    }

    #[test]
    fn transitive_through_dotted_base() {
        let base = parsed("file:///w/schemas.py", "class Base(BaseModel): pass\n");
        let sub = parsed(
            "file:///w/sub.py",
            "import schemas\nclass Sub(schemas.Base): pass\n",
        );
        let linked = link(vec![base, sub]);
        assert!(linked.model_index.contains_key("Sub"));
    }

    #[test]
    fn mixin_and_generic_bases_with_model() {
        let f = parsed(
            "file:///w/a.py",
            "class A(BaseModel): pass\nclass Mixin: pass\nclass B(Mixin, A): pass\nclass C(A, Generic[T]): pass\nclass D(B[int]): pass\n",
        );
        let linked = link(vec![f]);
        assert_eq!(model_names(&linked), ["A", "B", "C", "D"]);
    }

    #[test]
    fn inheritance_cycle_terminates_and_is_not_model() {
        let f = parsed(
            "file:///w/a.py",
            "class A(B): pass\nclass B(A): pass\nclass C(C): pass\n",
        );
        let linked = link(vec![f]);
        assert!(linked.model_index.is_empty());
    }

    #[test]
    fn unrelated_base_is_not_model() {
        let f = parsed(
            "file:///w/a.py",
            "class Foo: pass\nclass X(Foo): pass\nclass Y(Unknown): pass\n",
        );
        let linked = link(vec![f]);
        assert!(linked.model_index.is_empty());
    }

    #[test]
    fn settings_propagates_to_subclasses() {
        let f = parsed(
            "file:///w/a.py",
            "class S(BaseSettings): pass\nclass T(S): pass\nclass M(BaseModel): pass\nclass N(M): pass\n",
        );
        let linked = link(vec![f]);
        assert!(linked.model_index["T"][0].is_settings);
        assert!(!linked.model_index["N"][0].is_settings);
    }
}

/// Link tests over source text run through the real extractors.
#[cfg(test)]
mod parsed_link_tests {
    use super::test_support::uri;
    use super::*;

    fn link_sources(files: &[(&str, &str)]) -> Linked {
        let state = WorkspaceState::new(crate::config::ResolvedConfig::default_for_root(
            PathBuf::from("/w"),
        ));
        for (path, src) in files {
            let u = uri(&format!("file:///w/{path}"));
            let tree = crate::parsing::parse_file(src.as_bytes());
            let facts = crate::server::extract_all_facts(
                src.as_bytes(),
                &tree,
                &u,
                false,
                &[],
                crate::offset::Encoding::Utf8,
            );
            state.file_facts.insert(u, facts);
        }
        build(&state, 1, &[], Path::new(""), &[])
    }

    fn records<'a>(linked: &'a Linked, file: &str) -> Vec<&'a RouteRecord> {
        let mut v: Vec<&RouteRecord> = linked
            .route_index
            .values()
            .flatten()
            .filter(|r| r.handler.uri.as_str().ends_with(file))
            .collect();
        v.sort_by_key(|r| r.ordinal);
        v
    }

    fn path(r: &RouteRecord) -> &str {
        match &r.resolved_path {
            ResolvedPath::Resolved(p) => p,
            ResolvedPath::Unresolved => "<unresolved>",
        }
    }

    #[test]
    fn factory_built_sub_app_mount_prefixes_its_routes() {
        let linked = link_sources(&[(
            "main.py",
            "from fastapi import FastAPI\n\
def build_sub():\n    sub = FastAPI()\n    @sub.get(\"/hi\")\n    def hi(): ...\n    return sub\n\
app = FastAPI()\napp.mount(\"/sub\", build_sub())\n",
        )]);
        let hi = records(&linked, "main.py")
            .into_iter()
            .find(|r| r.name == "hi")
            .expect("hi route");
        assert_eq!(path(hi), "/sub/hi");
    }

    #[test]
    fn factory_mount_via_import_and_named_mount() {
        let linked = link_sources(&[
            (
                "pkg/factory.py",
                "from fastapi import FastAPI\n\
def make():\n    s = FastAPI()\n    @s.get(\"/x\")\n    def x(): ...\n    return s\n",
            ),
            (
                "main.py",
                "from fastapi import FastAPI\nfrom pkg.factory import make\napp = FastAPI()\napp.mount(\"/m\", make(), name=\"m\")\n",
            ),
        ]);
        let x = records(&linked, "factory.py");
        assert_eq!(path(x[0]), "/m/x");
    }

    #[test]
    fn include_router_parameter_does_not_bind_to_same_named_import() {
        let linked = link_sources(&[
            (
                "a.py",
                "from fastapi import APIRouter\nrouter = APIRouter(prefix=\"/a\")\n@router.get(\"/x\")\ndef x(): ...\n",
            ),
            (
                "main.py",
                "from fastapi import FastAPI\nfrom a import router\napp = FastAPI()\ndef register(router):\n    app.include_router(router, prefix=\"/param\")\n",
            ),
        ]);
        let x = records(&linked, "a.py");
        assert_eq!(path(x[0]), "<unresolved>", "{}", path(x[0]));
        assert!(linked.has_dynamic_include);
    }

    #[test]
    fn stacked_decorators_register_bottom_first() {
        let linked = link_sources(&[(
            "main.py",
            "from fastapi import FastAPI\napp = FastAPI()\n@app.get(\"/s/new\")\n@app.get(\"/s/{x}\")\ndef f(x=None): ...\n",
        )]);
        let recs = records(&linked, "main.py");
        let order: Vec<&str> = recs.iter().map(|r| path(r)).collect();
        assert_eq!(order, ["/s/{x}", "/s/new"]);
    }

    const ROUTER_SRC: &str = "from fastapi import APIRouter\nrouter = APIRouter()\n\n@router.get(\"/me\")\ndef me(): ...\n";

    #[test]
    fn reexport_under_another_name_binds_to_declaring_file() {
        let linked = link_sources(&[
            (
                "app/routers/__init__.py",
                "from .users import router as users_router\n",
            ),
            ("app/routers/users.py", ROUTER_SRC),
            ("app/routers/items.py", ROUTER_SRC),
            (
                "app/main.py",
                "from fastapi import FastAPI\nfrom app import routers\nfrom app.routers import users_router\napp = FastAPI()\napp.include_router(users_router, prefix=\"/u\")\napp.include_router(routers.users_router, prefix=\"/v\")\n",
            ),
        ]);
        let recs = records(&linked, "users.py");
        let mut paths: Vec<&str> = recs.iter().map(|r| path(r)).collect();
        paths.sort();
        assert_eq!(paths, ["/u/me", "/v/me"]);
        assert!(!linked.has_unresolved_include);
        assert_eq!(path(records(&linked, "items.py")[0]), "<unresolved>");
    }

    #[test]
    fn library_includes_never_bind_same_named_workspace_routers() {
        let linked = link_sources(&[
            ("app/items.py", ROUTER_SRC),
            ("app/users.py", ROUTER_SRC),
            (
                "app/main.py",
                "from fastapi import FastAPI\nfrom app import items, users\nfrom external_pkg.routes import router as ext_router\nimport otherlib\napp = FastAPI()\napp.include_router(items.router, prefix=\"/i\")\napp.include_router(users.router, prefix=\"/u\")\napp.include_router(ext_router, prefix=\"/ext\")\napp.include_router(otherlib.router, prefix=\"/other\")\n",
            ),
        ]);
        let all: Vec<&str> = {
            let mut v: Vec<&str> = linked.route_index.values().flatten().map(path).collect();
            v.sort();
            v
        };
        assert_eq!(all, ["/i/me", "/u/me"]);
        assert!(linked.has_unresolved_include);
    }

    #[test]
    fn identical_service_layouts_do_not_cross_link() {
        let main = |svc: &str| {
            (
                format!("{svc}/app/main.py"),
                "from fastapi import FastAPI\nfrom app.api import items\napp = FastAPI()\napp.include_router(items.router, prefix=\"/items\")\n".to_owned(),
            )
        };
        let mut files: Vec<(String, String)> = Vec::new();
        for svc in ["svc_a", "svc_b"] {
            files.push((format!("{svc}/app/__init__.py"), String::new()));
            files.push((format!("{svc}/app/api/__init__.py"), String::new()));
            files.push((format!("{svc}/app/api/items.py"), ROUTER_SRC.to_owned()));
            files.push(main(svc));
        }
        let refs: Vec<(&str, &str)> = files
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        let linked = link_sources(&refs);
        for svc in ["svc_a", "svc_b"] {
            let recs = records(&linked, &format!("{svc}/app/api/items.py"));
            assert_eq!(recs.len(), 1, "{svc}: exactly one record");
            assert_eq!(path(recs[0]), "/items/me");
            assert_eq!(
                recs[0].root_app.as_deref(),
                Some(format!("file:///w/{svc}/app/main.py#app").as_str())
            );
        }
    }

    #[test]
    fn loop_variable_and_parameter_includes_bind_nothing() {
        let linked = link_sources(&[
            ("app/items.py", ROUTER_SRC),
            ("app/legacy/old.py", ROUTER_SRC),
            (
                "app/main.py",
                "from fastapi import FastAPI\nfrom app import items\napp = FastAPI()\nfor router in (items.router,):\n    app.include_router(router, prefix=\"/api\")\n\ndef add(app, router):\n    app.include_router(router, prefix=\"/helper\")\n",
            ),
        ]);
        assert_eq!(path(records(&linked, "legacy/old.py")[0]), "<unresolved>");
        assert_eq!(records(&linked, "legacy/old.py").len(), 1);
        assert!(
            !linked
                .included_routers
                .contains(&(uri("file:///w/app/legacy/old.py"), "router".to_owned()))
        );
        assert!(linked.has_unresolved_include);
    }

    #[test]
    fn many_same_named_routers_link_quickly_and_correctly() {
        let n = 400;
        let mut files: Vec<(String, String)> = Vec::new();
        let mut main = String::from("from fastapi import FastAPI\nfrom app.routers import ");
        main.push_str(
            &(0..n)
                .map(|k| format!("r{k}"))
                .collect::<Vec<_>>()
                .join(", "),
        );
        main.push_str("\napp = FastAPI()\n");
        for k in 0..n {
            files.push((format!("app/routers/r{k}.py"), ROUTER_SRC.to_owned()));
            main.push_str(&format!(
                "app.include_router(r{k}.router, prefix=\"/m{k}\")\n"
            ));
        }
        files.push(("app/main.py".to_owned(), main));
        let refs: Vec<(&str, &str)> = files
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        let started = std::time::Instant::now();
        let linked = link_sources(&refs);
        let elapsed = started.elapsed();
        for k in [0usize, 123, 399] {
            let recs = records(&linked, &format!("routers/r{k}.py"));
            assert_eq!(recs.len(), 1);
            assert_eq!(path(recs[0]), format!("/m{k}/me"));
        }
        assert!(
            elapsed < std::time::Duration::from_secs(8),
            "linking 400 same-named routers took {elapsed:?}"
        );
    }

    #[test]
    fn mount_params_do_not_reach_the_mounted_apps_handlers() {
        let linked = link_sources(&[
            (
                "app/tenant.py",
                "from fastapi import FastAPI\ntenant_app = FastAPI()\n\n@tenant_app.get(\"/view\")\ndef view(): ...\n",
            ),
            (
                "app/sub.py",
                "from fastapi import FastAPI\nsub_app = FastAPI()\n\n@sub_app.get(\"/index\")\ndef index(): ...\n",
            ),
            (
                "app/main.py",
                "from fastapi import FastAPI\nfrom app.tenant import tenant_app\nfrom app.sub import sub_app\nfrom app.consts import API\napp = FastAPI()\napp.mount(\"/t/{tenant}\", tenant_app, name=\"tenant\")\napp.mount(API, sub_app, name=\"sub\")\n",
            ),
        ]);
        let view = records(&linked, "tenant.py");
        assert_eq!(path(view[0]), "/t/{tenant}/view");
        assert!(
            view[0].path_params.is_empty(),
            "mount params are not the handler's"
        );
        assert_eq!(view[0].name, "tenant:view");
        let index = records(&linked, "sub.py");
        assert_eq!(index[0].name, "sub:index");
        assert!(linked.route_names.contains_key("sub:index"));
    }

    #[test]
    fn unresolved_routes_flag_ignores_orphans_and_fixture_receivers() {
        let clean = link_sources(&[
            ("app/orphan.py", ROUTER_SRC),
            (
                "tests/test_x.py",
                "def test_it(rt):\n    @rt.get(\"/dyn\")\n    def dyn(): ...\n",
            ),
        ]);
        assert!(!clean.has_unresolved_routes);

        let unresolved_prefix = link_sources(&[
            ("app/users.py", ROUTER_SRC),
            (
                "app/main.py",
                "from fastapi import FastAPI\nfrom app import users\nfrom app.config import settings\napp = FastAPI()\napp.include_router(users.router, prefix=settings.API)\n",
            ),
        ]);
        assert!(unresolved_prefix.has_unresolved_routes);

        let undeclared = link_sources(&[(
            "app/main.py",
            "from fastapi import FastAPI\nfrom elsewhere import app\n\n@app.get(\"/x\")\ndef x(): ...\n",
        )]);
        assert!(undeclared.has_unresolved_routes);
    }

    #[test]
    fn dependency_params_come_from_the_first_file_by_uri() {
        let dep = |params: &str| format!("def get_db({params}): ...\n");
        for _ in 0..8 {
            let linked = link_sources(&[
                ("b_deps.py", &dep("b_param")),
                ("a_deps.py", &dep("a_param")),
            ]);
            assert_eq!(linked.dep_params["get_db"], vec!["a_param".to_owned()]);
        }
    }

    const BASE_RESOURCE: &str = "from fastapi import APIRouter\nclass Resource:\n    def __init__(self):\n        self.router = APIRouter()\n        self.router.add_api_route(\"/\", self.list, methods=[\"GET\"])\n    async def list(self): ...\n";

    #[test]
    fn instance_router_binds_through_base_class() {
        let linked = link_sources(&[
            ("app/base.py", BASE_RESOURCE),
            (
                "app/users.py",
                "from app.base import Resource\nclass UserResource(Resource):\n    pass\n",
            ),
            ("app/orphan.py", ROUTER_SRC),
            (
                "app/main.py",
                "from fastapi import FastAPI\nfrom app.users import UserResource\napp = FastAPI()\napp.include_router(UserResource().router, prefix=\"/users\")\n",
            ),
        ]);
        assert!(
            !linked.has_unresolved_include,
            "{:?}",
            linked.unresolved_include_names
        );
        assert!(
            linked
                .included_routers
                .contains(&(uri("file:///w/app/base.py"), "self.router".to_owned()))
        );
        assert!(
            !linked
                .included_routers
                .contains(&(uri("file:///w/app/orphan.py"), "router".to_owned()))
        );
        assert_eq!(path(records(&linked, "base.py")[0]), "/users/");
    }

    #[test]
    fn instance_variable_and_self_includes_bind_through_base_class() {
        let linked = link_sources(&[
            ("app/base.py", BASE_RESOURCE),
            (
                "app/users.py",
                "from app.base import Resource\nclass UserResource(Resource):\n    pass\n",
            ),
            (
                "app/main.py",
                "from fastapi import FastAPI\nfrom app.users import UserResource\napp = FastAPI()\nres = UserResource()\napp.include_router(res.router, prefix=\"/u\")\n",
            ),
        ]);
        assert!(!linked.has_unresolved_include);
        assert_eq!(path(records(&linked, "base.py")[0]), "/u/");

        let linked = link_sources(&[
            ("app/base.py", BASE_RESOURCE),
            (
                "app/users.py",
                "from fastapi import FastAPI\nfrom app.base import Resource\nclass UserResource(Resource):\n    def mount(self, app: FastAPI):\n        app.include_router(self.router, prefix=\"/s\")\n",
            ),
        ]);
        assert!(!linked.has_unresolved_include);
        assert!(
            linked
                .included_routers
                .contains(&(uri("file:///w/app/base.py"), "self.router".to_owned()))
        );
    }

    #[test]
    fn same_named_instance_routers_of_two_classes_bind_to_their_own_class() {
        let two = "from fastapi import APIRouter\nclass A:\n    def __init__(self):\n        self.router = APIRouter()\n        self.router.add_api_route(\"/a\", self.a, methods=[\"GET\"])\n    def a(self): ...\nclass B:\n    def __init__(self):\n        self.router = APIRouter()\n        self.router.add_api_route(\"/b\", self.b, methods=[\"GET\"])\n    def b(self): ...\n";
        let linked = link_sources(&[
            ("app/res.py", two),
            (
                "app/main.py",
                "from fastapi import FastAPI\nfrom app.res import A, B\napp = FastAPI()\napp.include_router(A().router, prefix=\"/x\")\napp.include_router(B().router, prefix=\"/y\")\n",
            ),
        ]);
        assert!(!linked.has_unresolved_include);
        let mut paths: Vec<&str> = records(&linked, "res.py").iter().map(|r| path(r)).collect();
        paths.sort();
        assert_eq!(paths, ["/x/a", "/y/b"]);
    }

    #[test]
    fn unbound_include_only_names_its_possible_targets() {
        let linked = link_sources(&[
            ("app/orphan.py", ROUTER_SRC),
            (
                "app/main.py",
                "from fastapi import FastAPI\nfrom external_pkg import ext_router\napp = FastAPI()\napp.include_router(ext_router)\n",
            ),
        ]);
        assert!(linked.has_unresolved_include);
        assert!(linked.unresolved_include_names.contains("ext_router"));
        assert!(!linked.unresolved_include_names.contains("router"));
    }

    #[test]
    fn include_prefix_folds_module_constants_across_files() {
        let consts = "API_PREFIX = \"/api\"\nV1 = \"/v1\"\n";
        let linked = link_sources(&[
            ("app/consts.py", consts),
            ("app/users.py", ROUTER_SRC),
            ("app/items.py", ROUTER_SRC),
            ("app/orders.py", ROUTER_SRC),
            ("app/local.py", ROUTER_SRC),
            (
                "app/main.py",
                "from fastapi import FastAPI\nfrom app import consts, users, items, orders, local\nfrom app.consts import API_PREFIX, V1\nLOCAL = \"/loc\"\napp = FastAPI()\napp.include_router(users.router, prefix=f\"{API_PREFIX}/users\")\napp.include_router(items.router, prefix=API_PREFIX + V1)\napp.include_router(orders.router, prefix=consts.API_PREFIX + \"/orders\")\napp.include_router(local.router, prefix=f\"{LOCAL}/x\")\n",
            ),
        ]);
        assert_eq!(path(records(&linked, "users.py")[0]), "/api/users/me");
        assert_eq!(path(records(&linked, "items.py")[0]), "/api/v1/me");
        assert_eq!(path(records(&linked, "orders.py")[0]), "/api/orders/me");
        assert_eq!(path(records(&linked, "local.py")[0]), "/loc/x/me");
    }

    #[test]
    fn include_prefix_with_unknown_constant_stays_unresolved() {
        let linked = link_sources(&[
            ("app/users.py", ROUTER_SRC),
            (
                "app/main.py",
                "from fastapi import FastAPI\nfrom app import users\nfrom app.config import PREFIX\napp = FastAPI()\napp.include_router(users.router, prefix=f\"{PREFIX}/u\")\n",
            ),
        ]);
        assert_eq!(path(records(&linked, "users.py")[0]), "<unresolved>");
    }

    const SETTINGS_SRC: &str = "from pydantic_settings import BaseSettings\nclass Base(BaseSettings):\n    API_V1_STR: str = \"/api/v1\"\nclass Settings(Base):\n    ADMIN: str = \"/admin\"\nsettings = Settings()\n";

    #[test]
    fn settings_attribute_resolves_across_files_with_inheritance() {
        let linked = link_sources(&[
            ("app/core/config.py", SETTINGS_SRC),
            ("app/users.py", ROUTER_SRC),
            ("app/admin.py", ROUTER_SRC),
            ("app/mod.py", ROUTER_SRC),
            (
                "app/main.py",
                "from fastapi import FastAPI\nfrom app import users, admin, mod\nfrom app.core import config\nfrom app.core.config import settings\napp = FastAPI()\napp.include_router(users.router, prefix=settings.API_V1_STR)\napp.include_router(admin.router, prefix=f\"{settings.API_V1_STR}{settings.ADMIN}\")\napp.include_router(mod.router, prefix=config.settings.API_V1_STR + \"/m\")\n",
            ),
        ]);
        assert_eq!(path(records(&linked, "users.py")[0]), "/api/v1/me");
        assert_eq!(path(records(&linked, "admin.py")[0]), "/api/v1/admin/me");
        assert_eq!(path(records(&linked, "mod.py")[0]), "/api/v1/m/me");
    }

    #[test]
    fn router_prefix_and_route_path_fold_imported_constants() {
        let linked = link_sources(&[
            ("app/consts.py", "API = \"/api\"\nITEMS = \"/items\"\n"),
            ("app/core/config.py", SETTINGS_SRC),
            (
                "app/items.py",
                "from fastapi import APIRouter\nfrom app import consts\nfrom app.consts import ITEMS\nfrom app.core.config import settings\nrouter = APIRouter(prefix=consts.API)\nother = APIRouter(prefix=f\"{settings.API_V1_STR}/o\")\n\n@router.get(ITEMS)\ndef list_items(): ...\n\n@other.get(f\"{ITEMS}/{{id}}\")\ndef get_other(): ...\n",
            ),
            (
                "app/main.py",
                "from fastapi import FastAPI\nfrom app import items\napp = FastAPI()\napp.include_router(items.router)\napp.include_router(items.other)\n",
            ),
        ]);
        let recs = records(&linked, "items.py");
        let by_name = |n: &str| recs.iter().find(|r| r.name == n).map(|r| path(r));
        assert_eq!(by_name("list_items"), Some("/api/items"));
        assert_eq!(by_name("get_other"), Some("/api/v1/o/items/{id}"));
    }

    #[test]
    fn mount_path_folds_imported_constant_through_reexport() {
        let linked = link_sources(&[
            ("app/consts.py", "STATIC = \"/static\"\n"),
            ("app/shared.py", "from app.consts import STATIC as S\n"),
            (
                "app/main.py",
                "from fastapi import FastAPI\nfrom starlette.staticfiles import StaticFiles\nfrom app.shared import S\napp = FastAPI()\napp.mount(S, StaticFiles(directory=\"x\"), name=\"static\")\n",
            ),
        ]);
        assert_eq!(path(records(&linked, "main.py")[0]), "/static");
    }

    #[test]
    fn settings_attribute_with_non_literal_default_stays_unresolved() {
        let linked = link_sources(&[
            (
                "app/config.py",
                "import os\nclass Settings:\n    API: str = os.getenv(\"API\")\n    FIELD: str = Field(\"/f\")\n    DYN: str = Field(default=compute())\nsettings = Settings()\n",
            ),
            ("app/users.py", ROUTER_SRC),
            ("app/more.py", ROUTER_SRC),
            ("app/dyn.py", ROUTER_SRC),
            (
                "app/main.py",
                "from fastapi import FastAPI\nfrom app import users, more, dyn\nfrom app.config import settings\napp = FastAPI()\napp.include_router(users.router, prefix=settings.API)\napp.include_router(more.router, prefix=settings.FIELD)\napp.include_router(dyn.router, prefix=settings.DYN)\n",
            ),
        ]);
        assert_eq!(path(records(&linked, "users.py")[0]), "<unresolved>");
        assert_eq!(path(records(&linked, "more.py")[0]), "/f/me");
        assert_eq!(path(records(&linked, "dyn.py")[0]), "<unresolved>");
    }

    #[test]
    fn settings_class_and_const_cycles_terminate_unresolved() {
        let linked = link_sources(&[
            (
                "app/a.py",
                "from app.b import X\nfrom app.b import Cfg as C\nclass Cfg(C):\n    pass\ncfg = Cfg()\n",
            ),
            (
                "app/b.py",
                "from app.a import X\nfrom app.a import Cfg\nclass Cfg2(Cfg): pass\n",
            ),
            ("app/users.py", ROUTER_SRC),
            ("app/users2.py", ROUTER_SRC),
            (
                "app/main.py",
                "from fastapi import FastAPI\nfrom app import users, users2\nfrom app.a import X, cfg\napp = FastAPI()\napp.include_router(users.router, prefix=X)\napp.include_router(users2.router, prefix=cfg.MISSING)\n",
            ),
        ]);
        assert_eq!(path(records(&linked, "users.py")[0]), "<unresolved>");
        assert_eq!(path(records(&linked, "users2.py")[0]), "<unresolved>");
    }

    fn route_paths(linked: &Linked, file: &str) -> Vec<String> {
        let mut v: Vec<String> = records(linked, file)
            .iter()
            .map(|r| format!("{} {}", r.name, path(r)))
            .collect();
        v.sort();
        v
    }

    const FASTAPI_APP: &str = "from fastapi import FastAPI\napp = FastAPI()\n";

    #[test]
    fn lazy_imports_of_one_name_bind_per_function() {
        let main = format!(
            "{FASTAPI_APP}\ndef register_users():\n    from app.api.users import router\n    app.include_router(router, prefix=\"/users\")\n\ndef register_items():\n    from app.api.items import router\n    app.include_router(router, prefix=\"/items\")\n"
        );
        let linked = link_sources(&[
            ("app/api/users.py", ROUTER_SRC),
            ("app/api/items.py", ROUTER_SRC),
            ("app/main.py", main.as_str()),
        ]);
        assert_eq!(route_paths(&linked, "users.py"), ["me /users/me"]);
        assert_eq!(route_paths(&linked, "items.py"), ["me /items/me"]);
        for f in ["users", "items"] {
            assert!(linked.included_routers.contains(&(
                uri(&format!("file:///w/app/api/{f}.py")),
                "router".to_owned()
            )));
        }
        assert!(!linked.has_unresolved_include);
        assert!(!linked.has_dynamic_include);
    }

    #[test]
    fn parameter_include_never_binds_through_another_functions_import() {
        let main = "from fastapi import FastAPI\n\ndef create_app():\n    from app.api.users import router\n    app = FastAPI()\n    app.include_router(router, prefix=\"/u\")\n\ndef add(app, router):\n    app.include_router(router, prefix=\"/helper\")\n";
        let linked = link_sources(&[
            ("app/api/users.py", ROUTER_SRC),
            ("app/legacy.py", ROUTER_SRC),
            ("app/main.py", main),
        ]);
        assert_eq!(route_paths(&linked, "users.py"), ["me /u/me"]);
        assert_eq!(route_paths(&linked, "legacy.py"), ["me <unresolved>"]);
        assert!(
            !linked
                .included_routers
                .contains(&(uri("file:///w/app/legacy.py"), "router".to_owned()))
        );
        assert!(linked.has_dynamic_include);
    }

    #[test]
    fn same_named_module_in_another_folder_does_not_bind() {
        let main = format!(
            "{FASTAPI_APP}from routers import users\napp.include_router(users.router, prefix=\"/u\")\n"
        );
        let linked = link_sources(&[
            ("routers/users.py", ROUTER_SRC),
            ("legacy/routers/users.py", ROUTER_SRC),
            ("main.py", main.as_str()),
        ]);
        assert_eq!(route_paths(&linked, "w/routers/users.py"), ["me /u/me"]);
        assert_eq!(
            route_paths(&linked, "legacy/routers/users.py"),
            ["me <unresolved>"]
        );
        assert!(!linked.included_routers.contains(&(
            uri("file:///w/legacy/routers/users.py"),
            "router".to_owned()
        )));
    }

    #[test]
    fn factory_made_routers_have_unknown_prefixes() {
        let src = "from fastapi import APIRouter, FastAPI\n\ndef make_router(prefix):\n    return APIRouter(prefix=prefix)\n\nusers = make_router(\"/users\")\nitems = make_router(\"/items\")\napp = FastAPI()\napp.include_router(users, prefix=\"/api\")\napp.include_router(items, prefix=\"/api\")\n\n@users.get(\"/{obj_id}\")\ndef get_user(obj_id): ...\n\n@items.get(\"/{obj_id}\")\ndef get_item(obj_id): ...\n";
        let linked = link_sources(&[("app/main.py", src)]);
        assert_eq!(
            route_paths(&linked, "main.py"),
            ["get_item <unresolved>", "get_user <unresolved>"]
        );
    }

    #[test]
    fn cross_file_router_subclass_and_factory() {
        let base = "from fastapi import APIRouter\n\nclass AuditedRouter(APIRouter):\n    pass\n\ndef make_router(prefix):\n    return APIRouter(prefix=prefix)\n";
        let items = "from app.base import AuditedRouter\nrouter = AuditedRouter(prefix=\"/items\")\n\n@router.get(\"/{item_id}\")\ndef get_item(item_id): ...\n";
        let plain = "from app.base import AuditedRouter\nrouter = AuditedRouter()\n\n@router.get(\"/p\")\ndef get_plain(): ...\n";
        let made = "from app.base import make_router\nrouter = make_router(\"/made\")\n\n@router.get(\"/m\")\ndef get_made(): ...\n";
        let main = format!(
            "{FASTAPI_APP}from app import items, plain, made\napp.include_router(items.router, prefix=\"/api/v1\")\napp.include_router(plain.router, prefix=\"/api/v1\")\napp.include_router(made.router, prefix=\"/api/v1\")\n"
        );
        let linked = link_sources(&[
            ("app/base.py", base),
            ("app/items.py", items),
            ("app/plain.py", plain),
            ("app/made.py", made),
            ("app/main.py", main.as_str()),
        ]);
        assert_eq!(
            route_paths(&linked, "items.py"),
            ["get_item /api/v1/items/{item_id}"]
        );
        assert_eq!(route_paths(&linked, "plain.py"), ["get_plain <unresolved>"]);
        assert_eq!(route_paths(&linked, "made.py"), ["get_made <unresolved>"]);
    }

    #[test]
    fn imported_router_names_need_workspace_or_framework_evidence() {
        let lib = "from litellm import Router\nfrom aiogram import Router as TgRouter\nrouter = Router(model_list=[])\ntg_router = TgRouter()\n\n@router.get(\"/x\")\ndef x(): ...\n";
        let mine = "from fastapi import APIRouter\n\nclass Router(APIRouter):\n    pass\n";
        let uses = "from mylib import Router\nrouter = Router(prefix=\"/m\")\n\n@router.get(\"/y\")\ndef y(): ...\n";
        let main = format!(
            "{FASTAPI_APP}from app import uses\napp.include_router(uses.router, prefix=\"/api\")\n"
        );
        let linked = link_sources(&[
            ("app/lib.py", lib),
            ("mylib/__init__.py", mine),
            ("app/uses.py", uses),
            ("app/main.py", main.as_str()),
        ]);
        // litellm/aiogram routers are no declaration: nothing to report as orphan or include.
        assert_eq!(route_paths(&linked, "lib.py"), ["x <unresolved>"]);
        assert!(
            linked
                .included_routers
                .iter()
                .all(|(u, _)| !u.as_str().ends_with("lib.py"))
        );
        // A workspace class deriving from APIRouter is one.
        assert_eq!(route_paths(&linked, "uses.py"), ["y /api/m/y"]);
    }

    #[test]
    fn dynamic_includes_are_flagged_and_plain_ones_are_not() {
        let dynamic = |main: &str| {
            link_sources(&[("app/items.py", ROUTER_SRC), ("app/main.py", main)]).has_dynamic_include
        };
        let head = "from fastapi import FastAPI\nfrom app import items\nfrom ext import ext_router\napp = FastAPI()\n";
        assert!(dynamic(&format!(
            "{head}ROUTERS = {{\"/i\": items.router}}\nfor prefix, r in ROUTERS.items():\n    app.include_router(r, prefix=prefix)\n"
        )));
        assert!(dynamic(&format!(
            "{head}def add(app, router):\n    app.include_router(router)\n"
        )));
        assert!(dynamic(&format!(
            "{head}for m in (items,):\n    app.include_router(m.router)\n"
        )));
        assert!(dynamic(&format!("{head}app.include_router(ROUTERS[0])\n")));
        assert!(!dynamic(&format!(
            "{head}app.include_router(items.router)\napp.include_router(ext_router)\n"
        )));
        assert!(!dynamic(
            "from fastapi import APIRouter, FastAPI\nclass Svc:\n    def __init__(self):\n        self.router = APIRouter()\n    def mount(self, app):\n        app.include_router(self.router)\n"
        ));
    }

    #[test]
    fn class_body_receiver_of_unknown_object_is_blocked_like_module_level() {
        let lib = "from lib import ext\n\nclass V:\n    @ext.get(\"/x\")\n    def x(self): ...\n";
        let func = "from lib import ext\n\ndef f():\n    @ext.get(\"/x\")\n    def x(): ...\n";
        assert!(link_sources(&[("a.py", lib)]).has_unresolved_routes);
        assert!(!link_sources(&[("a.py", func)]).has_unresolved_routes);
    }

    #[test]
    fn class_body_router_is_not_the_module_router() {
        let src = "from fastapi import APIRouter, FastAPI\nrouter = APIRouter(prefix=\"/items\")\n\n@router.get(\"/\")\ndef list_items(): ...\n\nclass UserView:\n    router = APIRouter(prefix=\"/users\")\n\n    @router.get(\"/\")\n    def index(self): ...\n\napp = FastAPI()\napp.include_router(router)\napp.include_router(UserView.router)\n";
        let linked = link_sources(&[("app/main.py", src)]);
        assert_eq!(
            route_paths(&linked, "main.py"),
            ["index /users/", "list_items /items/"]
        );
        assert!(!linked.has_unresolved_include);
    }

    #[test]
    fn middleware_is_attributed_to_the_app_of_its_function() {
        let linked = link_sources(&[(
            "app/factories.py",
            "from fastapi import FastAPI\n\ndef make_a():\n    app = FastAPI()\n    app.add_middleware(AMiddleware)\n\n    @app.get(\"/a\")\n    def a(): ...\n    return app\n\ndef make_b():\n    app = FastAPI()\n    app.add_middleware(BMiddleware)\n\n    @app.get(\"/b\")\n    def b(): ...\n    return app\n",
        )]);
        let mw = |handler: &str| {
            linked
                .route_index
                .values()
                .flatten()
                .find(|r| r.name == handler)
                .map(|r| r.middleware.clone())
        };
        assert_eq!(mw("a"), Some(vec!["AMiddleware".to_owned()]));
        assert_eq!(mw("b"), Some(vec!["BMiddleware".to_owned()]));
    }
}
