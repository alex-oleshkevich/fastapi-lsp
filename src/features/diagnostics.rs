use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};
use tower_lsp_server::ls_types::{
    Diagnostic, DiagnosticRelatedInformation, DiagnosticSeverity, DiagnosticTag, Location,
    NumberOrString, Position, Range, Uri,
};

use crate::offset::Encoding;
use crate::parsing::env::env_key_eq;
use crate::state::{
    FileFacts, Linked, Method, NodeId, PrefixValue, ResolvedPath, RouteRecord, WorkspaceState,
};

/// Built-in env keys that are never flagged as undefined (REQ-ENV-06 allowlist).
static OS_CI_ALLOWLIST: &[&str] = &[
    // POSIX / common OS
    "HOME",
    "PATH",
    "USER",
    "PORT",
    "HOSTNAME",
    "PWD",
    "SHELL",
    "TERM",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "TZ",
    // GitHub Actions
    "CI",
    "GITHUB_ACTIONS",
    "GITHUB_TOKEN",
    "GITHUB_SHA",
    "GITHUB_REF",
    "GITHUB_RUN_ID",
    "GITHUB_RUN_NUMBER",
    "GITHUB_WORKSPACE",
    "GITHUB_ACTOR",
    "GITHUB_REPOSITORY",
    "GITHUB_EVENT_NAME",
    // GitLab CI
    "GITLAB_CI",
    "CI_JOB_TOKEN",
    "CI_COMMIT_SHA",
    "CI_PROJECT_ID",
    // CircleCI
    "CIRCLECI",
    "CIRCLE_SHA1",
    "CIRCLE_BRANCH",
    // Travis
    "TRAVIS",
    "TRAVIS_COMMIT",
    "TRAVIS_BRANCH",
    // Docker / container
    "DOCKER_HOST",
    // Python
    "PYTHONPATH",
    "DJANGO_SETTINGS_MODULE",
    // pytest
    "PYTEST_CURRENT_TEST",
    "PYTEST_VERSION",
    "PYTEST_XDIST_WORKER",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_RUNTIME_DIR",
];

/// Returns true when `key` should be suppressed (OS/CI built-in or user-ignored).
pub fn is_env_key_ignored(key: &str, user_ignore: &[String]) -> bool {
    let key_upper = key.to_uppercase();
    if OS_CI_ALLOWLIST.contains(&key_upper.as_str()) {
        return true;
    }
    user_ignore.iter().any(|ig| ig.to_uppercase() == key_upper)
}

pub fn compute(state: &WorkspaceState, uri: &Uri, env_ignore: &[String]) -> Vec<Diagnostic> {
    // Clone out of the DashMap and drop the guard immediately. Holding this `get`
    // Ref while the body re-locks file_facts via iter()/get() on the same shard
    // deadlocks under a concurrent writer (parking_lot RwLock is write-preferring).
    let facts = match state.file_facts.get(uri) {
        Some(f) => f.clone(),
        None => return vec![],
    };
    let linked = state.linked.load();
    let enc = state.get_encoding();

    let mut diags = vec![];

    // env/undefined-key: no env files at all means there is no source to compare against,
    // so absence cannot be proven (REQ-ENV-01).
    if !state.env_file_entries.is_empty() {
        for site in &facts.env_lookups {
            if site.has_default {
                continue;
            }
            if is_env_key_ignored(&site.key, env_ignore) {
                continue;
            }
            if linked
                .env_index
                .keys()
                .any(|k| env_key_eq(k, &site.key, false))
            {
                continue;
            }
            diags.push(undefined_key_diag(&site.key, site.key_range));
        }
    }

    // settings/env-key-missing: silent without any key from the settings env files.
    // pydantic-settings matches keys case-insensitively by default.
    if !linked.env_file_keys.is_empty() {
        for cls in &facts.settings_classes {
            for field in &cls.fields {
                if field.has_default {
                    continue;
                }
                let Some(key) = &field.env_key else { continue };
                if is_env_key_ignored(key, env_ignore) {
                    continue;
                }
                if linked
                    .env_file_keys
                    .iter()
                    .any(|k| env_key_eq(k, key, false))
                {
                    continue;
                }
                diags.push(settings_missing_env_diag(key, field.range));
            }
        }
    }

    for view in &facts.view_responses {
        if !view.has_no_content_status {
            continue;
        }
        diags.extend(
            view.non_none_return_ranges
                .iter()
                .copied()
                .map(no_content_return_diag),
        );
    }

    for dep_ref in &facts.dep_refs {
        if dep_ref.is_called
            && !dep_ref.name.is_empty()
            && linked.proven_dep_names.contains(dep_ref.name.as_str())
        {
            diags.push(depends_called_diag(dep_ref.range));
        }
    }

    // di/cycle: for each dep_def in this file that is a cycle member, find the
    // dep_ref inside that function that continues the cycle.
    for def in &facts.dep_defs {
        if let Some(cycle) = linked.dep_cycle_map.get(&def.node_id) {
            diags.extend(di_cycle_diags_for_member(
                &def.name,
                &facts.dep_refs,
                cycle,
                uri,
                state,
            ));
        }
    }

    // di/override-unused: an override site whose name resolves to nothing in the
    // dep graph — the override can never take effect (REQ-DI-05).
    // `dep_params` has one entry per dependency definition in the workspace. Dotted keys
    // (`deps.get_db`) resolve by their last segment, and an import alias resolves to the
    // original name (`from deps import get_db as db`).
    for site in &facts.override_sites {
        if site.name.is_empty() {
            continue;
        }
        let last = site.name.rsplit('.').next().unwrap_or(&site.name);
        let resolved = facts
            .import_alias_originals
            .get(last)
            .map(String::as_str)
            .unwrap_or(last);
        if !linked.dep_params.contains_key(resolved) {
            diags.push(override_unused_diag(&site.name, site.range));
        }
    }

    // route/router-not-included, route/include-before-routes, route/prefix-* (this file).
    diags.extend(declaration_diags(state, uri, &linked, &facts));

    // Cross-route checks: duplicate, shadowed, duplicate-name, duplicate-operation-id,
    // path-param-marker (REQ-DIAG-05/07).
    diags.extend(cross_route_diags(state, uri, &linked));

    // route/param-missing-arg + route/arg-missing-param (REQ-DIAG-03/04)
    diags.extend(route_param_checks(uri, &linked, enc));

    // model/unknown-response-model (REQ-DIAG: catalog §3.2)
    diags.extend(model_unknown_response_model_checks(
        state, uri, &linked, &facts,
    ));

    // tpl/missing-template (REQ-TPL-05): gated on the index being non-empty (P4).
    // An empty index means either no roots are configured or the initial scan hasn't finished —
    // in both cases we can't prove absence, so we stay silent. A ref made on a known env is
    // checked only against that env's own directories (plus configured roots); when not all
    // of them are statically known (computed paths, PackageLoader, DictLoader, roots outside
    // the workspace) the index cannot tell where that env really looks, so it stays silent.
    // Refs without env information use the union index.
    for tpl in &facts.templates {
        let index = match tpl
            .env_var
            .as_ref()
            .and_then(|var| linked.template_envs.get(&(uri.clone(), var.clone())))
        {
            Some(env) if !env.resolved => continue,
            Some(env) => &env.index,
            None => {
                if let Some(var) = &tpl.env_var
                    && facts
                        .template_envs
                        .iter()
                        .any(|e| &e.var_name == var && !e.dirs_resolved())
                {
                    continue;
                }
                &linked.template_index
            }
        };
        if index.is_empty() || index.contains_key(&tpl.path) {
            continue;
        }
        let suggestion = index
            .keys()
            .map(|k| k.as_str())
            .filter(|k| edit_distance(k, &tpl.path) <= 2)
            .min_by(|a, b| {
                edit_distance(a, &tpl.path)
                    .cmp(&edit_distance(b, &tpl.path))
                    .then_with(|| a.cmp(b))
            });
        diags.push(missing_template_diag(&tpl.path, suggestion, tpl.range));
    }

    // url/unknown-name + url/param-mismatch (REQ-DIAG-06), anchored on the name string.
    // An unresolvable mount (library ASGI app) may own any name, so unknown-name stays silent.
    for site in &facts.url_for_sites {
        if site.name.is_empty() {
            continue;
        }
        let anchor = site.name_range.unwrap_or(site.range);
        match linked.route_names.get(&site.name) {
            None => {
                if !linked.unresolvable_mounts {
                    diags.push(url_unknown_name_diag(&site.name, anchor));
                }
            }
            Some(route_ids) => {
                // url/param-mismatch: skip when **splat kwargs are present (REQ-DIAG-06)
                if site.has_splat_kwargs {
                    continue;
                }
                // Compare against the first fully-resolved non-mount route record for this name.
                // Mount routes are excluded — their param signature is not statically known (P4).
                let record = route_ids.iter().find_map(|id| {
                    linked.route_index.get(id)?.iter().find(|r| {
                        matches!(r.resolved_path, ResolvedPath::Resolved(_))
                            && r.method != Method::Mount
                    })
                });
                if let Some(record) = record {
                    // The full URL (mount prefixes included); `record.path_params` only holds
                    // what the handler can bind.
                    let full_params = crate::util::extract_path_params(path_str(record));
                    let expected: HashSet<&str> =
                        full_params.iter().map(|p| p.name.as_str()).collect();
                    let provided: HashSet<&str> =
                        site.kwarg_names.iter().map(|k| k.as_str()).collect();
                    let mut missing: Vec<&str> = expected.difference(&provided).copied().collect();
                    let mut extra: Vec<&str> = provided.difference(&expected).copied().collect();
                    missing.sort_unstable();
                    extra.sort_unstable();
                    if !missing.is_empty() || !extra.is_empty() {
                        diags.push(url_param_mismatch_diag(
                            &site.name,
                            &missing,
                            &extra,
                            anchor,
                            route_location(record),
                        ));
                    }
                }
            }
        }
    }

    // The token URL can only be proven unknown when no include, mount or route is opaque:
    // an unlinked route may be the very one the reference points at (REQ-DIAG-21).
    let routes_fully_linked = !linked.has_unresolved_include
        && !linked.unresolvable_mounts
        && !linked.has_unresolved_routes;

    // oauth2/unknown-token-url (REQ-DIAG-21): tokenUrl/authorizationUrl references a missing route.
    if routes_fully_linked {
        for site in &facts.security_scheme_sites {
            let matched = linked
                .route_index
                .values()
                .flat_map(|records| records.iter())
                .any(|r| matches!(&r.resolved_path, ResolvedPath::Resolved(p) if p == &site.path));
            if !matched {
                diags.push(unknown_token_url_diag(&site.path, site.range));
            }
        }
    }

    // test/unknown-path (REQ-TLINK-04): opt-in, disabled by default.
    // Calls whose path cannot be resolved to one shape (ambiguous f-strings) never fire.
    let test_unknown_paths = state
        .config
        .try_read()
        .map(|c| c.features.test_unknown_paths)
        .unwrap_or(false);
    if test_unknown_paths && routes_fully_linked {
        for call in &facts.client_calls {
            if linked
                .ambiguous_client_calls
                .contains(&(uri.clone(), call.range))
            {
                continue;
            }
            let matched = linked
                .call_site_index
                .get(&(uri.clone(), call.range))
                .map(|v| !v.is_empty())
                .unwrap_or(false);
            if !matched {
                let suggestion = suggest_route_path(&call.path, &linked);
                diags.push(test_unknown_path_diag(
                    &call.path,
                    suggestion,
                    call.path_range,
                ));
            }
        }
    }

    ensure_data(diags)
}

/// Give every diagnostic a `data` payload carrying at least its `code` (REQ-DIAG-09), so quick
/// fixes can dispatch on `data.code` without re-deriving it. Richer payloads set by the
/// builders are kept as is.
fn ensure_data(mut diags: Vec<Diagnostic>) -> Vec<Diagnostic> {
    for d in &mut diags {
        if d.data.is_none()
            && let Some(NumberOrString::String(code)) = &d.code
        {
            d.data = Some(json!({ "code": code }));
        }
    }
    diags
}

fn location_json(loc: &Location) -> Value {
    json!({ "uri": loc.uri.as_str(), "range": loc.range })
}

/// Nearest known route path for an unmatched test-client path: same segment count, parameter
/// segments match anything, literal segments within edit distance 2 in total.
fn suggest_route_path<'a>(call_path: &str, linked: &'a Linked) -> Option<&'a str> {
    let path = call_path.split(['?', '#']).next().unwrap_or(call_path);
    linked
        .route_index
        .values()
        .flatten()
        .filter_map(|r| match &r.resolved_path {
            ResolvedPath::Resolved(p) => Some(p.as_str()),
            ResolvedPath::Unresolved => None,
        })
        .filter_map(|p| path_distance(path, p).map(|d| (d, p)))
        .filter(|(d, _)| *d > 0)
        .min_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)))
        .map(|(_, p)| p)
}

fn path_distance(call_path: &str, route_path: &str) -> Option<usize> {
    let mut call = call_path.split('/');
    let mut route = route_path.split('/');
    let mut total = 0usize;
    loop {
        match (call.next(), route.next()) {
            (None, None) => return Some(total),
            (Some(c), Some(r)) => {
                if is_param_segment(r) {
                    continue;
                }
                let d = edit_distance(c, r);
                if d == usize::MAX {
                    return None;
                }
                total += d;
                if total > 2 {
                    return None;
                }
            }
            _ => return None,
        }
    }
}

/// Build `di/cycle` diagnostics for a single cycle member (`member_func`) in `uri`.
fn di_cycle_diags_for_member(
    member_func: &str,
    dep_refs: &[crate::state::DepRef],
    cycle: &[NodeId],
    uri: &Uri,
    state: &WorkspaceState,
) -> Vec<Diagnostic> {
    let mut diags = vec![];

    // Build the display path: "get_a → get_b → get_a"
    let cycle_names: Vec<String> = cycle_node_names(cycle, state);
    if cycle_names.is_empty() {
        return diags;
    }
    let mut path_parts = cycle_names.clone();
    // Close the loop by appending the first name again
    if let Some(first) = cycle_names.first() {
        path_parts.push(first.clone());
    }
    let cycle_path = path_parts.join(" → ");
    let message = format!("Dependency cycle: {cycle_path}.");

    // Find the dep_refs inside this function whose target is the next member in the cycle.
    let next_in_cycle: HashSet<String> = cycle
        .iter()
        .filter_map(|id| dep_node_name(id, state))
        .collect();

    for dep_ref in dep_refs {
        if dep_ref.containing_func.as_deref() != Some(member_func) {
            continue;
        }
        if dep_ref.name.is_empty() || !next_in_cycle.contains(&dep_ref.name) {
            continue;
        }
        // Build relatedInformation: locations of other cycle members' def sites
        let related = cycle
            .iter()
            .filter(|id| dep_node_name(id, state).as_deref() != Some(member_func))
            .filter_map(|id| {
                let name = dep_node_name(id, state)?;
                let msg = format!("also in cycle: {name}");
                Some(DiagnosticRelatedInformation {
                    location: Location {
                        uri: id.uri.clone(),
                        range: id.range,
                    },
                    message: msg,
                })
            })
            .collect::<Vec<_>>();
        diags.push(di_cycle_diag(dep_ref.range, &message, related, uri.clone()));
    }

    diags
}

/// Look up the display name for a dep NodeId by searching dep_defs across all files.
fn dep_node_name(id: &NodeId, state: &WorkspaceState) -> Option<String> {
    let facts = state.file_facts.get(&id.uri)?;
    facts
        .dep_defs
        .iter()
        .find(|d| d.node_id == *id)
        .map(|d| d.name.clone())
}

fn cycle_node_names(cycle: &[NodeId], state: &WorkspaceState) -> Vec<String> {
    cycle
        .iter()
        .filter_map(|id| {
            let facts = state.file_facts.get(&id.uri)?;

            facts
                .dep_defs
                .iter()
                .find(|d| d.node_id == *id)
                .map(|d| d.name.clone())
        })
        .collect()
}

pub fn di_cycle_diag(
    range: Range,
    message: &str,
    related: Vec<DiagnosticRelatedInformation>,
    _uri: Uri,
) -> Diagnostic {
    Diagnostic {
        range,
        severity: Some(DiagnosticSeverity::ERROR),
        code: Some(NumberOrString::String("di/cycle".to_owned())),
        source: Some("fastapi-lsp".to_owned()),
        message: message.to_owned(),
        related_information: if related.is_empty() {
            None
        } else {
            Some(related)
        },
        ..Default::default()
    }
}

pub fn url_unknown_name_diag(name: &str, range: Range) -> Diagnostic {
    Diagnostic {
        range,
        severity: Some(DiagnosticSeverity::WARNING),
        code: Some(NumberOrString::String("url/unknown-name".to_owned())),
        source: Some("fastapi-lsp".to_owned()),
        message: format!("Unknown route name: {name}."),
        ..Default::default()
    }
}

pub fn url_param_mismatch_diag(
    name: &str,
    missing: &[&str],
    extra: &[&str],
    range: Range,
    route_loc: Location,
) -> Diagnostic {
    let mut parts = vec![];
    if !missing.is_empty() {
        parts.push(format!("missing: {}", missing.join(", ")));
    }
    if !extra.is_empty() {
        parts.push(format!("extra: {}", extra.join(", ")));
    }
    Diagnostic {
        range,
        severity: Some(DiagnosticSeverity::WARNING),
        code: Some(NumberOrString::String("url/param-mismatch".to_owned())),
        source: Some("fastapi-lsp".to_owned()),
        message: format!("Wrong url_for arguments for {name}: {}.", parts.join("; ")),
        related_information: Some(vec![DiagnosticRelatedInformation {
            location: route_loc.clone(),
            message: format!("route {name} defined here"),
        }]),
        data: Some(json!({
            "code": "url/param-mismatch",
            "route": name,
            "missing": missing,
            "extra": extra,
            "route_location": location_json(&route_loc),
        })),
        ..Default::default()
    }
}

fn no_content_return_diag(range: Range) -> Diagnostic {
    Diagnostic {
        range,
        severity: Some(DiagnosticSeverity::ERROR),
        code: Some(NumberOrString::String("route/no-content-return".to_owned())),
        source: Some("fastapi-lsp".to_owned()),
        message: "HTTP 204 No Content route must return None.".to_owned(),
        ..Default::default()
    }
}

// ── Declaration checks (this file's routers and includes) ─────────────────────

/// Emit the checks that need only this file's declarations plus the link-time include graph:
///
/// - `route/router-not-included`: a router bound by no `include_router`/`mount`/`routes=[..]`.
///   Silenced by an unbound include that could be its target (same-named, or a router declared
///   inside a function/class) and by deliberate exports (`__all__`, package `__init__`
///   re-export), REQ-DIAG-08.
/// - `route/include-before-routes`: FastAPI copies a router's routes when `include_router` runs,
///   so routes added to the router afterwards are never served.
/// - `route/prefix-no-leading-slash` / `route/prefix-trailing-slash`: FastAPI asserts router
///   and include prefixes start with `/` and do not end with `/` (empty is allowed).
fn declaration_diags(
    state: &WorkspaceState,
    uri: &Uri,
    linked: &Linked,
    facts: &FileFacts,
) -> Vec<Diagnostic> {
    let mut diags = vec![];

    for router in linked.routers_of(facts) {
        if linked.has_dynamic_include {
            break;
        }
        if linked
            .included_routers
            .contains(&(uri.clone(), router.name.clone()))
        {
            continue;
        }
        if linked.has_unresolved_include {
            let attr = router.name.rsplit('.').next().unwrap_or(&router.name);
            if router.scope.is_some() || linked.unresolved_include_names.contains(attr) {
                continue;
            }
        }
        if exported_externally(state, uri, facts, &router.name) {
            continue;
        }
        diags.push(router_not_included_diag(&router.name, router.range));
    }

    // Module-level include before a module-level route on the same router. Inside a function
    // the call order says nothing about runtime order, so those stay silent.
    for inc in facts
        .includes
        .iter()
        .filter(|i| !i.is_mount && facts.runs_at_import(i.scope.as_deref()))
    {
        if !facts
            .routers
            .iter()
            .any(|r| r.name == inc.target && r.scope.is_none())
        {
            continue;
        }
        // Routes in a class body run at import time too, unless the class declares a router
        // of that name itself (then the route belongs to that one).
        let later_route = facts.routes.iter().find(|r| {
            r.object_name == inc.target
                && facts.runs_at_import(r.scope.as_deref())
                && !facts
                    .routers
                    .iter()
                    .any(|d| d.name == r.object_name && d.scope.is_some() && d.scope == r.scope)
                && r.block_range.start > inc.range.end
        });
        if let Some(route) = later_route {
            diags.push(include_before_routes_diag(
                &inc.target,
                inc.range,
                Location {
                    uri: uri.clone(),
                    range: route.path_range.unwrap_or(route.handler_range),
                },
            ));
        }
    }

    for router in linked.routers_of(facts) {
        prefix_diags(
            &router.prefix,
            router.prefix_range.unwrap_or(router.range),
            &mut diags,
        );
    }
    for inc in facts.includes.iter().filter(|i| !i.is_mount) {
        prefix_diags(
            &inc.prefix,
            inc.prefix_range.unwrap_or(inc.range),
            &mut diags,
        );
    }

    diags
}

/// A router named in its module's `__all__`, or re-exported by a package `__init__.py` that
/// lists it in its own `__all__` (a plain `from .routes import router` is not an export),
/// is a library export: something outside the scan may
/// include it.
fn exported_externally(state: &WorkspaceState, uri: &Uri, facts: &FileFacts, name: &str) -> bool {
    if facts.dunder_all.iter().any(|n| n == name) {
        return true;
    }
    state.file_facts.iter().any(|entry| {
        let init = entry.key();
        init != uri
            && init.path().as_str().ends_with("/__init__.py")
            && entry.value().imported_from.iter().any(|(local, module)| {
                entry.value().dunder_all.iter().any(|n| n == local) && {
                    let original = entry
                        .value()
                        .import_alias_originals
                        .get(local)
                        .map_or(local.as_str(), String::as_str);
                    original == name && crate::linking::module_names_file(module, init, uri)
                }
            })
    })
}

fn prefix_diags(prefix: &PrefixValue, range: Range, diags: &mut Vec<Diagnostic>) {
    let PrefixValue::Literal(p) = prefix else {
        return;
    };
    if p.is_empty() {
        return;
    }
    if !p.starts_with('/') {
        diags.push(prefix_diag("route/prefix-no-leading-slash", p, range));
    }
    if p.ends_with('/') {
        diags.push(prefix_diag("route/prefix-trailing-slash", p, range));
    }
}

fn prefix_diag(code: &str, prefix: &str, range: Range) -> Diagnostic {
    let message = if code == "route/prefix-no-leading-slash" {
        format!("Router prefix must start with '/': \"{prefix}\".")
    } else {
        format!("Router prefix must not end with '/': \"{prefix}\".")
    };
    Diagnostic {
        range,
        severity: Some(DiagnosticSeverity::WARNING),
        code: Some(NumberOrString::String(code.to_owned())),
        source: Some("fastapi-lsp".to_owned()),
        message,
        data: Some(json!({ "code": code, "prefix": prefix })),
        ..Default::default()
    }
}

pub fn include_before_routes_diag(router: &str, range: Range, first_route: Location) -> Diagnostic {
    Diagnostic {
        range,
        severity: Some(DiagnosticSeverity::WARNING),
        code: Some(NumberOrString::String(
            "route/include-before-routes".to_owned(),
        )),
        source: Some("fastapi-lsp".to_owned()),
        message: format!(
            "include_router({router}) runs before routes are added to {router}; those routes are not served."
        ),
        related_information: Some(vec![DiagnosticRelatedInformation {
            location: first_route,
            message: "route added after the include".to_owned(),
        }]),
        ..Default::default()
    }
}

// ── Cross-route checks ────────────────────────────────────────────────────────

/// Squiggle anchor of a route: the decorator's path literal, else the first line of the handler.
fn route_anchor(record: &RouteRecord) -> Range {
    record.path_range.unwrap_or_else(|| {
        let start = record.handler.range.start;
        Range {
            start,
            end: Position::new(start.line + 1, 0),
        }
    })
}

fn route_location(record: &RouteRecord) -> Location {
    Location {
        uri: record.handler.uri.clone(),
        range: route_anchor(record),
    }
}

fn same_handler(a: &RouteRecord, b: &RouteRecord) -> bool {
    a.handler.uri == b.handler.uri && a.handler.range == b.handler.range
}

fn is_resolved(record: &RouteRecord) -> bool {
    matches!(record.resolved_path, ResolvedPath::Resolved(_))
}

/// Emit route/duplicate, route/shadowed, route/duplicate-name, route/duplicate-operation-id and
/// route/path-param-marker diagnostics for routes whose handlers live in `uri`.
/// Duplicate and shadowed checks compare only routes reachable from the same root app and
/// the same method, and report both ends.
fn cross_route_diags(state: &WorkspaceState, uri: &Uri, linked: &Linked) -> Vec<Diagnostic> {
    let file_records: Vec<&RouteRecord> = linked
        .route_index
        .values()
        .flatten()
        .filter(|r| &r.handler.uri == uri)
        .collect();
    if file_records.is_empty() {
        return vec![];
    }
    let mut diags = vec![];

    // Candidates for duplicate/shadow comparison: same root app (known) and same method.
    // Only the groups holding a record of this file are collected, in registration order.
    let mut wanted: HashSet<(&str, &Method)> = HashSet::new();
    for rec in file_records.iter().filter(|r| is_resolved(r)) {
        if let Some(root) = rec.root_app.as_deref() {
            wanted.insert((root, &rec.method));
        }
    }
    let mut members: HashMap<(&str, &Method), Vec<&RouteRecord>> = HashMap::new();
    for r in linked.route_index.values().flatten() {
        if let Some(root) = r.root_app.as_deref()
            && is_resolved(r)
            && wanted.contains(&(root, &r.method))
        {
            members.entry((root, &r.method)).or_default().push(r);
        }
    }
    let groups: HashMap<(&str, &Method), GroupIndex> = members
        .into_iter()
        .map(|(key, mut group)| {
            group.sort_by(|a, b| a.ordinal.cmp(&b.ordinal).then_with(|| a.id.cmp(&b.id)));
            (key, GroupIndex::new(group))
        })
        .collect();

    // ── route/duplicate + route/shadowed (REQ-DIAG-05) ───────────────────────
    for rec in file_records.iter().copied().filter(|r| is_resolved(r)) {
        let Some(root) = rec.root_app.as_deref() else {
            continue;
        };
        let Some(group) = groups.get(&(root, &rec.method)) else {
            continue;
        };
        let path = path_str(rec);

        // Same pattern registered twice: the earliest other registration is the reference.
        if let Some(other) = group
            .same_pattern_records(path)
            .iter()
            .copied()
            .find(|o| !same_handler(o, rec))
        {
            let related_message = if other.ordinal < rec.ordinal {
                "first registration here"
            } else {
                "duplicate registration here"
            };
            diags.push(route_duplicate_diag(
                route_anchor(rec),
                &format!("{} {}", rec.method, path),
                route_location(other),
                related_message,
            ));
        }

        // An earlier route whose pattern accepts every request this route would receive.
        let shadower = group
            .shadowers_of(path)
            .into_iter()
            .filter(|o| {
                o.ordinal < rec.ordinal && !same_handler(o, rec) && !same_pattern(path_str(o), path)
            })
            .min_by(|a, b| a.ordinal.cmp(&b.ordinal).then_with(|| a.id.cmp(&b.id)));
        if let Some(other) = shadower {
            let mut d = route_shadowed_diag(
                route_anchor(rec),
                path,
                path_str(other),
                route_location(other),
            );
            if let Some(Value::Object(data)) = d.data.as_mut() {
                data.insert(
                    "shadower_block".to_owned(),
                    json!({ "uri": other.handler.uri.as_str(), "range": other.block_range }),
                );
            }
            diags.push(d);
        }

        // The other end: this route shadows later ones.
        let mut shadowed: Vec<&RouteRecord> = group
            .shadowed_by(path)
            .into_iter()
            .filter(|o| {
                o.ordinal > rec.ordinal && !same_handler(o, rec) && !same_pattern(path_str(o), path)
            })
            .collect();
        shadowed.sort_by(|a, b| a.ordinal.cmp(&b.ordinal).then_with(|| a.id.cmp(&b.id)));
        if let Some(first) = shadowed.first() {
            diags.push(route_shadows_diag(
                route_anchor(rec),
                path,
                path_str(first),
                shadowed.len() - 1,
                route_location(first),
            ));
        }
    }

    // ── route/duplicate-operation-id ─────────────────────────────────────────
    // OpenAPI operationIds must be unique per app; both ends are reported.
    if file_records.iter().any(|r| r.operation_id.is_some()) {
        let mut by_operation: HashMap<(&str, &str), Vec<&RouteRecord>> = HashMap::new();
        for r in linked.route_index.values().flatten() {
            if let (Some(root), Some(op)) = (r.root_app.as_deref(), r.operation_id.as_deref()) {
                by_operation.entry((root, op)).or_default().push(r);
            }
        }
        for rec in &file_records {
            let (Some(root), Some(op)) = (rec.root_app.as_deref(), rec.operation_id.as_deref())
            else {
                continue;
            };
            let other = by_operation.get(&(root, op)).and_then(|v| {
                v.iter()
                    .filter(|o| !same_handler(o, rec))
                    .min_by(|a, b| a.ordinal.cmp(&b.ordinal).then_with(|| a.id.cmp(&b.id)))
            });
            if let Some(other) = other {
                diags.push(duplicate_operation_id_diag(
                    op,
                    rec.operation_id_range.unwrap_or_else(|| route_anchor(rec)),
                    Location {
                        uri: other.handler.uri.clone(),
                        range: other
                            .operation_id_range
                            .unwrap_or_else(|| route_anchor(other)),
                    },
                ));
            }
        }
    }

    // ── route/path-param-marker ──────────────────────────────────────────────
    // `q: str = Query()` on a name that is a path parameter: FastAPI rejects it at startup.
    for rec in file_records.iter().filter(|r| is_resolved(r)) {
        for marker in &rec.param_markers {
            if rec.path_params.iter().any(|p| p.name == marker.name) {
                diags.push(path_param_marker_diag(
                    &marker.name,
                    &marker.kind,
                    marker.range,
                ));
            }
        }
    }

    // ── route/duplicate-name (REQ-DIAG-07) ───────────────────────────────────
    // Two routes with different handlers share a route name (within the same namespace).
    // Only actionable when the name is actually used in a url_for / url_path_for call —
    // if nobody calls url_for('name'), a duplicate name is harmless.
    // The later-registered route (higher ordinal) gets WARNING; the earlier gets HINT.
    let url_for_used_names: HashSet<String> = state
        .file_facts
        .iter()
        .flat_map(|e| {
            e.value()
                .url_for_sites
                .iter()
                .map(|s| s.name.clone())
                .collect::<Vec<_>>()
        })
        .collect();

    // Resolved records per route name, in registration order, for the names this file needs.
    let mut by_name: HashMap<&str, Vec<&RouteRecord>> = HashMap::new();
    for rec in file_records.iter().filter(|r| is_resolved(r)) {
        if url_for_used_names.contains(&rec.name) {
            by_name.entry(rec.name.as_str()).or_default();
        }
    }
    if !by_name.is_empty() {
        for r in linked.route_index.values().flatten() {
            if is_resolved(r)
                && let Some(v) = by_name.get_mut(r.name.as_str())
            {
                v.push(r);
            }
        }
        for v in by_name.values_mut() {
            v.sort_by(|a, b| a.ordinal.cmp(&b.ordinal).then_with(|| a.id.cmp(&b.id)));
        }
    }

    for record in file_records.iter().filter(|r| is_resolved(r)) {
        if record.name.is_empty() || !url_for_used_names.contains(&record.name) {
            continue;
        }
        // Same namespace: routes of one root app (REQ-DIAG-07).
        let other_handler = by_name.get(record.name.as_str()).and_then(|v| {
            v.iter()
                .find(|other| other.root_app == record.root_app && !same_handler(other, record))
        });
        if let Some(other) = other_handler {
            let other_loc = route_location(other);
            if record.ordinal >= other.ordinal {
                diags.push(route_duplicate_name_diag(
                    route_anchor(record),
                    &record.name,
                    other_loc,
                ));
            } else {
                diags.push(route_duplicate_name_hint(
                    route_anchor(record),
                    &record.name,
                    other_loc,
                ));
            }
        }
    }

    dedup_diags(diags)
}

fn path_str(record: &RouteRecord) -> &str {
    match &record.resolved_path {
        ResolvedPath::Resolved(p) => p.as_str(),
        ResolvedPath::Unresolved => "",
    }
}

pub fn is_param_segment(seg: &str) -> bool {
    seg.starts_with('{') && seg.ends_with('}')
}

/// Converter name of a `{name}` / `{name:converter}` segment (`str` when absent).
fn converter_name(param_seg: &str) -> &str {
    param_seg[1..param_seg.len() - 1]
        .split(':')
        .nth(1)
        .map(str::trim)
        .unwrap_or("str")
}

/// True when two paths have the same structure: literal segments equal, parameter segments at
/// the same positions with the same converter (parameter names do not matter).
fn same_pattern(a: &str, b: &str) -> bool {
    let mut a = a.split('/');
    let mut b = b.split('/');
    loop {
        match (a.next(), b.next()) {
            (None, None) => return true,
            (Some(x), Some(y)) => {
                let equal = if is_param_segment(x) && is_param_segment(y) {
                    converter_name(x) == converter_name(y)
                } else {
                    x == y
                };
                if !equal {
                    return false;
                }
            }
            _ => return false,
        }
    }
}

/// Returns true when the literal path `literal` would be matched by the param route `param_route`.
pub fn literal_route_shadowed_by(literal: &str, param_route: &str) -> bool {
    route_shadows(param_route, literal)
}

/// True when every request path matched by `later` is also matched by `earlier`, following
/// Starlette's compiled converters: `str` = `[^/]+`, `int` = `[0-9]+`, `float` =
/// `[0-9]+(\.[0-9]+)?`, `uuid` = hex groups, `path` = `.*`. A `path` parameter consumes one
/// or more segments of `later` (the slash before it is part of the pattern), and the segments
/// after it must then match what follows. Unknown (custom) converters never shadow: their
/// regex is not known.
pub fn route_shadows(earlier: &str, later: &str) -> bool {
    let e: Vec<&str> = earlier.split('/').collect();
    let l: Vec<&str> = later.split('/').collect();
    segments_shadow(&e, &l)
}

fn segments_shadow(e: &[&str], l: &[&str]) -> bool {
    match (e.split_first(), l.split_first()) {
        (None, None) => true,
        (Some((&es, e_rest)), Some((&ls, l_rest))) => {
            if is_param_segment(es) && converter_name(es) == "path" {
                // Consume at least one later segment; a trailing `path` takes the rest.
                if e_rest.is_empty() {
                    return true;
                }
                (1..=l.len()).any(|k| segments_shadow(e_rest, &l[k..]))
            } else {
                segment_covers(es, ls) && segments_shadow(e_rest, l_rest)
            }
        }
        _ => false,
    }
}

/// True when the (non-`path`) segment `earlier` accepts everything `later` can stand for.
fn segment_covers(earlier: &str, later: &str) -> bool {
    if is_param_segment(earlier) {
        converter_accepts(converter_name(earlier), later)
    } else {
        earlier == later
    }
}

/// Routes of one `(root app, method)` group, indexed so duplicate/shadow lookups cost the
/// match count instead of the group size. Records are in registration order.
struct GroupIndex<'a> {
    records: Vec<&'a RouteRecord>,
    /// Normalised pattern (parameter names dropped, converters kept) → records, in order.
    by_pattern: HashMap<String, Vec<&'a RouteRecord>>,
    /// Segment trie of the routes without a `path` converter.
    nodes: Vec<TrieNode<'a>>,
    /// Routes with a `path` converter anywhere: matched by the general algorithm.
    wild: Vec<&'a RouteRecord>,
}

#[derive(Default)]
struct TrieNode<'a> {
    literal: HashMap<&'a str, usize>,
    /// Parameter children keyed by converter name.
    param: HashMap<&'a str, usize>,
    ends: Vec<&'a RouteRecord>,
}

fn pattern_key(path: &str) -> String {
    let mut key = String::with_capacity(path.len());
    for (i, seg) in path.split('/').enumerate() {
        if i > 0 {
            key.push('/');
        }
        if is_param_segment(seg) {
            key.push('{');
            key.push_str(converter_name(seg));
            key.push('}');
        } else {
            key.push_str(seg);
        }
    }
    key
}

fn has_path_converter(path: &str) -> bool {
    path.split('/')
        .any(|s| is_param_segment(s) && converter_name(s) == "path")
}

impl<'a> GroupIndex<'a> {
    fn new(records: Vec<&'a RouteRecord>) -> Self {
        let mut by_pattern: HashMap<String, Vec<&RouteRecord>> = HashMap::new();
        let mut nodes = vec![TrieNode::default()];
        let mut wild = vec![];
        for &r in &records {
            let path = path_str(r);
            by_pattern.entry(pattern_key(path)).or_default().push(r);
            if has_path_converter(path) {
                wild.push(r);
                continue;
            }
            let mut at = 0;
            for seg in path.split('/') {
                let next = nodes.len();
                let child = if is_param_segment(seg) {
                    *nodes[at].param.entry(converter_name(seg)).or_insert(next)
                } else {
                    *nodes[at].literal.entry(seg).or_insert(next)
                };
                if child == next {
                    nodes.push(TrieNode::default());
                }
                at = child;
            }
            nodes[at].ends.push(r);
        }
        Self {
            records,
            by_pattern,
            nodes,
            wild,
        }
    }

    fn same_pattern_records(&self, path: &str) -> &[&'a RouteRecord] {
        self.by_pattern
            .get(&pattern_key(path))
            .map_or(&[], Vec::as_slice)
    }

    /// Records whose pattern accepts every request `later` can receive (includes `later`'s
    /// own pattern; callers filter).
    fn shadowers_of(&self, later: &str) -> Vec<&'a RouteRecord> {
        let segs: Vec<&str> = later.split('/').collect();
        let mut out = vec![];
        let mut frontier = vec![0usize];
        for ls in &segs {
            let mut next = vec![];
            for &n in &frontier {
                let node = &self.nodes[n];
                if !is_param_segment(ls)
                    && let Some(&c) = node.literal.get(ls)
                {
                    next.push(c);
                }
                for (&conv, &c) in &node.param {
                    if converter_accepts(conv, ls) {
                        next.push(c);
                    }
                }
            }
            frontier = next;
            if frontier.is_empty() {
                break;
            }
        }
        for n in frontier {
            out.extend(self.nodes[n].ends.iter().copied());
        }
        out.extend(
            self.wild
                .iter()
                .copied()
                .filter(|o| route_shadows(path_str(o), later)),
        );
        out
    }

    /// Records whose every request `earlier` accepts (includes `earlier`'s own pattern;
    /// callers filter).
    fn shadowed_by(&self, earlier: &str) -> Vec<&'a RouteRecord> {
        if has_path_converter(earlier) {
            return self
                .records
                .iter()
                .copied()
                .filter(|o| route_shadows(earlier, path_str(o)))
                .collect();
        }
        let segs: Vec<&str> = earlier.split('/').collect();
        let mut frontier = vec![0usize];
        for es in &segs {
            let mut next = vec![];
            for &n in &frontier {
                let node = &self.nodes[n];
                if is_param_segment(es) {
                    let conv = converter_name(es);
                    next.extend(
                        node.literal
                            .iter()
                            .filter(|(lit, _)| converter_accepts(conv, lit))
                            .map(|(_, &c)| c),
                    );
                    next.extend(
                        node.param
                            .iter()
                            .filter(|(inner, _)| accepts_param(conv, inner))
                            .map(|(_, &c)| c),
                    );
                } else if let Some(&c) = node.literal.get(es) {
                    next.push(c);
                }
            }
            frontier = next;
            if frontier.is_empty() {
                break;
            }
        }
        // Later routes with a `path` converter are never covered by a non-`path` earlier.
        frontier
            .into_iter()
            .flat_map(|n| self.nodes[n].ends.iter().copied())
            .collect()
    }
}

/// Whether converter `conv` accepts a `{..:inner}` parameter segment.
fn accepts_param(conv: &str, inner: &str) -> bool {
    converter_accepts(conv, &format!("{{x:{inner}}}"))
}

/// True when the non-path converter `conv` accepts every string `segment` can stand for:
/// a literal segment, or (when it is itself a `{param}`) everything its own converter admits.
fn converter_accepts(conv: &str, segment: &str) -> bool {
    if is_param_segment(segment) {
        let inner = converter_name(segment);
        return match (conv, inner) {
            (_, "path") => false,
            ("str", "str" | "int" | "float" | "uuid") => true,
            ("int", "int") | ("float", "int" | "float") | ("uuid", "uuid") => true,
            _ => false,
        };
    }
    match conv {
        "str" => !segment.is_empty(),
        "int" => is_digits(segment),
        "float" => match segment.split_once('.') {
            Some((int, frac)) => is_digits(int) && is_digits(frac),
            None => is_digits(segment),
        },
        "uuid" => is_uuid(segment),
        _ => false,
    }
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

// ── Route param checks (REQ-DIAG-03/04) ──────────────────────────────────────

/// Dependency callable named by `"Depends(fn)"`, `"Security(fn, scopes=[..])"` or
/// `"Depends(mod.fn, use_cache=False)"` → `"fn"` (last dotted segment, the name dependency
/// definitions are indexed under). `None` for a bare `Depends()` (the callable is the
/// annotation, see [`annotated_dep_name`]) or when the first argument is not positional.
pub(crate) fn parse_depends_fn_name(text: &str) -> Option<String> {
    let text = text.trim();
    let inner = text
        .strip_prefix("Depends(")
        .or_else(|| text.strip_prefix("Security("))?
        .strip_suffix(')')?;
    let first = first_top_level_arg(inner).trim();
    let first = first.strip_prefix("dependency=").map_or(first, str::trim);
    if first.is_empty() || first.contains('(') || first.contains('=') {
        return None;
    }
    let last = first.rsplit('.').next().unwrap_or(first);
    (!last.is_empty() && last.chars().all(|c| c.is_alphanumeric() || c == '_'))
        .then(|| last.to_owned())
}

/// Text of the first argument of a call whose argument list is `args`, up to the first comma
/// outside brackets and string literals.
fn first_top_level_arg(args: &str) -> &str {
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    for (i, c) in args.char_indices() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                }
            }
            None => match c {
                '"' | '\'' => quote = Some(c),
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth = depth.saturating_sub(1),
                ',' if depth == 0 => return &args[..i],
                _ => {}
            },
        }
    }
    args
}

/// Dependency callable behind an annotated parameter: the callee of its `Depends(...)` /
/// `Security(...)`, or, for a bare `Depends()`, the annotated class (`p: Pager = Depends()`).
pub(crate) fn annotated_dep_name(ap: &crate::state::AnnotatedParam) -> Option<String> {
    parse_depends_fn_name(&ap.depends_text).or_else(|| {
        let args = ap
            .depends_text
            .trim()
            .strip_prefix("Depends(")
            .or_else(|| ap.depends_text.trim().strip_prefix("Security("))?
            .strip_suffix(')')?;
        if !first_top_level_arg(args).trim().is_empty()
            && !first_top_level_arg(args).trim().contains('=')
        {
            return None;
        }
        let ty = ap.type_text.trim();
        let last = ty.rsplit('.').next().unwrap_or(ty);
        (!last.is_empty() && last.chars().all(|c| c.is_alphanumeric() || c == '_'))
            .then(|| last.to_owned())
    })
}

/// Compute `route/param-missing-arg` and `route/arg-missing-param` diagnostics for routes
/// whose handlers live in `uri`.
fn route_param_checks(uri: &Uri, linked: &Linked, enc: Encoding) -> Vec<Diagnostic> {
    let mut diags = vec![];

    // Workspace-wide aggregates are built once per link (see `build_param_check_caches`),
    // not per file: this runs for every file on every publish/pull.

    let file_records: Vec<&crate::state::RouteRecord> = linked
        .route_index
        .values()
        .flat_map(|v| v.iter())
        .filter(|r| &r.handler.uri == uri)
        .filter(|r| matches!(r.resolved_path, ResolvedPath::Resolved(_)))
        .collect();

    for record in file_records {
        if !record.handler_params_known {
            continue;
        }
        // `None` = the handler takes `*args`/`**kwargs`: anything may be bound.
        let Some(bound) = crate::linking::bound_params(linked, record) else {
            continue;
        };
        if record.path_params.is_empty() {
            continue;
        }

        for path_param in &record.path_params {
            if bound.contains(&path_param.name) {
                continue;
            }
            // route/param-missing-arg: path param not bound by handler or deps
            let range = param_segment_range(record, &path_param.name, enc);
            diags.push(param_missing_arg_diag(&path_param.name, range));
        }

        // route/arg-missing-param: handler param near-miss (edit distance ≤ 2)
        let path_param_names: std::collections::HashSet<&str> =
            record.path_params.iter().map(|p| p.name.as_str()).collect();
        // Params contributed by dep functions (not the handler itself) — exclude from near-miss.
        let dep_contributed: std::collections::HashSet<&str> = record
            .dependencies
            .iter()
            .flat_map(|dep_name| {
                linked
                    .dep_params
                    .get(dep_name)
                    .into_iter()
                    .flat_map(|v| v.iter().map(|s| s.as_str()))
            })
            .collect();
        let unbound_handler_params: Vec<&str> = record
            .handler_params
            .iter()
            .map(|p| p.as_str())
            .filter(|p| !path_param_names.contains(*p) && !dep_contributed.contains(*p))
            .collect();

        for path_param in &record.path_params {
            if bound.contains(&path_param.name) {
                continue; // already covered by param-missing-arg above — skip
            }
            for &handler_param in &unbound_handler_params {
                if edit_distance(handler_param, &path_param.name) <= 2 {
                    let range = handler_param_range(record, handler_param);
                    diags.push(arg_missing_param_diag(
                        handler_param,
                        &path_param.name,
                        range,
                    ));
                    break;
                }
            }
        }
    }

    dedup_diags(diags)
}

/// Emit `model/unknown-response-model` for routes whose `response_model` symbol
/// is not in the workspace model index and not imported into the handler's file.
/// Generic arguments (`list[Mdl]`, `Mdl | None`) are checked one by one.
fn model_unknown_response_model_checks(
    state: &WorkspaceState,
    uri: &Uri,
    linked: &crate::state::Linked,
    facts: &crate::state::FileFacts,
) -> Vec<Diagnostic> {
    let mut diags = vec![];

    // Wildcard import (`from x import *`) means any name could be in scope.
    if facts.imported_names.iter().any(|n| n == "*") {
        return diags;
    }
    let known = |qualifier: Option<&str>, name: &str| -> bool {
        if linked.model_index.contains_key(name) {
            return true;
        }
        // Explicitly imported name → might be external library → silence (P4)
        if qualifier.is_none() && facts.imported_names.iter().any(|n| n == name) {
            return true;
        }
        // `pkg.Name`: silent unless `pkg` is a workspace module (then the name is missing).
        if let Some(q) = qualifier {
            let head = q.split('.').next().unwrap_or(q);
            if facts.imported_names.iter().any(|n| n == head) {
                return !module_is_in_workspace(state, facts, q);
            }
            // Not imported at all: an attribute of a local object, nothing to prove.
            return true;
        }
        false
    };

    for record in linked
        .route_index
        .values()
        .flat_map(|v| v.iter())
        .filter(|r| &r.handler.uri == uri)
    {
        if let Some(site) = facts
            .response_type_sites
            .iter()
            .find(|s| s.handler_range == record.handler.range)
        {
            for n in &site.names {
                if !known(n.qualifier.as_deref(), &n.name) {
                    diags.push(unknown_response_model_diag(&n.name, n.range));
                }
            }
            continue;
        }
        // No parse-time site (route registered by call): use the record's plain name.
        let model_name_opt = record
            .response_model
            .as_deref()
            .or(record.return_annotation.as_deref());
        let Some(model_name) = model_name_opt else {
            continue;
        };
        let (qualifier, bare_name) = match model_name.rsplit_once('.') {
            Some((q, n)) => (Some(q), n),
            None => (None, model_name),
        };
        if known(qualifier, bare_name) {
            continue;
        }
        let range = record.response_model_range.unwrap_or(record.handler.range);
        diags.push(unknown_response_model_diag(bare_name, range));
    }

    dedup_diags(diags)
}

/// Does the dotted `module` (as written in `facts`' file, its head an imported name) name a
/// file of the workspace?
fn module_is_in_workspace(
    state: &WorkspaceState,
    facts: &crate::state::FileFacts,
    module: &str,
) -> bool {
    let head = module.split('.').next().unwrap_or(module);
    let full = match facts.imported_from.get(head) {
        Some(from) => format!("{from}.{module}"),
        None => module.to_owned(),
    };
    let rel = full.trim_start_matches('.').replace('.', "/");
    let file = format!("/{rel}.py");
    let pkg = format!("/{rel}/__init__.py");
    state.file_facts.iter().any(|e| {
        let p = e.key().path();
        let p = p.as_str();
        p.ends_with(&file) || p.ends_with(&pkg)
    })
}

/// Remove duplicate diagnostics that arise when the same route is mounted at multiple prefixes.
/// Keyed on (start_line, start_character, message) — same position + same text = same diagnostic.
fn dedup_diags(mut diags: Vec<Diagnostic>) -> Vec<Diagnostic> {
    let mut seen = HashSet::new();
    diags.retain(|d| {
        seen.insert((
            d.range.start.line,
            d.range.start.character,
            d.message.clone(),
        ))
    });
    diags
}

pub fn unknown_response_model_diag(model_name: &str, range: Range) -> Diagnostic {
    Diagnostic {
        range,
        severity: Some(DiagnosticSeverity::HINT),
        code: Some(NumberOrString::String(
            "model/unknown-response-model".to_owned(),
        )),
        source: Some("fastapi-lsp".to_owned()),
        message: format!("Unknown response model: {model_name}."),
        ..Default::default()
    }
}

/// Compute the range of `{param_name}` inside the path string of a route's decorator.
/// Falls back to the handler range when path_range is unavailable.
pub fn param_segment_range(
    record: &crate::state::RouteRecord,
    param_name: &str,
    enc: Encoding,
) -> Range {
    let path_range = match record.path_range {
        Some(r) => r,
        None => return route_anchor(record),
    };
    let path = &record.decorator_path;
    let needle_exact = format!("{{{param_name}}}");
    let needle_colon = format!("{{{param_name}:");

    // Find byte position and full token extent
    let (byte_pos, token_end_byte) = if let Some(pos) = path.find(&needle_exact) {
        (pos, pos + needle_exact.len())
    } else if let Some(pos) = path.find(&needle_colon) {
        // {name:converter} — find closing brace
        let end = path[pos..]
            .find('}')
            .map(|i| pos + i + 1)
            .unwrap_or(pos + needle_colon.len());
        (pos, end)
    } else {
        return path_range;
    };

    // Columns are counted in the negotiated position encoding, like `path_range` itself.
    let width = |s: &str| match enc {
        Encoding::Utf8 => s.len() as u32,
        Encoding::Utf16 => s.encode_utf16().count() as u32,
    };
    // Skip opening prefix+quote(s): `"` → 1, `r"` → 2, `"""` → 3, etc. (ASCII in every encoding).
    let quote_width = record.path_quote_width.unwrap_or(1);
    let col_start = path_range.start.character + quote_width + width(&path[..byte_pos]);
    let col_end = col_start + width(&path[byte_pos..token_end_byte]);
    Range {
        start: Position::new(path_range.start.line, col_start),
        end: Position::new(path_range.start.line, col_end),
    }
}

/// Compute the range of a handler parameter in the function signature.
/// Falls back to the handler range.
pub fn handler_param_range(record: &crate::state::RouteRecord, param_name: &str) -> Range {
    record
        .handler_params
        .iter()
        .position(|p| p == param_name)
        .and_then(|idx| record.handler_param_ranges.get(idx).copied())
        .unwrap_or(record.handler.range)
}

/// Simple Levenshtein distance (capped at 3 for performance).
pub fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let m = a.len();
    let n = b.len();
    if m.abs_diff(n) > 2 {
        return usize::MAX; // length difference alone exceeds threshold
    }
    let mut prev: Vec<usize> = (0..=n).collect();
    let mut curr = vec![0usize; n + 1];
    for i in 1..=m {
        curr[0] = i;
        for j in 1..=n {
            curr[j] = if a[i - 1] == b[j - 1] {
                prev[j - 1]
            } else {
                1 + prev[j - 1].min(prev[j]).min(curr[j - 1])
            };
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[n]
}

pub fn param_missing_arg_diag(param_name: &str, range: Range) -> Diagnostic {
    Diagnostic {
        range,
        severity: Some(DiagnosticSeverity::WARNING),
        code: Some(NumberOrString::String("route/param-missing-arg".to_owned())),
        source: Some("fastapi-lsp".to_owned()),
        message: format!("Unbound path parameter: {param_name}."),
        data: Some(json!({ "code": "route/param-missing-arg", "param": param_name })),
        ..Default::default()
    }
}

pub fn arg_missing_param_diag(handler_param: &str, path_param: &str, range: Range) -> Diagnostic {
    Diagnostic {
        range,
        severity: Some(DiagnosticSeverity::HINT),
        code: Some(NumberOrString::String("route/arg-missing-param".to_owned())),
        source: Some("fastapi-lsp".to_owned()),
        message: format!(
            "Handler parameter not in path: {handler_param}. Did you mean {{{path_param}}}?"
        ),
        data: Some(json!({
            "code": "route/arg-missing-param",
            "handler_param": handler_param,
            "path_param": path_param,
        })),
        ..Default::default()
    }
}

pub fn route_duplicate_diag(
    range: Range,
    pattern: &str,
    related_loc: Location,
    related_message: &str,
) -> Diagnostic {
    Diagnostic {
        range,
        severity: Some(DiagnosticSeverity::WARNING),
        code: Some(NumberOrString::String("route/duplicate".to_owned())),
        source: Some("fastapi-lsp".to_owned()),
        message: format!("Duplicate route: {pattern}."),
        data: Some(json!({ "code": "route/duplicate", "other": location_json(&related_loc) })),
        related_information: Some(vec![DiagnosticRelatedInformation {
            location: related_loc,
            message: related_message.to_owned(),
        }]),
        ..Default::default()
    }
}

/// `route/shadowed` on the route that can never be reached: carries `UNNECESSARY` and the
/// shadower's location in `data.shadowed_by`.
pub fn route_shadowed_diag(
    range: Range,
    literal_path: &str,
    shadowing_path: &str,
    related_loc: Location,
) -> Diagnostic {
    Diagnostic {
        range,
        severity: Some(DiagnosticSeverity::WARNING),
        code: Some(NumberOrString::String("route/shadowed".to_owned())),
        source: Some("fastapi-lsp".to_owned()),
        message: format!("Shadowed route: {literal_path}. Shadowed by {shadowing_path}."),
        tags: Some(vec![DiagnosticTag::UNNECESSARY]),
        data: Some(json!({
            "code": "route/shadowed",
            "shadowed_by": location_json(&related_loc),
            "shadowing_path": shadowing_path,
        })),
        related_information: Some(vec![DiagnosticRelatedInformation {
            location: related_loc,
            message: "shadowing route registered here".to_owned(),
        }]),
        ..Default::default()
    }
}

/// `route/shadowed` on the shadowing end: the route that makes later routes unreachable.
pub fn route_shadows_diag(
    range: Range,
    shadowing_path: &str,
    first_shadowed_path: &str,
    more: usize,
    related_loc: Location,
) -> Diagnostic {
    let tail = if more == 0 {
        String::new()
    } else {
        format!(" (+{more} more)")
    };
    Diagnostic {
        range,
        severity: Some(DiagnosticSeverity::WARNING),
        code: Some(NumberOrString::String("route/shadowed".to_owned())),
        source: Some("fastapi-lsp".to_owned()),
        message: format!("Route {shadowing_path} shadows {first_shadowed_path}{tail}."),
        data: Some(json!({
            "code": "route/shadowed",
            "shadows": location_json(&related_loc),
            "shadowed_path": first_shadowed_path,
        })),
        related_information: Some(vec![DiagnosticRelatedInformation {
            location: related_loc,
            message: "shadowed route registered here".to_owned(),
        }]),
        ..Default::default()
    }
}

/// `route/duplicate-operation-id`: the same `operation_id=` on two handlers of one app.
pub fn duplicate_operation_id_diag(
    operation_id: &str,
    range: Range,
    other_loc: Location,
) -> Diagnostic {
    Diagnostic {
        range,
        severity: Some(DiagnosticSeverity::WARNING),
        code: Some(NumberOrString::String(
            "route/duplicate-operation-id".to_owned(),
        )),
        source: Some("fastapi-lsp".to_owned()),
        message: format!("Duplicate operation_id: {operation_id}."),
        related_information: Some(vec![DiagnosticRelatedInformation {
            location: other_loc,
            message: "same operation_id here".to_owned(),
        }]),
        ..Default::default()
    }
}

/// `route/path-param-marker`: a path parameter declared as `Query()`/`Body()`/... on the handler.
pub fn path_param_marker_diag(name: &str, kind: &str, range: Range) -> Diagnostic {
    Diagnostic {
        range,
        severity: Some(DiagnosticSeverity::WARNING),
        code: Some(NumberOrString::String("route/path-param-marker".to_owned())),
        source: Some("fastapi-lsp".to_owned()),
        message: format!("Path parameter {name} cannot be declared with {kind}()."),
        ..Default::default()
    }
}

pub fn route_duplicate_name_diag(range: Range, name: &str, other_loc: Location) -> Diagnostic {
    Diagnostic {
        range,
        severity: Some(DiagnosticSeverity::WARNING),
        code: Some(NumberOrString::String("route/duplicate-name".to_owned())),
        source: Some("fastapi-lsp".to_owned()),
        message: format!("Duplicate route name: {name}."),
        related_information: Some(vec![DiagnosticRelatedInformation {
            location: other_loc,
            message: "other handler with same name".to_owned(),
        }]),
        ..Default::default()
    }
}

pub fn route_duplicate_name_hint(range: Range, name: &str, other_loc: Location) -> Diagnostic {
    Diagnostic {
        range,
        severity: Some(DiagnosticSeverity::HINT),
        code: Some(NumberOrString::String("route/duplicate-name".to_owned())),
        source: Some("fastapi-lsp".to_owned()),
        message: format!("Route name '{name}' first used here."),
        tags: Some(vec![DiagnosticTag::UNNECESSARY]),
        related_information: Some(vec![DiagnosticRelatedInformation {
            location: other_loc,
            message: "re-used here".to_owned(),
        }]),
        ..Default::default()
    }
}

pub fn router_not_included_diag(name: &str, range: Range) -> Diagnostic {
    Diagnostic {
        range,
        severity: Some(DiagnosticSeverity::WARNING),
        code: Some(NumberOrString::String(
            "route/router-not-included".to_owned(),
        )),
        source: Some("fastapi-lsp".to_owned()),
        message: format!("Router not included: {name}."),
        tags: Some(vec![DiagnosticTag::UNNECESSARY]),
        ..Default::default()
    }
}

pub fn override_unused_diag(name: &str, range: Range) -> Diagnostic {
    Diagnostic {
        range,
        severity: Some(DiagnosticSeverity::INFORMATION),
        code: Some(NumberOrString::String("di/override-unused".to_owned())),
        source: Some("fastapi-lsp".to_owned()),
        message: format!("Unused dependency override: {name}."),
        tags: Some(vec![DiagnosticTag::UNNECESSARY]),
        ..Default::default()
    }
}

pub fn depends_called_diag(range: Range) -> Diagnostic {
    Diagnostic {
        range,
        severity: Some(DiagnosticSeverity::ERROR),
        code: Some(NumberOrString::String("di/depends-called".to_owned())),
        source: Some("fastapi-lsp".to_owned()),
        message: "Dependency called with (): remove () to pass the callable.".to_owned(),
        ..Default::default()
    }
}

pub fn undefined_key_diag(key: &str, range: Range) -> Diagnostic {
    Diagnostic {
        range,
        severity: Some(DiagnosticSeverity::INFORMATION),
        code: Some(NumberOrString::String("env/undefined-key".to_owned())),
        source: Some("fastapi-lsp".to_owned()),
        message: format!("Undefined env key: {key}."),
        ..Default::default()
    }
}

pub fn settings_missing_env_diag(key: &str, range: Range) -> Diagnostic {
    Diagnostic {
        range,
        severity: Some(DiagnosticSeverity::WARNING),
        code: Some(NumberOrString::String(
            "settings/env-key-missing".to_owned(),
        )),
        source: Some("fastapi-lsp".to_owned()),
        message: format!("Required env key undeclared: {key}."),
        ..Default::default()
    }
}

pub fn unknown_token_url_diag(path: &str, range: Range) -> Diagnostic {
    Diagnostic {
        range,
        severity: Some(DiagnosticSeverity::WARNING),
        code: Some(NumberOrString::String(
            "oauth2/unknown-token-url".to_owned(),
        )),
        message: format!("no route matches OAuth2 URL `{path}`"),
        source: Some("fastapi-lsp".to_owned()),
        ..Default::default()
    }
}

pub fn test_unknown_path_diag(path: &str, suggestion: Option<&str>, range: Range) -> Diagnostic {
    let message = match suggestion {
        Some(s) => format!("no route matches `{path}`. Did you mean `{s}`?"),
        None => format!("no route matches `{path}`"),
    };
    Diagnostic {
        range,
        severity: Some(DiagnosticSeverity::WARNING),
        code: Some(NumberOrString::String("test/unknown-path".to_owned())),
        message,
        source: Some("fastapi-lsp".to_owned()),
        ..Default::default()
    }
}

pub fn missing_template_diag(path: &str, suggestion: Option<&str>, range: Range) -> Diagnostic {
    let message = match suggestion {
        Some(s) => format!("Template not found: {path}. Did you mean {s}?"),
        None => format!("Template not found: {path}."),
    };
    Diagnostic {
        range,
        severity: Some(DiagnosticSeverity::WARNING),
        code: Some(NumberOrString::String("tpl/missing-template".to_owned())),
        source: Some("fastapi-lsp".to_owned()),
        message,
        ..Default::default()
    }
}

/// Remove diagnostics suppressed by `# noqa` comments in `source`.
/// A bare `# noqa` / `#noqa` suppresses every finding on that line;
/// `# noqa: di/cycle, route/duplicate` (commas or spaces, optional trailing explanation)
/// suppresses only the listed codes. Only real comments count (not `#` inside strings),
/// and a diagnostic is checked on its first and last line.
pub fn apply_noqa(diags: Vec<Diagnostic>, source: &str) -> Vec<Diagnostic> {
    if !source
        .as_bytes()
        .windows(4)
        .any(|w| w.eq_ignore_ascii_case(b"noqa"))
    {
        return diags;
    }
    let comments = line_comments(source);
    if comments.iter().all(Option::is_none) {
        return diags;
    }
    diags
        .into_iter()
        .filter(|d| {
            let code = match d.code.as_ref() {
                Some(NumberOrString::String(s)) => Some(s.as_str()),
                _ => None,
            };
            let (start, end) = (d.range.start.line as usize, d.range.end.line as usize);
            let mut lines = vec![start];
            if end != start {
                lines.push(end);
            }
            !lines.iter().any(|line| {
                comments
                    .get(*line)
                    .copied()
                    .flatten()
                    .is_some_and(|comment| noqa_matches(comment, code))
            })
        })
        .collect()
}

/// Does a line comment (text after the first `#`) carry a `noqa` that covers `code`?
fn noqa_matches(comment: &str, code: Option<&str>) -> bool {
    for segment in comment.split('#') {
        let segment = segment.trim_start();
        let Some(head) = segment.get(..4) else {
            continue;
        };
        if !head.eq_ignore_ascii_case("noqa") {
            continue;
        }
        let rest = &segment[4..];
        match rest.chars().next() {
            None => return true,
            Some(':') => {
                let Some(code) = code else { continue };
                if rest[1..]
                    .split(|c: char| c == ',' || c.is_whitespace())
                    .any(|t| t.eq_ignore_ascii_case(code))
                {
                    return true;
                }
            }
            Some(c) if c.is_whitespace() => return true,
            Some(_) => {}
        }
    }
    false
}

/// Per source line, the text after the `#` that starts its comment, skipping `#` inside
/// (single- and triple-quoted) string literals.
fn line_comments(source: &str) -> Vec<Option<&str>> {
    let bytes = source.as_bytes();
    let mut out = vec![];
    let mut quote: Option<(u8, bool)> = None; // (quote char, triple)
    let mut line_start = 0;
    while line_start <= bytes.len() {
        let line_end = bytes[line_start..]
            .iter()
            .position(|b| *b == b'\n')
            .map_or(bytes.len(), |p| line_start + p);
        let mut comment = None;
        let mut i = line_start;
        while i < line_end {
            let b = bytes[i];
            match quote {
                Some((q, triple)) => {
                    if b == b'\\' {
                        i += 1;
                    } else if b == q {
                        if !triple {
                            quote = None;
                        } else if bytes.get(i..i + 3).is_some_and(|t| t == [q; 3]) {
                            quote = None;
                            i += 2;
                        }
                    }
                }
                None => {
                    if b == b'#' {
                        comment = source.get(i + 1..line_end);
                        break;
                    }
                    if b == b'"' || b == b'\'' {
                        if bytes.get(i..i + 3).is_some_and(|t| t == [b; 3]) {
                            quote = Some((b, true));
                            i += 2;
                        } else {
                            quote = Some((b, false));
                        }
                    }
                }
            }
            i += 1;
        }
        // A single-quoted string does not continue past its line (unless backslash-continued).
        if matches!(quote, Some((_, false)))
            && !(line_end > line_start && bytes[line_end - 1] == b'\\')
        {
            quote = None;
        }
        out.push(comment.map(|c| c.trim_end_matches('\r')));
        if line_end >= bytes.len() {
            break;
        }
        line_start = line_end + 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{
        FileFacts, Linked, Location as StateLocation, Method, PathConverter, PathParam, RouteId,
        ViewResponseFact, WorkspaceState,
    };
    use std::sync::Arc;

    /// Fill the link-time aggregates from `file_facts`, as `relink` does.
    fn with_param_caches(state: &WorkspaceState, mut linked: Linked) -> Linked {
        let (sig, aliases, plain) = crate::linking::build_param_check_caches(state);
        linked.sig_deps_map = sig;
        linked.dep_type_aliases = aliases;
        linked.plain_typed_params = plain;
        linked
    }

    #[test]
    fn allowlist_contains_common_vars() {
        assert!(OS_CI_ALLOWLIST.contains(&"HOME"));
        assert!(OS_CI_ALLOWLIST.contains(&"PATH"));
        assert!(OS_CI_ALLOWLIST.contains(&"CI"));
        assert!(OS_CI_ALLOWLIST.contains(&"GITHUB_TOKEN"));
    }

    #[test]
    fn undefined_key_message_format() {
        use tower_lsp_server::ls_types::Position;
        let range = Range {
            start: Position::new(1, 10),
            end: Position::new(1, 20),
        };
        let d = undefined_key_diag("APP_TIMEOUT", range);
        assert_eq!(d.severity, Some(DiagnosticSeverity::INFORMATION));
        assert!(d.message.contains("APP_TIMEOUT"));
        assert!(d.message.contains("Undefined env key"));
        assert_eq!(
            d.code,
            Some(NumberOrString::String("env/undefined-key".to_owned()))
        );
    }

    #[test]
    fn is_env_key_ignored_allowlist() {
        assert!(is_env_key_ignored("HOME", &[]));
        assert!(is_env_key_ignored("home", &[]));
        assert!(is_env_key_ignored("CI", &[]));
        assert!(is_env_key_ignored("GITHUB_TOKEN", &[]));
    }

    #[test]
    fn is_env_key_ignored_user_list() {
        let user = vec!["MY_INTERNAL_KEY".to_owned()];
        assert!(is_env_key_ignored("MY_INTERNAL_KEY", &user));
        assert!(is_env_key_ignored("my_internal_key", &user));
        assert!(!is_env_key_ignored("OTHER_KEY", &user));
    }

    #[test]
    fn is_env_key_ignored_secret_key_not_suppressed() {
        // SECRET_KEY was removed from the allowlist — it's not an OS/CI var
        assert!(!is_env_key_ignored("SECRET_KEY", &[]));
    }

    #[test]
    fn diagnostic_has_stable_source_and_code() {
        use tower_lsp_server::ls_types::Position;
        let range = Range {
            start: Position::new(0, 0),
            end: Position::new(0, 5),
        };
        let d = undefined_key_diag("MY_KEY", range);
        assert_eq!(d.source.as_deref(), Some("fastapi-lsp"));
        assert_eq!(
            d.code,
            Some(NumberOrString::String("env/undefined-key".to_owned()))
        );
    }

    #[test]
    fn no_content_view_with_value_return_emits_error() {
        use tower_lsp_server::ls_types::Position;

        let uri: Uri = "file:///app.py".parse().unwrap();
        let range = Range {
            start: Position::new(6, 11),
            end: Position::new(6, 31),
        };
        let state = WorkspaceState::new(crate::config::ResolvedConfig::default_for_root(
            std::path::PathBuf::from("/tmp"),
        ));
        let mut facts = FileFacts::new(uri.clone());
        facts.view_responses.push(ViewResponseFact {
            has_no_content_status: true,
            non_none_return_ranges: vec![range],
        });
        state.file_facts.insert(uri.clone(), facts);

        let diags = compute(&state, &uri, &[]);

        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].range, range);
        assert_eq!(diags[0].severity, Some(DiagnosticSeverity::ERROR));
        assert_eq!(
            diags[0].code,
            Some(NumberOrString::String("route/no-content-return".to_owned()))
        );
        assert!(diags[0].message.contains("204"));
        assert!(diags[0].message.contains("None"));
    }

    #[test]
    fn di_cycle_diag_properties() {
        use tower_lsp_server::ls_types::Position;
        let range = Range {
            start: Position::new(1, 4),
            end: Position::new(1, 20),
        };
        let uri: Uri = "file:///a.py".parse().unwrap();
        let d = di_cycle_diag(
            range,
            "dependency cycle: get_a → get_b → get_a",
            vec![],
            uri,
        );
        assert_eq!(d.severity, Some(DiagnosticSeverity::ERROR));
        assert_eq!(d.code, Some(NumberOrString::String("di/cycle".to_owned())));
        assert_eq!(d.source.as_deref(), Some("fastapi-lsp"));
        assert!(d.message.contains("get_a → get_b → get_a"));
    }

    #[test]
    fn depends_called_diag_properties() {
        use tower_lsp_server::ls_types::Position;
        let range = Range {
            start: Position::new(2, 16),
            end: Position::new(2, 30),
        };
        let d = depends_called_diag(range);
        assert_eq!(d.severity, Some(DiagnosticSeverity::ERROR));
        assert_eq!(d.source.as_deref(), Some("fastapi-lsp"));
        assert_eq!(
            d.code,
            Some(NumberOrString::String("di/depends-called".to_owned()))
        );
        assert!(d.message.contains("remove ()"));
    }

    #[test]
    fn override_unused_diag_properties() {
        use tower_lsp_server::ls_types::Position;
        let range = Range {
            start: Position::new(3, 8),
            end: Position::new(3, 22),
        };
        let d = override_unused_diag("old_get_db", range);
        assert_eq!(d.severity, Some(DiagnosticSeverity::INFORMATION));
        assert_eq!(d.source.as_deref(), Some("fastapi-lsp"));
        assert_eq!(
            d.code,
            Some(NumberOrString::String("di/override-unused".to_owned()))
        );
        assert!(d.message.contains("old_get_db"));
        assert!(d.message.contains("Unused dependency override"));
    }

    #[test]
    fn url_unknown_name_diag_properties() {
        use tower_lsp_server::ls_types::Position;
        let range = Range {
            start: Position::new(5, 20),
            end: Position::new(5, 36),
        };
        let d = url_unknown_name_diag("get_nosuchroute", range);
        assert_eq!(d.severity, Some(DiagnosticSeverity::WARNING));
        assert_eq!(
            d.code,
            Some(NumberOrString::String("url/unknown-name".to_owned()))
        );
        assert_eq!(d.source.as_deref(), Some("fastapi-lsp"));
        assert!(d.message.contains("get_nosuchroute"));
        assert!(d.message.contains("Unknown route name"));
    }

    #[test]
    fn url_param_mismatch_missing_param() {
        use tower_lsp_server::ls_types::Position;
        let range = Range {
            start: Position::new(6, 10),
            end: Position::new(6, 30),
        };
        let d = url_param_mismatch_diag("get_book", &["book_id"], &[], range, test_location());
        assert_eq!(d.severity, Some(DiagnosticSeverity::WARNING));
        assert_eq!(
            d.code,
            Some(NumberOrString::String("url/param-mismatch".to_owned()))
        );
        assert!(d.message.contains("get_book"));
        assert!(d.message.contains("book_id"));
        assert!(d.message.contains("missing"));
    }

    #[test]
    fn url_param_mismatch_extra_kwarg() {
        use tower_lsp_server::ls_types::Position;
        let range = Range {
            start: Position::new(7, 4),
            end: Position::new(7, 24),
        };
        let d = url_param_mismatch_diag("list_books", &[], &["author_id"], range, test_location());
        assert!(d.message.contains("extra"));
        assert!(d.message.contains("author_id"));
    }

    #[test]
    fn url_unknown_name_gated_on_unresolvable_mounts_not_unresolved_routes() {
        use crate::config::ResolvedConfig;
        use crate::state::{
            FileFacts, Linked, Location as StateLocation, Method, ResolvedPath, RouteId,
            RouteRecord, UrlForSite,
        };
        use std::sync::Arc;
        use tower_lsp_server::ls_types::{Position, Uri};

        let uri: Uri = "file:///app/main.py".parse().unwrap();
        let uri2: Uri = "file:///app/router.py".parse().unwrap();
        let name_range = Range {
            start: Position::new(3, 20),
            end: Position::new(3, 30),
        };

        let mut facts = FileFacts::new(uri.clone());
        facts.url_for_sites.push(UrlForSite {
            name: "some_route".to_owned(),
            kwarg_names: vec![],
            has_splat_kwargs: false,
            range: Range {
                start: Position::new(3, 10),
                end: Position::new(3, 40),
            },
            name_range: Some(name_range),
        });

        let state = crate::state::WorkspaceState::new(ResolvedConfig::default_for_root(
            std::path::PathBuf::from("/tmp"),
        ));
        state.file_facts.insert(uri.clone(), facts);

        // One unresolved route elsewhere must not silence url/unknown-name.
        let make_linked = |unresolvable_mounts: bool| {
            let rid = RouteId("app.unknown:GET".to_owned());
            let mut linked = Linked {
                unresolvable_mounts,
                ..Linked::default()
            };
            linked.route_index.insert(
                rid.clone(),
                vec![RouteRecord {
                    id: rid,
                    name: "unknown".to_owned(),
                    method: Method::Get,
                    resolved_path: ResolvedPath::Unresolved,
                    decorator_path: "/unknown".to_owned(),
                    handler: StateLocation {
                        uri: uri2.clone(),
                        range: Range::default(),
                    },
                    ..RouteRecord::test_default()
                }],
            );
            Arc::new(linked)
        };
        let unknown = |state: &WorkspaceState| -> Vec<Diagnostic> {
            compute(state, &uri, &[])
                .into_iter()
                .filter(|d| d.code == Some(NumberOrString::String("url/unknown-name".to_owned())))
                .collect()
        };

        state.linked.store(make_linked(false));
        let fired = unknown(&state);
        assert_eq!(
            fired.len(),
            1,
            "unresolved route must not gate unknown-name"
        );
        assert_eq!(fired[0].range, name_range, "anchored on the name string");

        state.linked.store(make_linked(true));
        assert!(
            unknown(&state).is_empty(),
            "url/unknown-name must be silent when a mount is unresolvable"
        );
    }

    #[test]
    fn url_param_mismatch_suppressed_with_splat_kwargs() {
        use crate::config::ResolvedConfig;
        use crate::state::{
            FileFacts, Linked, Location as StateLocation, Method, PathConverter, PathParam,
            ResolvedPath, RouteId, RouteRecord, UrlForSite,
        };
        use std::sync::Arc;
        use tower_lsp_server::ls_types::{Position, Uri};

        let uri: Uri = "file:///app/main.py".parse().unwrap();

        let mut facts = FileFacts::new(uri.clone());
        facts.url_for_sites.push(UrlForSite {
            name: "get_book".to_owned(),
            kwarg_names: vec![],
            has_splat_kwargs: true, // **params style
            range: Range {
                start: Position::new(2, 8),
                end: Position::new(2, 28),
            },
            name_range: None,
        });

        let state = crate::state::WorkspaceState::new(ResolvedConfig::default_for_root(
            std::path::PathBuf::from("/tmp"),
        ));
        state.file_facts.insert(uri.clone(), facts);

        let rid = RouteId("app.get_book:GET".to_owned());
        let mut linked = Linked::default();
        linked
            .route_names
            .insert("get_book".to_owned(), vec![rid.clone()]);
        linked.route_index.insert(
            rid,
            vec![RouteRecord {
                id: RouteId("app.get_book:GET".to_owned()),
                ordinal: 0,
                name: "get_book".to_owned(),
                method: Method::Get,
                resolved_path: ResolvedPath::Resolved("/books/{book_id}".to_owned()),
                decorator_path: "/books/{book_id}".to_owned(),
                chain: vec![],
                handler: StateLocation {
                    uri: uri.clone(),
                    range: Range::default(),
                },
                path_params: vec![PathParam {
                    name: "book_id".to_owned(),
                    converter: PathConverter::Int,
                }],
                response_model: None,
                response_model_range: None,
                return_annotation: None,
                dependencies: vec![],
                middleware: vec![],
                path_range: None,
                path_quote_width: None,
                handler_params: vec![],
                handler_param_ranges: vec![],
                param_insert: None,
                handler_has_splat_args: false,
                handler_params_known: false,
                ..crate::state::RouteRecord::test_default()
            }],
        );
        state.linked.store(Arc::new(linked));

        let diags = compute(&state, &uri, &[]);
        let mismatch_diags: Vec<_> = diags
            .iter()
            .filter(|d| d.code == Some(NumberOrString::String("url/param-mismatch".to_owned())))
            .collect();
        assert!(
            mismatch_diags.is_empty(),
            "url/param-mismatch should be suppressed when **splat kwargs present"
        );
    }

    // ── Cross-route check helpers ─────────────────────────────────────────────

    fn test_location() -> Location {
        Location {
            uri: "file:///a.py".parse().unwrap(),
            range: Range::default(),
        }
    }

    #[test]
    fn same_pattern_ignores_param_names_but_not_converters() {
        assert!(same_pattern("/books/{book_id}", "/books/{id}"));
        assert!(same_pattern("/books/{id}", "/books/{id:str}"));
        assert!(same_pattern(
            "/books/{book_id}/chapters/{chapter_id}",
            "/books/{a}/chapters/{b}"
        ));
        assert!(!same_pattern("/books/{id:int}", "/books/{id}"));
        assert!(!same_pattern("/books", "/books/{id}"));
        // Trailing slashes are distinct patterns (REQ-DIAG-05) — must NOT be collapsed
        assert!(!same_pattern("/books/", "/books"));
    }

    #[test]
    fn shadow_str_param_needs_non_empty_segment() {
        assert!(route_shadows("/books/{id}", "/books/featured"));
        // Starlette's `[^/]+` does not match the empty trailing segment.
        assert!(!route_shadows("/templates/{uuid}", "/templates/"));
    }

    #[test]
    fn shadow_int_is_digits_only() {
        assert!(route_shadows("/n/{v:int}", "/n/42"));
        assert!(!route_shadows("/n/{v:int}", "/n/-1"));
        assert!(!route_shadows("/n/{v:int}", "/n/3.14"));
        assert!(!route_shadows("/books/{id:int}", "/books/featured"));
    }

    #[test]
    fn shadow_float_and_uuid_follow_starlette_regex() {
        assert!(route_shadows("/f/{v:float}", "/f/3.14"));
        assert!(route_shadows("/f/{v:float}", "/f/3"));
        assert!(!route_shadows("/f/{v:float}", "/f/inf"));
        assert!(!route_shadows("/f/{v:float}", "/f/1e5"));
        assert!(!route_shadows("/f/{v:float}", "/f/.5"));
        let id = "123e4567-e89b-12d3-a456-426614174000";
        assert!(route_shadows("/u/{v:uuid}", &format!("/u/{id}")));
        assert!(!route_shadows("/u/{v:uuid}", "/u/not-a-uuid"));
    }

    #[test]
    fn shadow_path_param_consumes_rest_of_path() {
        assert!(route_shadows("/files/{p:path}", "/files/static/logo.png"));
        assert!(route_shadows("/files/{p:path}", "/files/"));
        assert!(!route_shadows("/files/{p:path}", "/files"));
        assert!(!route_shadows("/files/{p:path}", "/other/x"));
        // A `path` parameter is not accepted by a single-segment converter.
        assert!(!route_shadows("/files/{p}", "/files/{q:path}"));
    }

    #[test]
    fn shadow_allows_params_in_other_segments() {
        assert!(route_shadows(
            "/users/{id}/posts/{pid}",
            "/users/me/posts/{pid}"
        ));
        assert!(!route_shadows(
            "/users/{id}/posts/{pid:int}",
            "/users/me/posts/{pid}"
        ));
        assert!(!route_shadows("/users/{id}", "/users/me/posts"));
    }

    #[test]
    fn shadow_unknown_converter_never_shadows() {
        assert!(!route_shadows("/x/{v:slug}", "/x/abc"));
    }

    #[test]
    fn literal_route_shadowed_by_str_param() {
        assert!(literal_route_shadowed_by("/books/featured", "/books/{id}"));
    }

    #[test]
    fn literal_route_not_shadowed_by_int_param() {
        assert!(!literal_route_shadowed_by(
            "/books/featured",
            "/books/{id:int}"
        ));
    }

    #[test]
    fn route_duplicate_diag_properties() {
        use tower_lsp_server::ls_types::Position;
        let range = Range {
            start: Position::new(10, 4),
            end: Position::new(10, 18),
        };
        let uri: Uri = "file:///a.py".parse().unwrap();
        let other = Location {
            uri,
            range: Range::default(),
        };
        let d = route_duplicate_diag(range, "GET /books/{id}", other, "first registration here");
        assert_eq!(d.severity, Some(DiagnosticSeverity::WARNING));
        assert_eq!(
            d.code,
            Some(NumberOrString::String("route/duplicate".to_owned()))
        );
        assert!(d.related_information.is_some());
        assert!(d.message.contains("Duplicate route"));
    }

    #[test]
    fn route_shadowed_not_fired_for_two_identical_literal_routes() {
        use crate::config::ResolvedConfig;
        use crate::state::{FileFacts, Linked};
        use std::sync::Arc;
        use tower_lsp_server::ls_types::Uri;

        let uri: Uri = "file:///router.py".parse().unwrap();
        let (rid1, rec1) = make_route_record(&uri, "view2", 0, 1);
        let (rid2, rec2) = make_route_record(&uri, "pca_import_view", 1, 4);

        let mut linked = Linked::default();
        linked.route_index.insert(rid1, vec![rec1]);
        linked.route_index.insert(rid2, vec![rec2]);

        let state = crate::state::WorkspaceState::new(ResolvedConfig::default_for_root(
            std::path::PathBuf::from("/tmp"),
        ));
        state
            .file_facts
            .insert(uri.clone(), FileFacts::new(uri.clone()));
        state.linked.store(Arc::new(linked));

        let diags = compute(&state, &uri, &[]);
        let shadowed_diags: Vec<_> = diags
            .iter()
            .filter(|d| d.code == Some(NumberOrString::String("route/shadowed".to_owned())))
            .collect();
        assert!(
            shadowed_diags.is_empty(),
            "route/shadowed must not fire for two identical literal routes; got {:?}",
            shadowed_diags,
        );
    }

    #[test]
    fn route_shadowed_diag_properties() {
        use tower_lsp_server::ls_types::Position;
        let range = Range {
            start: Position::new(12, 4),
            end: Position::new(12, 20),
        };
        let uri: Uri = "file:///b.py".parse().unwrap();
        let other = Location {
            uri,
            range: Range::default(),
        };
        let d = route_shadowed_diag(range, "/books/featured", "/books/{id}", other);
        assert_eq!(d.severity, Some(DiagnosticSeverity::WARNING));
        assert_eq!(
            d.code,
            Some(NumberOrString::String("route/shadowed".to_owned()))
        );
        assert!(d.message.contains("Shadowed route"));
        assert!(d.related_information.is_some());
    }

    #[test]
    fn route_duplicate_name_diag_properties() {
        use tower_lsp_server::ls_types::Position;
        let range = Range {
            start: Position::new(8, 4),
            end: Position::new(8, 16),
        };
        let uri: Uri = "file:///c.py".parse().unwrap();
        let other = Location {
            uri: uri.clone(),
            range: Range::default(),
        };
        let d = route_duplicate_name_diag(range, "get_book", other);
        assert_eq!(d.severity, Some(DiagnosticSeverity::WARNING));
        assert_eq!(
            d.code,
            Some(NumberOrString::String("route/duplicate-name".to_owned()))
        );
        assert!(d.message.contains("get_book"));
        assert!(d.related_information.as_ref().map(|v| v.len()).unwrap_or(0) > 0);

        let other2 = Location {
            uri,
            range: Range::default(),
        };
        let h = route_duplicate_name_hint(range, "get_book", other2);
        assert_eq!(h.severity, Some(DiagnosticSeverity::HINT));
        assert_eq!(
            h.code,
            Some(NumberOrString::String("route/duplicate-name".to_owned()))
        );
        assert!(h.message.contains("get_book"));
        assert!(h.related_information.as_ref().map(|v| v.len()).unwrap_or(0) > 0);
    }

    #[test]
    fn router_not_included_diag_properties() {
        use tower_lsp_server::ls_types::Position;
        let range = Range {
            start: Position::new(3, 0),
            end: Position::new(3, 14),
        };
        let d = router_not_included_diag("book_router", range);
        assert_eq!(d.severity, Some(DiagnosticSeverity::WARNING));
        assert_eq!(
            d.code,
            Some(NumberOrString::String(
                "route/router-not-included".to_owned()
            ))
        );
        assert!(d.message.contains("book_router"));
        assert!(d.message.contains("Router not included"));
    }

    #[test]
    fn settings_missing_env_diag_properties() {
        use tower_lsp_server::ls_types::Position;
        let range = Range {
            start: Position::new(5, 4),
            end: Position::new(5, 14),
        };
        let d = settings_missing_env_diag("DATABASE_URL", range);
        assert_eq!(d.severity, Some(DiagnosticSeverity::WARNING));
        assert_eq!(
            d.code,
            Some(NumberOrString::String(
                "settings/env-key-missing".to_owned()
            ))
        );
        assert_eq!(d.source.as_deref(), Some("fastapi-lsp"));
        assert!(d.message.contains("DATABASE_URL"), "message: {}", d.message);
        assert!(d.message.contains("Required"), "message: {}", d.message);
        assert!(
            d.tags.is_none(),
            "settings/env-key-missing should not be tagged UNNECESSARY"
        );
    }

    // ── route/duplicate end-to-end ────────────────────────────────────────────

    fn make_route_record(
        uri: &Uri,
        handler: &str,
        ordinal: u32,
        line: u32,
    ) -> (crate::state::RouteId, crate::state::RouteRecord) {
        use crate::state::{Location as StateLocation, Method, ResolvedPath, RouteId, RouteRecord};
        use tower_lsp_server::ls_types::Position;
        let rid = RouteId(format!("{}:{}:GET", uri.as_str(), handler));
        let rec = RouteRecord {
            id: rid.clone(),
            ordinal,
            name: handler.to_owned(),
            method: Method::Get,
            resolved_path: ResolvedPath::Resolved("/pca/import-from-pca".to_owned()),
            decorator_path: "/import-from-pca".to_owned(),
            chain: vec![],
            handler: StateLocation {
                uri: uri.clone(),
                range: Range {
                    start: Position::new(line, 0),
                    end: Position::new(line, 10),
                },
            },
            path_params: vec![],
            response_model: None,
            response_model_range: None,
            return_annotation: None,
            dependencies: vec![],
            middleware: vec![],
            path_range: None,
            path_quote_width: None,
            handler_params: vec![],
            handler_param_ranges: vec![],
            param_insert: None,
            handler_has_splat_args: false,
            handler_params_known: true,
            root_app: Some("file:///router.py#app".to_owned()),
            ..crate::state::RouteRecord::test_default()
        };
        (rid, rec)
    }

    #[test]
    fn route_duplicate_fires_for_same_path_same_router() {
        use crate::config::ResolvedConfig;
        use crate::state::{FileFacts, Linked};
        use std::sync::Arc;
        use tower_lsp_server::ls_types::Uri;

        let uri: Uri = "file:///router.py".parse().unwrap();
        let (rid1, rec1) = make_route_record(&uri, "view2", 0, 1);
        let (rid2, rec2) = make_route_record(&uri, "pca_import_view", 1, 4);

        let mut linked = Linked::default();
        linked.route_index.insert(rid1, vec![rec1]);
        linked.route_index.insert(rid2, vec![rec2]);

        let state = crate::state::WorkspaceState::new(ResolvedConfig::default_for_root(
            std::path::PathBuf::from("/tmp"),
        ));
        state
            .file_facts
            .insert(uri.clone(), FileFacts::new(uri.clone()));
        state.linked.store(Arc::new(linked));

        let diags = compute(&state, &uri, &[]);
        let dup_diags: Vec<_> = diags
            .iter()
            .filter(|d| d.code == Some(NumberOrString::String("route/duplicate".to_owned())))
            .collect();
        assert_eq!(
            dup_diags.len(),
            2,
            "route/duplicate must report both ends; got {:?}",
            dup_diags
        );
        assert!(
            dup_diags[0].message.contains("/pca/import-from-pca"),
            "message: {}",
            dup_diags[0].message,
        );
    }

    // ── Route param check helpers ─────────────────────────────────────────────

    #[test]
    fn edit_distance_exact_match() {
        assert_eq!(edit_distance("book_id", "book_id"), 0);
    }

    #[test]
    fn edit_distance_one_typo() {
        assert_eq!(edit_distance("book_idd", "book_id"), 1);
        assert_eq!(edit_distance("bok_id", "book_id"), 1);
    }

    #[test]
    fn edit_distance_two_changes() {
        // "bkk_id" vs "book_id": delete 'o' + substitute first 'k' → 2 operations
        assert_eq!(edit_distance("bkk_id", "book_id"), 2);
    }

    #[test]
    fn edit_distance_fast_exit_on_large_delta() {
        assert!(edit_distance("a", "abcdefgh") > 2);
    }

    #[test]
    fn param_missing_arg_diag_properties() {
        let range = Range::default();
        let d = param_missing_arg_diag("book_id", range);
        assert_eq!(d.severity, Some(DiagnosticSeverity::WARNING));
        assert_eq!(
            d.code,
            Some(NumberOrString::String("route/param-missing-arg".to_owned()))
        );
        assert_eq!(d.source, Some("fastapi-lsp".to_owned()));
        assert!(d.message.contains("book_id"));
    }

    #[test]
    fn arg_missing_param_diag_properties() {
        let range = Range::default();
        let d = arg_missing_param_diag("book_idd", "book_id", range);
        assert_eq!(d.severity, Some(DiagnosticSeverity::HINT));
        assert_eq!(
            d.code,
            Some(NumberOrString::String("route/arg-missing-param".to_owned()))
        );
        assert!(d.message.contains("book_idd"));
        assert!(d.message.contains("book_id"));
    }

    fn make_route_record_with_params(
        uri: &Uri,
        path: &str,
        path_params: Vec<PathParam>,
        handler_params: Vec<String>,
        handler_has_splat_args: bool,
        handler_params_known: bool,
    ) -> (RouteId, RouteRecord) {
        let id = RouteId(format!("app.handler:{path}:GET"));
        let record = RouteRecord {
            id: id.clone(),
            ordinal: 0,
            name: "handler".to_owned(),
            method: Method::Get,
            resolved_path: ResolvedPath::Resolved(path.to_owned()),
            decorator_path: path.to_owned(),
            chain: vec![],
            handler: StateLocation {
                uri: uri.clone(),
                range: Range::default(),
            },
            path_params,
            response_model: None,
            response_model_range: None,
            return_annotation: None,
            dependencies: vec![],
            middleware: vec![],
            path_range: None,
            path_quote_width: None,
            handler_params,
            handler_param_ranges: vec![],
            param_insert: None,
            handler_has_splat_args,
            handler_params_known,
            ..crate::state::RouteRecord::test_default()
        };
        (id, record)
    }

    #[test]
    fn no_diags_when_param_bound_by_handler() {
        let state = WorkspaceState::new(crate::config::ResolvedConfig::default_for_root(
            std::path::PathBuf::from("."),
        ));
        let uri: Uri = "file:///a.py".parse().unwrap();
        state
            .file_facts
            .insert(uri.clone(), FileFacts::new(uri.clone()));
        let path_params = vec![PathParam {
            name: "book_id".to_owned(),
            converter: PathConverter::Str,
        }];
        let (id, record) = make_route_record_with_params(
            &uri,
            "/books/{book_id}",
            path_params,
            vec!["book_id".to_owned()],
            false,
            true,
        );
        let mut linked = Linked::default();
        linked.route_index.insert(id, vec![record]);
        state.linked.store(Arc::new(linked));

        let diags = compute(&state, &uri, &[]);
        let param_diags: Vec<_> = diags
            .iter()
            .filter(|d| {
                d.code == Some(NumberOrString::String("route/param-missing-arg".to_owned()))
            })
            .collect();
        assert!(param_diags.is_empty(), "no diag when handler has param");
    }

    #[test]
    fn param_missing_arg_fires_when_unbound() {
        let state = WorkspaceState::new(crate::config::ResolvedConfig::default_for_root(
            std::path::PathBuf::from("."),
        ));
        let uri: Uri = "file:///a.py".parse().unwrap();
        state
            .file_facts
            .insert(uri.clone(), FileFacts::new(uri.clone()));
        let path_params = vec![PathParam {
            name: "book_id".to_owned(),
            converter: PathConverter::Str,
        }];
        let (id, record) = make_route_record_with_params(
            &uri,
            "/books/{book_id}",
            path_params,
            vec!["title".to_owned()],
            false,
            true,
        );
        let mut linked = Linked::default();
        linked.route_index.insert(id, vec![record]);
        state.linked.store(Arc::new(linked));

        let diags = compute(&state, &uri, &[]);
        let param_diags: Vec<_> = diags
            .iter()
            .filter(|d| {
                d.code == Some(NumberOrString::String("route/param-missing-arg".to_owned()))
            })
            .collect();
        assert_eq!(param_diags.len(), 1);
        assert!(param_diags[0].message.contains("book_id"));
    }

    #[test]
    fn param_missing_arg_not_duplicated_for_multi_mount() {
        // Same handler mounted at /v1 and /v2 → two RouteRecords with same handler range.
        // dedup_diags must produce exactly ONE diagnostic, not two.
        let state = WorkspaceState::new(crate::config::ResolvedConfig::default_for_root(
            std::path::PathBuf::from("."),
        ));
        let uri: Uri = "file:///a.py".parse().unwrap();
        state
            .file_facts
            .insert(uri.clone(), FileFacts::new(uri.clone()));
        let path_params = vec![PathParam {
            name: "book_id".to_owned(),
            converter: PathConverter::Str,
        }];
        let (id, record_v1) = make_route_record_with_params(
            &uri,
            "/v1/books/{book_id}",
            path_params.clone(),
            vec!["title".to_owned()],
            false,
            true,
        );
        // Second mount: same handler, different resolved path
        let record_v2 = RouteRecord {
            id: id.clone(),
            resolved_path: ResolvedPath::Resolved("/v2/books/{book_id}".to_owned()),
            decorator_path: "/books/{book_id}".to_owned(),
            ..record_v1.clone()
        };
        let mut linked = Linked::default();
        linked.route_index.insert(id, vec![record_v1, record_v2]);
        state.linked.store(Arc::new(linked));

        let diags = compute(&state, &uri, &[]);
        let param_diags: Vec<_> = diags
            .iter()
            .filter(|d| {
                d.code == Some(NumberOrString::String("route/param-missing-arg".to_owned()))
            })
            .collect();
        assert_eq!(
            param_diags.len(),
            1,
            "multi-mount must produce exactly one param-missing-arg, not one per mount"
        );
    }

    #[test]
    fn param_missing_arg_suppressed_by_splat() {
        let state = WorkspaceState::new(crate::config::ResolvedConfig::default_for_root(
            std::path::PathBuf::from("."),
        ));
        let uri: Uri = "file:///a.py".parse().unwrap();
        state
            .file_facts
            .insert(uri.clone(), FileFacts::new(uri.clone()));
        let path_params = vec![PathParam {
            name: "book_id".to_owned(),
            converter: PathConverter::Str,
        }];
        let (id, record) = make_route_record_with_params(
            &uri,
            "/books/{book_id}",
            path_params,
            vec!["title".to_owned()],
            true,
            true,
        );
        let mut linked = Linked::default();
        linked.route_index.insert(id, vec![record]);
        state.linked.store(Arc::new(linked));

        let diags = compute(&state, &uri, &[]);
        let param_diags: Vec<_> = diags
            .iter()
            .filter(|d| {
                d.code == Some(NumberOrString::String("route/param-missing-arg".to_owned()))
            })
            .collect();
        assert!(param_diags.is_empty(), "splat suppresses param-missing-arg");
    }

    #[test]
    fn arg_missing_param_fires_on_near_miss() {
        let state = WorkspaceState::new(crate::config::ResolvedConfig::default_for_root(
            std::path::PathBuf::from("."),
        ));
        let uri: Uri = "file:///a.py".parse().unwrap();
        state
            .file_facts
            .insert(uri.clone(), FileFacts::new(uri.clone()));
        let path_params = vec![PathParam {
            name: "book_id".to_owned(),
            converter: PathConverter::Str,
        }];
        // handler has "book_idd" (typo, edit distance 1) but not "book_id"
        let (id, record) = make_route_record_with_params(
            &uri,
            "/books/{book_id}",
            path_params,
            vec!["book_idd".to_owned()],
            false,
            true,
        );
        let mut linked = Linked::default();
        linked.route_index.insert(id, vec![record]);
        state.linked.store(Arc::new(linked));

        let diags = compute(&state, &uri, &[]);
        assert!(
            diags
                .iter()
                .any(|d| d.code
                    == Some(NumberOrString::String("route/arg-missing-param".to_owned()))),
            "arg-missing-param should fire on near-miss rename"
        );
        assert!(
            diags
                .iter()
                .any(|d| d.code
                    == Some(NumberOrString::String("route/param-missing-arg".to_owned()))),
            "param-missing-arg should also fire"
        );
    }

    #[test]
    fn param_bound_by_dep_suppresses_diag() {
        let state = WorkspaceState::new(crate::config::ResolvedConfig::default_for_root(
            std::path::PathBuf::from("."),
        ));
        let uri: Uri = "file:///a.py".parse().unwrap();
        let mut facts = FileFacts::new(uri.clone());
        // dep_def with book_id param
        facts.dep_defs.push(crate::state::DepDef {
            is_class: false,
            name: "verify_owner".to_owned(),
            node_id: crate::state::NodeId {
                uri: uri.clone(),
                range: Range::default(),
            },
            has_yield: false,
            param_names: vec!["book_id".to_owned()],
        });
        state.file_facts.insert(uri.clone(), facts);

        let path_params = vec![PathParam {
            name: "book_id".to_owned(),
            converter: PathConverter::Str,
        }];
        let mut record_base = make_route_record_with_params(
            &uri,
            "/books/{book_id}",
            path_params,
            vec!["user".to_owned()],
            false,
            true,
        );
        // handler depends on verify_owner
        record_base.1.dependencies = vec!["verify_owner".to_owned()];
        let (id, record) = record_base;
        let mut linked = Linked::default();
        linked.route_index.insert(id, vec![record]);
        linked
            .dep_params
            .insert("verify_owner".to_owned(), vec!["book_id".to_owned()]);
        state.linked.store(Arc::new(linked));

        let diags = compute(&state, &uri, &[]);
        let param_diags: Vec<_> = diags
            .iter()
            .filter(|d| {
                d.code == Some(NumberOrString::String("route/param-missing-arg".to_owned()))
            })
            .collect();
        assert!(
            param_diags.is_empty(),
            "dep binding suppresses param-missing-arg"
        );
    }

    #[test]
    fn param_bound_via_type_alias_dep_with_custom_route_name() {
        // Regression: when a route has `name="api.contracts.create"`, record.name differs from
        // the Python function name. The BFS must look up sig_deps_map and all_plain_typed by
        // the handler function name, not the route name kwarg.
        let state = WorkspaceState::new(crate::config::ResolvedConfig::default_for_root(
            std::path::PathBuf::from("."),
        ));
        let uri: Uri = "file:///router.py".parse().unwrap();

        let handler_func = "create_contract_view";
        let route_name = "api.contracts.create";

        let mut facts = FileFacts::new(uri.clone());
        // dep_def: fetch_contract takes contract_id
        facts.dep_defs.push(crate::state::DepDef {
            is_class: false,
            name: "fetch_contract".to_owned(),
            node_id: crate::state::NodeId {
                uri: uri.clone(),
                range: Range::default(),
            },
            has_yield: false,
            param_names: vec!["dbsession".to_owned(), "contract_id".to_owned()],
        });
        // dep_type_alias: CurrentContract = Annotated[..., Depends(fetch_contract)]
        facts
            .dep_type_aliases
            .insert("CurrentContract".to_owned(), "fetch_contract".to_owned());
        // plain_typed_param: create_contract_view has `contract: CurrentContract`
        facts
            .plain_typed_params
            .push(crate::state::PlainTypedParam {
                containing_func: handler_func.to_owned(),
                param_name: "contract".to_owned(),
                type_name: "CurrentContract".to_owned(),
                annotation_range: Range::default(),
            });
        state.file_facts.insert(uri.clone(), facts);

        // RouteId must use the real handler func name so extraction works
        let id = RouteId(format!("{}:{}:POST", uri.as_str(), handler_func));
        let record = RouteRecord {
            id: id.clone(),
            ordinal: 0,
            name: route_name.to_owned(), // custom name kwarg — differs from handler func name
            method: Method::Post,
            resolved_path: ResolvedPath::Resolved("/contracts/{contract_id}".to_owned()),
            decorator_path: "/contracts/{contract_id}".to_owned(),
            chain: vec![],
            handler: StateLocation {
                uri: uri.clone(),
                range: Range::default(),
            },
            path_params: vec![PathParam {
                name: "contract_id".to_owned(),
                converter: PathConverter::Str,
            }],
            response_model: None,
            response_model_range: None,
            return_annotation: None,
            dependencies: vec![],
            middleware: vec![],
            path_range: None,
            path_quote_width: None,
            handler_params: vec!["dbsession".to_owned(), "contract".to_owned()],
            handler_param_ranges: vec![],
            param_insert: None,
            handler_has_splat_args: false,
            handler_params_known: true,
            ..crate::state::RouteRecord::test_default()
        };
        let mut linked = Linked::default();
        linked.route_index.insert(id, vec![record]);
        linked.dep_params.insert(
            "fetch_contract".to_owned(),
            vec!["dbsession".to_owned(), "contract_id".to_owned()],
        );
        state
            .linked
            .store(Arc::new(with_param_caches(&state, linked)));

        let diags = compute(&state, &uri, &[]);
        let param_diags: Vec<_> = diags
            .iter()
            .filter(|d| {
                d.code == Some(NumberOrString::String("route/param-missing-arg".to_owned()))
            })
            .collect();
        assert!(
            param_diags.is_empty(),
            "contract_id bound via type alias dep must not produce param-missing-arg even with custom route name; got {:?}",
            param_diags,
        );
    }

    #[test]
    fn route_param_checks_suppressed_when_params_unknown() {
        // Table-style routes (handler_params_known: false) must not emit route/param-missing-arg
        // or route/arg-missing-param — we cannot reliably extract their handler signatures.
        let state = WorkspaceState::new(crate::config::ResolvedConfig::default_for_root(
            std::path::PathBuf::from("."),
        ));
        let uri: Uri = "file:///a.py".parse().unwrap();
        state
            .file_facts
            .insert(uri.clone(), FileFacts::new(uri.clone()));
        let path_params = vec![PathParam {
            name: "book_id".to_owned(),
            converter: PathConverter::Str,
        }];
        // handler_params_known: false — table-style route, params cannot be extracted
        let (id, record) = make_route_record_with_params(
            &uri,
            "/books/{book_id}",
            path_params,
            vec![],
            false,
            false,
        );
        let mut linked = Linked::default();
        linked.route_index.insert(id, vec![record]);
        state.linked.store(Arc::new(linked));

        let diags = compute(&state, &uri, &[]);
        let route_diags: Vec<_> = diags.iter()
            .filter(|d| matches!(&d.code, Some(NumberOrString::String(c)) if c.starts_with("route/param-")))
            .collect();
        assert!(
            route_diags.is_empty(),
            "route/param-* must be suppressed when handler_params_known is false"
        );
    }

    // ── model/unknown-response-model tests ───────────────────────────────────

    fn make_route_with_response_model(
        uri: &Uri,
        model_name: &str,
    ) -> (RouteId, crate::state::RouteRecord) {
        use crate::state::{ResolvedPath, RouteRecord};
        let id = RouteId(format!("{}:GET", model_name));
        let record = RouteRecord {
            id: id.clone(),
            ordinal: 0,
            name: model_name.to_owned(),
            method: Method::Get,
            resolved_path: ResolvedPath::Resolved(format!("/{}", model_name.to_lowercase())),
            decorator_path: format!("/{}", model_name.to_lowercase()),
            chain: vec![],
            handler: StateLocation {
                uri: uri.clone(),
                range: Range::default(),
            },
            path_params: vec![],
            response_model: Some(model_name.to_owned()),
            response_model_range: None,
            return_annotation: None,
            dependencies: vec![],
            middleware: vec![],
            path_range: None,
            path_quote_width: None,
            handler_params: vec![],
            handler_param_ranges: vec![],
            param_insert: None,
            handler_has_splat_args: false,
            handler_params_known: true,
            ..crate::state::RouteRecord::test_default()
        };
        (id, record)
    }

    #[test]
    fn unknown_response_model_fires_when_not_in_index_or_imports() {
        let state = WorkspaceState::new(crate::config::ResolvedConfig::default_for_root(
            std::path::PathBuf::from("."),
        ));
        let uri: Uri = "file:///a.py".parse().unwrap();
        state
            .file_facts
            .insert(uri.clone(), FileFacts::new(uri.clone()));
        let (id, record) = make_route_with_response_model(&uri, "Book");
        let mut linked = Linked::default();
        linked.route_index.insert(id, vec![record]);
        state.linked.store(Arc::new(linked));

        let diags = compute(&state, &uri, &[]);
        assert!(
            diags.iter().any(|d| d.code
                == Some(NumberOrString::String(
                    "model/unknown-response-model".to_owned()
                ))),
            "should fire when model is not in index or imports"
        );
    }

    #[test]
    fn unknown_response_model_suppressed_when_in_model_index() {
        let state = WorkspaceState::new(crate::config::ResolvedConfig::default_for_root(
            std::path::PathBuf::from("."),
        ));
        let uri: Uri = "file:///a.py".parse().unwrap();
        let model_uri: Uri = "file:///models.py".parse().unwrap();
        state
            .file_facts
            .insert(uri.clone(), FileFacts::new(uri.clone()));
        let (id, record) = make_route_with_response_model(&uri, "Book");
        let mut linked = Linked::default();
        linked.route_index.insert(id, vec![record]);
        linked.model_index.insert(
            "Book".to_owned(),
            vec![crate::state::ModelRecord {
                name: "Book".to_owned(),
                location: StateLocation {
                    uri: model_uri,
                    range: Range::default(),
                },
                is_settings: false,
            }],
        );
        state.linked.store(Arc::new(linked));

        let diags = compute(&state, &uri, &[]);
        let model_diags: Vec<_> = diags
            .iter()
            .filter(|d| {
                d.code
                    == Some(NumberOrString::String(
                        "model/unknown-response-model".to_owned(),
                    ))
            })
            .collect();
        assert!(
            model_diags.is_empty(),
            "model in index suppresses diagnostic"
        );
    }

    #[test]
    fn unknown_response_model_suppressed_when_imported() {
        let state = WorkspaceState::new(crate::config::ResolvedConfig::default_for_root(
            std::path::PathBuf::from("."),
        ));
        let uri: Uri = "file:///a.py".parse().unwrap();
        let mut facts = FileFacts::new(uri.clone());
        facts.imported_names.push("Book".to_owned());
        state.file_facts.insert(uri.clone(), facts);
        let (id, record) = make_route_with_response_model(&uri, "Book");
        let mut linked = Linked::default();
        linked.route_index.insert(id, vec![record]);
        state.linked.store(Arc::new(linked));

        let diags = compute(&state, &uri, &[]);
        let model_diags: Vec<_> = diags
            .iter()
            .filter(|d| {
                d.code
                    == Some(NumberOrString::String(
                        "model/unknown-response-model".to_owned(),
                    ))
            })
            .collect();
        assert!(
            model_diags.is_empty(),
            "imported name suppresses diagnostic"
        );
    }

    #[test]
    fn unknown_response_model_suppressed_by_wildcard_import() {
        let state = WorkspaceState::new(crate::config::ResolvedConfig::default_for_root(
            std::path::PathBuf::from("."),
        ));
        let uri: Uri = "file:///a.py".parse().unwrap();
        let mut facts = FileFacts::new(uri.clone());
        facts.imported_names.push("*".to_owned());
        state.file_facts.insert(uri.clone(), facts);
        let (id, record) = make_route_with_response_model(&uri, "Book");
        let mut linked = Linked::default();
        linked.route_index.insert(id, vec![record]);
        state.linked.store(Arc::new(linked));

        let diags = compute(&state, &uri, &[]);
        let model_diags: Vec<_> = diags
            .iter()
            .filter(|d| {
                d.code
                    == Some(NumberOrString::String(
                        "model/unknown-response-model".to_owned(),
                    ))
            })
            .collect();
        assert!(
            model_diags.is_empty(),
            "wildcard import suppresses diagnostic"
        );
    }

    fn make_route_with_return_annotation(
        uri: &Uri,
        annotation: &str,
    ) -> (RouteId, crate::state::RouteRecord) {
        use crate::state::{ResolvedPath, RouteRecord};
        let id = RouteId(format!("{}:GET", annotation));
        let record = RouteRecord {
            id: id.clone(),
            ordinal: 0,
            name: annotation.to_owned(),
            method: Method::Get,
            resolved_path: ResolvedPath::Resolved(format!("/{}", annotation.to_lowercase())),
            decorator_path: format!("/{}", annotation.to_lowercase()),
            chain: vec![],
            handler: StateLocation {
                uri: uri.clone(),
                range: Range::default(),
            },
            path_params: vec![],
            response_model: None,
            response_model_range: None,
            return_annotation: Some(annotation.to_owned()),
            dependencies: vec![],
            middleware: vec![],
            path_range: None,
            path_quote_width: None,
            handler_params: vec![],
            handler_param_ranges: vec![],
            param_insert: None,
            handler_has_splat_args: false,
            handler_params_known: true,
            ..crate::state::RouteRecord::test_default()
        };
        (id, record)
    }

    #[test]
    fn return_annotation_fires_when_not_in_index_or_imports() {
        let state = WorkspaceState::new(crate::config::ResolvedConfig::default_for_root(
            std::path::PathBuf::from("."),
        ));
        let uri: Uri = "file:///a.py".parse().unwrap();
        let facts = FileFacts::new(uri.clone());
        state.file_facts.insert(uri.clone(), facts);
        let (id, record) = make_route_with_return_annotation(&uri, "Book");
        let mut linked = Linked::default();
        linked.route_index.insert(id, vec![record]);
        state.linked.store(Arc::new(linked));

        let diags = compute(&state, &uri, &[]);
        let model_diags: Vec<_> = diags
            .iter()
            .filter(|d| {
                d.code
                    == Some(NumberOrString::String(
                        "model/unknown-response-model".to_owned(),
                    ))
            })
            .collect();
        assert_eq!(
            model_diags.len(),
            1,
            "return annotation fires when model not found"
        );
    }

    #[test]
    fn return_annotation_suppressed_when_in_model_index() {
        let state = WorkspaceState::new(crate::config::ResolvedConfig::default_for_root(
            std::path::PathBuf::from("."),
        ));
        let uri: Uri = "file:///a.py".parse().unwrap();
        let facts = FileFacts::new(uri.clone());
        state.file_facts.insert(uri.clone(), facts);
        let (id, record) = make_route_with_return_annotation(&uri, "Book");
        let mut linked = Linked::default();
        linked.model_index.insert(
            "Book".to_owned(),
            vec![crate::state::ModelRecord {
                name: "Book".to_owned(),
                location: StateLocation {
                    uri: uri.clone(),
                    range: Range::default(),
                },
                is_settings: false,
            }],
        );
        linked.route_index.insert(id, vec![record]);
        state.linked.store(Arc::new(linked));

        let diags = compute(&state, &uri, &[]);
        let model_diags: Vec<_> = diags
            .iter()
            .filter(|d| {
                d.code
                    == Some(NumberOrString::String(
                        "model/unknown-response-model".to_owned(),
                    ))
            })
            .collect();
        assert!(
            model_diags.is_empty(),
            "return annotation suppressed when model in index"
        );
    }

    #[test]
    fn return_annotation_suppressed_when_imported() {
        let state = WorkspaceState::new(crate::config::ResolvedConfig::default_for_root(
            std::path::PathBuf::from("."),
        ));
        let uri: Uri = "file:///a.py".parse().unwrap();
        let mut facts = FileFacts::new(uri.clone());
        facts.imported_names.push("Book".to_owned());
        state.file_facts.insert(uri.clone(), facts);
        let (id, record) = make_route_with_return_annotation(&uri, "Book");
        let mut linked = Linked::default();
        linked.route_index.insert(id, vec![record]);
        state.linked.store(Arc::new(linked));

        let diags = compute(&state, &uri, &[]);
        let model_diags: Vec<_> = diags
            .iter()
            .filter(|d| {
                d.code
                    == Some(NumberOrString::String(
                        "model/unknown-response-model".to_owned(),
                    ))
            })
            .collect();
        assert!(
            model_diags.is_empty(),
            "return annotation suppressed when name is imported"
        );
    }

    #[test]
    fn response_model_kwarg_takes_precedence_over_return_annotation() {
        let state = WorkspaceState::new(crate::config::ResolvedConfig::default_for_root(
            std::path::PathBuf::from("."),
        ));
        let uri: Uri = "file:///a.py".parse().unwrap();
        let facts = FileFacts::new(uri.clone());
        state.file_facts.insert(uri.clone(), facts);
        // response_model="Book" (unknown) but return_annotation="Author" (also unknown)
        // The kwarg takes precedence; diagnostic should name "Book"
        use crate::state::{ResolvedPath, RouteRecord};
        let id = RouteId("test:GET".to_owned());
        let record = RouteRecord {
            id: id.clone(),
            ordinal: 0,
            name: "test".to_owned(),
            method: Method::Get,
            resolved_path: ResolvedPath::Resolved("/test".to_owned()),
            decorator_path: "/test".to_owned(),
            chain: vec![],
            handler: StateLocation {
                uri: uri.clone(),
                range: Range::default(),
            },
            path_params: vec![],
            response_model: Some("Book".to_owned()),
            response_model_range: None,
            return_annotation: Some("Author".to_owned()),
            dependencies: vec![],
            middleware: vec![],
            path_range: None,
            path_quote_width: None,
            handler_params: vec![],
            handler_param_ranges: vec![],
            param_insert: None,
            handler_has_splat_args: false,
            handler_params_known: true,
            ..crate::state::RouteRecord::test_default()
        };
        let mut linked = Linked::default();
        linked.route_index.insert(id, vec![record]);
        state.linked.store(Arc::new(linked));

        let diags = compute(&state, &uri, &[]);
        let model_diags: Vec<_> = diags
            .iter()
            .filter(|d| {
                d.code
                    == Some(NumberOrString::String(
                        "model/unknown-response-model".to_owned(),
                    ))
            })
            .collect();
        assert_eq!(model_diags.len(), 1);
        assert!(
            model_diags[0].message.contains("Book"),
            "diagnostic names the kwarg model, not the annotation"
        );
    }

    // ── tpl/missing-template ──────────────────────────────────────────────────

    fn tpl_range() -> Range {
        use tower_lsp_server::ls_types::Position;
        Range {
            start: Position::new(3, 10),
            end: Position::new(3, 24),
        }
    }

    #[test]
    fn missing_template_diag_no_suggestion() {
        let d = missing_template_diag("missing.html", None, tpl_range());
        assert_eq!(d.severity, Some(DiagnosticSeverity::WARNING));
        assert_eq!(
            d.code,
            Some(NumberOrString::String("tpl/missing-template".to_owned()))
        );
        assert!(d.message.contains("missing.html"), "message contains path");
        assert!(
            !d.message.contains("did you mean"),
            "no suggestion clause when None"
        );
    }

    #[test]
    fn missing_template_diag_with_suggestion() {
        let d = missing_template_diag("book_lst.html", Some("book_list.html"), tpl_range());
        assert!(d.message.contains("book_lst.html"));
        assert!(d.message.contains("book_list.html"));
        assert!(d.message.contains("Did you mean"));
    }

    #[test]
    fn compute_fires_missing_template_when_roots_present() {
        use crate::state::TemplateRef;
        let state = WorkspaceState::new(crate::config::ResolvedConfig::default_for_root(
            std::path::PathBuf::from("."),
        ));
        let uri: Uri = "file:///app.py".parse().unwrap();
        let mut facts = FileFacts::new(uri.clone());
        facts.templates.push(TemplateRef {
            path: "missing.html".to_owned(),
            range: tpl_range(),
            env_var: None,
        });
        state.file_facts.insert(uri.clone(), facts);

        let mut linked = Linked::default();
        // Index has some entries (roots "exist") but not the referenced template.
        linked.template_index.insert(
            "index.html".to_owned(),
            "file:///tpl/index.html".parse().unwrap(),
        );
        state.linked.store(Arc::new(linked));

        let diags = compute(&state, &uri, &[]);
        let tpl_diags: Vec<_> = diags
            .iter()
            .filter(|d| d.code == Some(NumberOrString::String("tpl/missing-template".to_owned())))
            .collect();
        assert_eq!(tpl_diags.len(), 1);
        assert!(tpl_diags[0].message.contains("missing.html"));
    }

    #[test]
    fn compute_suppressed_when_no_template_roots() {
        use crate::state::TemplateRef;
        let state = WorkspaceState::new(crate::config::ResolvedConfig::default_for_root(
            std::path::PathBuf::from("."),
        ));
        let uri: Uri = "file:///app.py".parse().unwrap();
        let mut facts = FileFacts::new(uri.clone());
        facts.templates.push(TemplateRef {
            path: "missing.html".to_owned(),
            range: tpl_range(),
            env_var: None,
        });
        state.file_facts.insert(uri.clone(), facts);
        // Empty index — no roots scanned → stay silent (P4).
        state.linked.store(Arc::new(Linked::default()));

        let diags = compute(&state, &uri, &[]);
        let tpl_diags: Vec<_> = diags
            .iter()
            .filter(|d| d.code == Some(NumberOrString::String("tpl/missing-template".to_owned())))
            .collect();
        assert!(
            tpl_diags.is_empty(),
            "must not fire when no template roots configured"
        );
    }

    #[test]
    fn compute_no_diag_when_template_found() {
        use crate::state::TemplateRef;
        let state = WorkspaceState::new(crate::config::ResolvedConfig::default_for_root(
            std::path::PathBuf::from("."),
        ));
        let uri: Uri = "file:///app.py".parse().unwrap();
        let mut facts = FileFacts::new(uri.clone());
        facts.templates.push(TemplateRef {
            path: "index.html".to_owned(),
            range: tpl_range(),
            env_var: None,
        });
        state.file_facts.insert(uri.clone(), facts);

        let mut linked = Linked::default();
        linked.template_index.insert(
            "index.html".to_owned(),
            "file:///tpl/index.html".parse().unwrap(),
        );
        state.linked.store(Arc::new(linked));

        let diags = compute(&state, &uri, &[]);
        let tpl_diags: Vec<_> = diags
            .iter()
            .filter(|d| d.code == Some(NumberOrString::String("tpl/missing-template".to_owned())))
            .collect();
        assert!(tpl_diags.is_empty(), "no diag when template is in index");
    }

    #[test]
    fn compute_includes_near_miss_suggestion() {
        use crate::state::TemplateRef;
        let state = WorkspaceState::new(crate::config::ResolvedConfig::default_for_root(
            std::path::PathBuf::from("."),
        ));
        let uri: Uri = "file:///app.py".parse().unwrap();
        let mut facts = FileFacts::new(uri.clone());
        // "book_lst.html" is edit-distance-1 from "book_list.html"
        facts.templates.push(TemplateRef {
            path: "book_lst.html".to_owned(),
            range: tpl_range(),
            env_var: None,
        });
        state.file_facts.insert(uri.clone(), facts);

        let mut linked = Linked::default();
        linked.template_index.insert(
            "book_list.html".to_owned(),
            "file:///tpl/book_list.html".parse().unwrap(),
        );
        state.linked.store(Arc::new(linked));

        let diags = compute(&state, &uri, &[]);
        let tpl_diags: Vec<_> = diags
            .iter()
            .filter(|d| d.code == Some(NumberOrString::String("tpl/missing-template".to_owned())))
            .collect();
        assert_eq!(tpl_diags.len(), 1);
        assert!(
            tpl_diags[0].message.contains("book_list.html"),
            "suggestion in message"
        );
        assert!(tpl_diags[0].message.contains("Did you mean"));
    }

    // ── tpl/missing-template with statically resolved loader directories ─────────

    /// Write `files` into a temp workspace, extract + link the `.py` ones like production
    /// (template roots derived from the declared loaders) and return the state.
    fn tpl_project(files: &[(&str, &str)]) -> (tempfile::TempDir, std::sync::Arc<WorkspaceState>) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let state = WorkspaceState::new(crate::config::ResolvedConfig::default_for_root(
            root.clone(),
        ));
        for (rel, content) in files {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, content).unwrap();
            if rel.ends_with(".py") {
                let uri = crate::uri::path_to_uri(&path).unwrap();
                let tree = crate::parsing::parse_file(content.as_bytes());
                let facts = crate::server::extract_all_facts(
                    content.as_bytes(),
                    &tree,
                    &uri,
                    false,
                    &[],
                    Encoding::Utf8,
                );
                state.file_facts.insert(uri, facts);
            }
        }
        let linked = crate::linking::link_with_template_roots_for_test(&state, &root);
        state.linked.store(Arc::new(linked));
        (dir, state)
    }

    fn missing_templates(
        dir: &tempfile::TempDir,
        state: &WorkspaceState,
        rel: &str,
    ) -> Vec<Diagnostic> {
        let path = dir.path().canonicalize().unwrap().join(rel);
        let uri = crate::uri::path_to_uri(&path).unwrap();
        compute(state, &uri, &[])
            .into_iter()
            .filter(|d| d.code == Some(NumberOrString::String("tpl/missing-template".to_owned())))
            .collect()
    }

    const RENDERER: &str = "import jinja2\nfrom pathlib import Path\n\n\
TEMPLATES_DIR = Path(__file__).parents[3] / 'resources' / 'templates' / 'fin_docs'\n\
jinja = jinja2.Environment(loader=jinja2.FileSystemLoader(TEMPLATES_DIR), autoescape=True)\n\n\
def render(context):\n    html = jinja.get_template('invoice.html').render(**context)\n    return html\n";

    #[test]
    fn computed_file_relative_loader_dir_finds_template_and_indexes_it() {
        let (dir, state) = tpl_project(&[
            ("a/b/c/renderer.py", RENDERER),
            ("resources/templates/fin_docs/invoice.html", "<p/>"),
        ]);
        assert!(
            state
                .linked
                .load()
                .template_index
                .contains_key("invoice.html")
        );
        assert!(missing_templates(&dir, &state, "a/b/c/renderer.py").is_empty());
    }

    #[test]
    fn missing_template_with_resolved_dirs_is_reported_with_suggestion() {
        let src = RENDERER.replace("'invoice.html'", "'invoce.html'");
        let (dir, state) = tpl_project(&[
            ("a/b/c/renderer.py", &src),
            ("resources/templates/fin_docs/invoice.html", "<p/>"),
        ]);
        let diags = missing_templates(&dir, &state, "a/b/c/renderer.py");
        assert_eq!(diags.len(), 1);
        assert!(
            diags[0].message.contains("invoice.html"),
            "{}",
            diags[0].message
        );
    }

    #[test]
    fn file_system_loader_literal_and_choice_loader_dirs() {
        let src = "from jinja2 import Environment, FileSystemLoader, ChoiceLoader\n\
one = Environment(loader=FileSystemLoader('tpls'))\n\
two = Environment(loader=ChoiceLoader([FileSystemLoader('x_tpl'), FileSystemLoader(['y_tpl'])]))\n\
one.get_template('page.html')\n\
two.get_template('x.html')\n\
two.get_template('y.html')\n\
one.get_template('nope.html')\n";
        let (dir, state) = tpl_project(&[
            ("app.py", src),
            ("tpls/page.html", ""),
            ("x_tpl/x.html", ""),
            ("y_tpl/y.html", ""),
        ]);
        let diags = missing_templates(&dir, &state, "app.py");
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert!(diags[0].message.contains("nope.html"));
    }

    #[test]
    fn two_envs_are_checked_against_their_own_directories() {
        let src = "from fastapi.templating import Jinja2Templates\n\
t1 = Jinja2Templates(directory='templates')\n\
t2 = Jinja2Templates(directory='other')\n\
def a(request):\n    t1.TemplateResponse(request, 'base.html')\n\
def b(request):\n    t2.TemplateResponse(request, 'ok.html')\n\
def c(request):\n    t1.TemplateResponse(request, 'ok.html')\n    t2.TemplateResponse(request, 'base.html')\n";
        let (dir, state) = tpl_project(&[
            ("app.py", src),
            ("templates/ok.html", ""),
            ("other/base.html", ""),
        ]);
        let diags = missing_templates(&dir, &state, "app.py");
        let msgs: Vec<&str> = diags.iter().map(|d| d.message.as_str()).collect();
        assert_eq!(diags.len(), 2, "{msgs:?}");
        assert!(msgs.iter().any(|m| m.contains("base.html")));
        assert!(msgs.iter().any(|m| m.contains("ok.html")));
    }

    #[test]
    fn code_roots_outside_the_workspace_are_not_indexed() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("leak.html"), "").unwrap();
        let src = format!(
            "from fastapi.templating import Jinja2Templates\nt = Jinja2Templates(directory={:?})\ndef a(request):\n    t.TemplateResponse(request, 'leak.html')\n",
            outside.path().to_str().unwrap()
        );
        let (dir, state) = tpl_project(&[("app.py", &src), ("templates/x.html", "")]);
        let linked = state.linked.load();
        assert!(!linked.template_index.contains_key("leak.html"));
        assert!(
            linked
                .template_roots
                .iter()
                .all(|r| !r.starts_with(outside.path()))
        );
        // The env's directory is not trusted, so the ref is not reported either.
        assert!(missing_templates(&dir, &state, "app.py").is_empty());
    }

    fn unknown_models(dir: &tempfile::TempDir, state: &WorkspaceState, rel: &str) -> Vec<String> {
        let path = dir.path().canonicalize().unwrap().join(rel);
        let uri = crate::uri::path_to_uri(&path).unwrap();
        compute(state, &uri, &[])
            .into_iter()
            .filter(|d| {
                d.code
                    == Some(NumberOrString::String(
                        "model/unknown-response-model".to_owned(),
                    ))
            })
            .map(|d| d.message)
            .collect()
    }

    #[test]
    fn response_model_ignores_non_models_and_checks_generic_arguments() {
        let src = "from enum import Enum\nfrom typing import NamedTuple, Optional\n\
import schemas_ext\nfrom fastapi import FastAPI\nfrom pydantic import BaseModel\n\
app = FastAPI()\nclass Color(str, Enum):\n    R = 'r'\nclass N(NamedTuple):\n    a: int\n\
class Mdl(BaseModel):\n    a: int\n\
@app.get('/c')\ndef c() -> Color: ...\n\
@app.get('/n')\ndef n() -> N: ...\n\
@app.get('/o')\ndef o() -> object: ...\n\
@app.get('/e', response_model=schemas_ext.Book)\ndef e(): ...\n\
@app.delete('/d', response_model=None)\ndef d() -> Undefined1: ...\n\
@app.get('/l', response_model=list[Missing1])\ndef l(): ...\n\
@app.get('/p')\ndef p() -> Optional[Missing2]: ...\n\
@app.get('/u')\ndef u() -> Missing3 | None: ...\n\
@app.get('/ok')\ndef ok() -> list[Mdl]: ...\n";
        let (dir, state) = tpl_project(&[("app.py", src)]);
        let mut msgs = unknown_models(&dir, &state, "app.py");
        msgs.sort();
        assert_eq!(
            msgs,
            [
                "Unknown response model: Missing1.",
                "Unknown response model: Missing2.",
                "Unknown response model: Missing3.",
            ]
        );
    }

    #[test]
    fn workspace_module_qualified_response_model_is_checked() {
        let (dir, state) = tpl_project(&[
            ("schemas_ws.py", "class Other: ...\n"),
            (
                "app.py",
                "import schemas_ws\nfrom fastapi import FastAPI\napp = FastAPI()\n@app.get('/a', response_model=schemas_ws.Gone)\ndef a(): ...\n",
            ),
        ]);
        assert_eq!(
            unknown_models(&dir, &state, "app.py"),
            ["Unknown response model: Gone."]
        );
    }

    #[test]
    fn unresolvable_loaders_stay_silent() {
        let other = "from fastapi.templating import Jinja2Templates\nt = Jinja2Templates(directory='tpls')\n";
        let app = "import os\nfrom jinja2 import Environment, FileSystemLoader, PackageLoader, DictLoader\n\
a = Environment(loader=PackageLoader('pkg'))\n\
b = Environment(loader=FileSystemLoader(os.environ['TPL_DIR']))\n\
c = Environment(loader=DictLoader({'m.html': 'x'}))\n\
a.get_template('nope1.html')\nb.get_template('nope2.html')\nc.get_template('nope3.html')\n";
        let (dir, state) =
            tpl_project(&[("other.py", other), ("app.py", app), ("tpls/p.html", "")]);
        assert!(!state.linked.load().template_index.is_empty());
        assert!(missing_templates(&dir, &state, "app.py").is_empty());
    }

    #[test]
    fn plain_jinja2templates_directory_unchanged() {
        let src = "from fastapi.templating import Jinja2Templates\n\
templates = Jinja2Templates(directory=\"templates\")\n\
def f(request):\n    templates.TemplateResponse(request, \"home.html\")\n    return templates.TemplateResponse(request, \"hom.html\")\n";
        let (dir, state) = tpl_project(&[("app.py", src), ("templates/home.html", "")]);
        let diags = missing_templates(&dir, &state, "app.py");
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert!(diags[0].message.contains("hom.html"));
        assert!(diags[0].message.contains("home.html"));
    }

    // ── UTF-16 column tests (CG-1) ────────────────────────────────────────────

    fn make_route_for_range(path: &str, path_start_col: u32) -> crate::state::RouteRecord {
        use crate::state::{Location as StateLocation, Method, ResolvedPath, RouteId};
        let uri: tower_lsp_server::ls_types::Uri = "file:///app.py".parse().unwrap();
        crate::state::RouteRecord {
            id: RouteId("test".to_owned()),
            ordinal: 0,
            name: "handler".to_owned(),
            method: Method::Get,
            resolved_path: ResolvedPath::Resolved(path.to_owned()),
            decorator_path: path.to_owned(),
            chain: vec![],
            handler: StateLocation {
                uri: uri.clone(),
                range: Range {
                    start: tower_lsp_server::ls_types::Position::new(0, 0),
                    end: tower_lsp_server::ls_types::Position::new(0, 4),
                },
            },
            path_params: vec![],
            response_model: None,
            response_model_range: None,
            return_annotation: None,
            dependencies: vec![],
            middleware: vec![],
            path_range: Some(Range {
                start: tower_lsp_server::ls_types::Position::new(2, path_start_col),
                end: tower_lsp_server::ls_types::Position::new(
                    2,
                    path_start_col + path.encode_utf16().count() as u32 + 2,
                ),
            }),
            path_quote_width: Some(1), // single opening quote
            handler_params: vec![],
            handler_param_ranges: vec![],
            param_insert: None,
            handler_has_splat_args: false,
            handler_params_known: false,
            ..crate::state::RouteRecord::test_default()
        }
    }

    #[test]
    fn param_segment_range_ascii_path() {
        // "/items/{id}" — all ASCII, each char = 1 UTF-16 unit
        // path_start_col=10 (column of the opening quote), quote_width=1
        // path char col 10 + 1(quote) + 7("/items/") = 18 for "{id}"
        let record = make_route_for_range("/items/{id}", 10);
        let r = param_segment_range(&record, "id", Encoding::Utf16);
        assert_eq!(
            r.start.character,
            10 + 1 + 7,
            "ASCII: col_start should be 18"
        );
        assert_eq!(
            r.end.character,
            10 + 1 + 7 + 4,
            "ASCII: col_end = start + len({{id}})"
        );
    }

    #[test]
    fn param_segment_range_multibyte_before_param() {
        // "/café/{id}" — "café" has é = U+00E9, 1 UTF-16 unit but 2 UTF-8 bytes
        // "/café/" = 7 UTF-16 units (/, c, a, f, é, /, 7 chars)
        // with quote_width=1 and path_start_col=5:
        // col_start = 5 + 1 + 7 = 13
        let path = "/café/{id}";
        let utf16_prefix = "/café/".encode_utf16().count() as u32; // should be 6
        let record = make_route_for_range(path, 5);
        let r = param_segment_range(&record, "id", Encoding::Utf16);
        let expected_start = 5 + 1 + utf16_prefix;
        assert_eq!(
            r.start.character, expected_start,
            "é is 1 UTF-16 unit — col should be {expected_start}"
        );
        assert_eq!(
            r.end.character,
            expected_start + 4,
            "{{id}} = 4 UTF-16 units"
        );
    }

    #[test]
    fn param_segment_range_emoji_before_param() {
        // "/🚀/{id}" — 🚀 = U+1F680, a surrogate pair = 2 UTF-16 units
        // "/" + 🚀 + "/{id}" → "/🚀/" = 1 + 2 + 1 = 4 UTF-16 units before "{id}"
        let path = "/🚀/{id}";
        let utf16_prefix = "/🚀/".encode_utf16().count() as u32; // should be 4
        let record = make_route_for_range(path, 3);
        let r = param_segment_range(&record, "id", Encoding::Utf16);
        let expected_start = 3 + 1 + utf16_prefix;
        assert_eq!(
            r.start.character, expected_start,
            "🚀 = 2 UTF-16 units — col should be {expected_start}"
        );
        assert_eq!(
            r.end.character,
            expected_start + 4,
            "{{id}} = 4 UTF-16 units"
        );
    }

    #[test]
    fn param_segment_range_utf8_counts_bytes() {
        // "/café/{id}": é is 2 UTF-8 bytes, so the UTF-8 column is one past the UTF-16 one.
        let record = make_route_for_range("/café/{id}", 5);
        let utf8 = param_segment_range(&record, "id", Encoding::Utf8);
        let utf16 = param_segment_range(&record, "id", Encoding::Utf16);
        assert_eq!(utf8.start.character, 5 + 1 + "/café/".len() as u32);
        assert_eq!(utf16.start.character, 5 + 1 + 6);
        assert_eq!(utf8.end.character - utf8.start.character, 4);
    }

    // ── route/router-not-included: include graph binding ──────────────────────

    fn router_state(
        name: &str,
        tweak: impl FnOnce(&mut Linked, &Uri),
    ) -> (std::sync::Arc<WorkspaceState>, Uri) {
        let uri = file_uri("myapp.py");
        let mut facts = FileFacts::new(uri.clone());
        facts.routers.push(crate::state::RouterDecl {
            name: name.to_owned(),
            range: rng(1, 0, 10),
            ..Default::default()
        });
        let state = state_for(vec![facts], vec![], |l| tweak(l, &uri));
        (state, uri)
    }

    #[test]
    fn router_not_included_fires_even_when_other_routes_unresolved() {
        let (state, uri) = router_state("never_router", |l, uri| {
            let unresolved = RouteRecord {
                resolved_path: ResolvedPath::Unresolved,
                ..rec(uri, "view", 0, 5, Method::Get, "/x")
            };
            l.route_index
                .insert(unresolved.id.clone(), vec![unresolved]);
        });
        let diags = compute(&state, &uri, &[]);
        assert_eq!(with_code(&diags, "route/router-not-included").len(), 1);
    }

    #[test]
    fn router_not_included_suppressed_by_unresolved_include_of_same_name() {
        let (state, uri) = router_state("never_router", |l, _| {
            l.has_unresolved_include = true;
            l.unresolved_include_names.insert("never_router".to_owned());
        });
        let diags = compute(&state, &uri, &[]);
        assert!(with_code(&diags, "route/router-not-included").is_empty());
    }

    #[test]
    fn router_not_included_suppressed_workspace_wide_by_dynamic_include() {
        let (state, uri) = router_state("never_router", |l, _| {
            l.has_dynamic_include = true;
        });
        let diags = compute(&state, &uri, &[]);
        assert!(with_code(&diags, "route/router-not-included").is_empty());
    }

    #[test]
    fn router_not_included_not_suppressed_by_unrelated_unresolved_include() {
        let (state, uri) = router_state("never_router", |l, _| {
            l.has_unresolved_include = true;
            l.unresolved_include_names.insert("other_router".to_owned());
        });
        let diags = compute(&state, &uri, &[]);
        assert_eq!(with_code(&diags, "route/router-not-included").len(), 1);
    }

    /// Parse `files` for real, link them, and return the diagnostics of `of`.
    async fn linked_diags(files: &[(&str, &str)], of: &str) -> Vec<Diagnostic> {
        let state = WorkspaceState::new(crate::config::ResolvedConfig::default_for_root(
            std::path::PathBuf::from("/w"),
        ));
        for (path, src) in files {
            let u: Uri = format!("file:///w/{path}").parse().unwrap();
            let tree = crate::parsing::parse_file(src.as_bytes());
            let facts = crate::server::extract_all_facts(
                src.as_bytes(),
                &tree,
                &u,
                false,
                &[],
                Encoding::Utf8,
            );
            state.file_facts.insert(u, facts);
        }
        crate::linking::relink(&state).await;
        let uri: Uri = format!("file:///w/{of}").parse().unwrap();
        compute(&state, &uri, &[])
    }

    const ORPHAN: &str = "from fastapi import APIRouter\nforgotten = APIRouter()\n";

    #[tokio::test]
    async fn orphan_still_reported_beside_bound_instance_includes() {
        let diags = linked_diags(
            &[
                (
                    "app/base.py",
                    "from fastapi import APIRouter\nclass Resource:\n    def __init__(self):\n        self.router = APIRouter()\n",
                ),
                (
                    "app/users.py",
                    "from app.base import Resource\nclass UserResource(Resource):\n    pass\n",
                ),
                ("app/orphan.py", ORPHAN),
                (
                    "app/main.py",
                    "from fastapi import FastAPI\nfrom app.users import UserResource\napp = FastAPI()\napp.include_router(UserResource().router)\n",
                ),
            ],
            "app/orphan.py",
        )
        .await;
        assert_eq!(with_code(&diags, "route/router-not-included").len(), 1);

        let base = linked_diags(
            &[
                (
                    "app/base.py",
                    "from fastapi import APIRouter\nclass Resource:\n    def __init__(self):\n        self.router = APIRouter()\n",
                ),
                (
                    "app/main.py",
                    "from fastapi import FastAPI\nfrom app.base import Resource\napp = FastAPI()\napp.include_router(Resource().router)\n",
                ),
            ],
            "app/base.py",
        )
        .await;
        assert!(with_code(&base, "route/router-not-included").is_empty());
    }

    #[tokio::test]
    async fn orphan_silenced_by_same_named_unbound_include() {
        let diags = linked_diags(
            &[
                ("app/orphan.py", ORPHAN),
                (
                    "app/main.py",
                    "from fastapi import FastAPI\nfrom elsewhere import forgotten\napp = FastAPI()\napp.include_router(forgotten)\n",
                ),
            ],
            "app/orphan.py",
        )
        .await;
        assert!(with_code(&diags, "route/router-not-included").is_empty());
    }

    #[tokio::test]
    async fn router_in_dunder_all_is_not_reported() {
        let listed = linked_diags(
            &[(
                "app/lib.py",
                "from fastapi import APIRouter\n__all__ = [\"forgotten\"]\nforgotten = APIRouter()\nother = APIRouter()\n",
            )],
            "app/lib.py",
        )
        .await;
        let reported = with_code(&listed, "route/router-not-included");
        assert_eq!(reported.len(), 1, "only `other` is an orphan");
        assert!(reported[0].message.contains("other"));
    }

    #[tokio::test]
    async fn router_reexported_by_package_init_is_not_reported() {
        let files = [
            ("pkg/routes.py", ORPHAN),
            (
                "pkg/__init__.py",
                "from .routes import forgotten\n__all__ = [\"forgotten\"]\n",
            ),
        ];
        let diags = linked_diags(&files, "pkg/routes.py").await;
        assert!(with_code(&diags, "route/router-not-included").is_empty());

        // A plain re-export without `__all__` is not a deliberate export.
        let diags = linked_diags(
            &[
                ("pkg/routes.py", ORPHAN),
                ("pkg/__init__.py", "from .routes import forgotten\n"),
            ],
            "pkg/routes.py",
        )
        .await;
        assert_eq!(with_code(&diags, "route/router-not-included").len(), 1);

        // An import in an ordinary module is not a re-export.
        let diags = linked_diags(
            &[
                ("pkg/routes.py", ORPHAN),
                ("pkg/other.py", "from .routes import forgotten\n"),
            ],
            "pkg/routes.py",
        )
        .await;
        assert_eq!(with_code(&diags, "route/router-not-included").len(), 1);
    }

    #[test]
    fn router_not_included_uses_bound_includes_not_names() {
        let (state, uri) = router_state("router", |l, uri| {
            l.included_routers
                .insert((uri.clone(), "router".to_owned()));
        });
        assert!(
            with_code(&compute(&state, &uri, &[]), "route/router-not-included").is_empty(),
            "an include bound to this declaration silences it"
        );

        // A same-named router bound in a *different* file does not count.
        let (state, uri) = router_state("router", |l, _| {
            l.included_routers
                .insert((file_uri("other.py"), "router".to_owned()));
        });
        assert_eq!(
            with_code(&compute(&state, &uri, &[]), "route/router-not-included").len(),
            1
        );
    }

    // ── Helpers for route-graph aware checks ──────────────────────────────────

    fn file_uri(name: &str) -> Uri {
        format!("file:///{name}").parse().unwrap()
    }

    fn rng(line: u32, start: u32, end: u32) -> Range {
        Range {
            start: Position::new(line, start),
            end: Position::new(line, end),
        }
    }

    /// A resolved route record on `line` (decorator path literal) with its `def` on `line + 1`,
    /// reachable from the single root app `file:///main.py#app`.
    fn rec(
        uri: &Uri,
        handler: &str,
        ordinal: u32,
        line: u32,
        method: Method,
        path: &str,
    ) -> RouteRecord {
        RouteRecord {
            id: RouteId(format!("{}:{handler}:{method}", uri.as_str())),
            ordinal,
            name: handler.to_owned(),
            method,
            resolved_path: ResolvedPath::Resolved(path.to_owned()),
            decorator_path: path.to_owned(),
            handler: StateLocation {
                uri: uri.clone(),
                range: Range {
                    start: Position::new(line + 1, 0),
                    end: Position::new(line + 3, 0),
                },
            },
            path_range: Some(rng(line, 5, 5 + path.len() as u32 + 2)),
            path_quote_width: Some(1),
            handler_params_known: true,
            root_app: Some("file:///main.py#app".to_owned()),
            ..RouteRecord::test_default()
        }
    }

    fn state_for(
        facts: Vec<FileFacts>,
        recs: Vec<RouteRecord>,
        tweak: impl FnOnce(&mut Linked),
    ) -> std::sync::Arc<WorkspaceState> {
        let state = WorkspaceState::new(crate::config::ResolvedConfig::default_for_root(
            std::path::PathBuf::from("/tmp"),
        ));
        for f in facts {
            state.file_facts.insert(f.uri.clone(), f);
        }
        let mut linked = Linked::default();
        for r in recs {
            linked.route_index.entry(r.id.clone()).or_default().push(r);
        }
        tweak(&mut linked);
        state.linked.store(Arc::new(linked));
        state
    }

    fn with_code<'a>(diags: &'a [Diagnostic], code: &str) -> Vec<&'a Diagnostic> {
        diags
            .iter()
            .filter(|d| d.code == Some(NumberOrString::String(code.to_owned())))
            .collect()
    }

    // ── route/shadowed + route/duplicate (both ends, same app only) ───────────

    #[test]
    fn shadowed_reports_both_ends_on_path_literal() {
        let uri = file_uri("r.py");
        let a = rec(&uri, "get_user", 0, 3, Method::Get, "/users/{id}");
        let b = rec(&uri, "get_me", 1, 8, Method::Get, "/users/me");
        let (a_anchor, b_anchor) = (a.path_range.unwrap(), b.path_range.unwrap());
        let state = state_for(vec![FileFacts::new(uri.clone())], vec![a, b], |_| {});
        let diags = compute(&state, &uri, &[]);
        let shadowed = with_code(&diags, "route/shadowed");
        assert_eq!(shadowed.len(), 2, "{shadowed:?}");

        let victim = shadowed
            .iter()
            .find(|d| d.message.starts_with("Shadowed route"))
            .unwrap();
        assert_eq!(victim.range, b_anchor);
        assert_eq!(victim.tags, Some(vec![DiagnosticTag::UNNECESSARY]));
        let data = victim.data.as_ref().unwrap();
        assert_eq!(data["code"], "route/shadowed");
        assert_eq!(
            data["shadowed_by"]["range"],
            serde_json::to_value(a_anchor).unwrap()
        );

        let shadower = shadowed
            .iter()
            .find(|d| d.message.starts_with("Route /users/{id} shadows"))
            .unwrap();
        assert_eq!(shadower.range, a_anchor);
        assert!(shadower.tags.is_none());
    }

    #[test]
    fn shadowed_handles_params_in_other_segments_and_path_converter() {
        let uri = file_uri("r.py");
        let recs = vec![
            rec(&uri, "a", 0, 1, Method::Get, "/users/{id}/posts/{pid}"),
            rec(&uri, "b", 1, 5, Method::Get, "/users/me/posts/{pid}"),
            rec(&uri, "c", 2, 9, Method::Get, "/files/{p:path}"),
            rec(&uri, "d", 3, 13, Method::Get, "/files/static/logo.png"),
        ];
        let state = state_for(vec![FileFacts::new(uri.clone())], recs, |_| {});
        let diags = compute(&state, &uri, &[]);
        let victims: Vec<_> = with_code(&diags, "route/shadowed")
            .into_iter()
            .filter(|d| d.message.starts_with("Shadowed route"))
            .map(|d| d.message.clone())
            .collect();
        assert_eq!(victims.len(), 2, "{victims:?}");
        assert!(victims.iter().any(|m| m.contains("/users/me/posts/{pid}")));
        assert!(victims.iter().any(|m| m.contains("/files/static/logo.png")));
    }

    #[test]
    fn mid_path_converter_shadows_only_matching_suffix() {
        assert!(!route_shadows("/files/{p:path}/meta", "/files/readme"));
        assert!(route_shadows("/files/{p:path}/meta", "/files/a/b/meta"));
        assert!(route_shadows("/files/{p:path}/meta", "/files/a/meta"));
        assert!(!route_shadows("/files/{p:path}/meta", "/files/meta"));
        let uri = file_uri("r.py");
        let recs = vec![
            rec(&uri, "a", 0, 1, Method::Get, "/files/{p:path}/meta"),
            rec(&uri, "b", 1, 5, Method::Get, "/files/readme"),
            rec(&uri, "c", 2, 9, Method::Get, "/files/x/y/meta"),
        ];
        let state = state_for(vec![FileFacts::new(uri.clone())], recs, |_| {});
        let diags = compute(&state, &uri, &[]);
        let victims: Vec<_> = with_code(&diags, "route/shadowed")
            .into_iter()
            .filter(|d| d.message.starts_with("Shadowed route"))
            .map(|d| d.message.clone())
            .collect();
        assert_eq!(victims.len(), 1, "{victims:?}");
        assert!(victims[0].contains("/files/x/y/meta"));
    }

    #[test]
    fn group_index_agrees_with_pairwise_scan() {
        let uri = file_uri("r.py");
        let paths = [
            "/a/{x}",
            "/a/b",
            "/a/{y:int}",
            "/a/5",
            "/a/{z}/c",
            "/a/b/c",
            "/a/{p:path}",
            "/a/q/r/s",
            "/a/{p:path}/z",
            "/{x}/b",
            "/q/b",
            "/a/{x:uuid}",
            "/a/{w}",
            "/",
            "/a/",
        ];
        let recs: Vec<RouteRecord> = paths
            .iter()
            .enumerate()
            .map(|(i, p)| rec(&uri, &format!("h{i}"), i as u32, i as u32, Method::Get, p))
            .collect();
        let group = GroupIndex::new(recs.iter().collect());
        for later in &paths {
            let mut got: Vec<&str> = group
                .shadowers_of(later)
                .iter()
                .map(|r| path_str(r))
                .collect();
            let mut want: Vec<&str> = paths
                .iter()
                .copied()
                .filter(|e| route_shadows(e, later))
                .collect();
            got.sort_unstable();
            want.sort_unstable();
            assert_eq!(got, want, "shadowers of {later}");
        }
        for earlier in &paths {
            let mut got: Vec<&str> = group
                .shadowed_by(earlier)
                .iter()
                .map(|r| path_str(r))
                .collect();
            let mut want: Vec<&str> = paths
                .iter()
                .copied()
                .filter(|l| route_shadows(earlier, l))
                .collect();
            got.sort_unstable();
            want.sort_unstable();
            assert_eq!(got, want, "shadowed by {earlier}");
        }
    }

    #[test]
    fn duplicate_name_is_per_root_app() {
        let (ua, ub) = (file_uri("a.py"), file_uri("b.py"));
        let mut a = rec(&ua, "one", 0, 3, Method::Get, "/a");
        a.name = "dup".to_owned();
        a.root_app = Some("file:///a.py#app".to_owned());
        let mut b = rec(&ub, "two", 1, 7, Method::Get, "/b");
        b.name = "dup".to_owned();
        b.root_app = Some("file:///b.py#admin".to_owned());
        let mut fa = FileFacts::new(ua.clone());
        fa.url_for_sites.push(crate::state::UrlForSite {
            name: "dup".to_owned(),
            kwarg_names: vec![],
            has_splat_kwargs: false,
            range: Range::default(),
            name_range: None,
        });
        let state = state_for(
            vec![fa, FileFacts::new(ub.clone())],
            vec![a.clone(), b.clone()],
            |_| {},
        );
        assert!(with_code(&compute(&state, &ub, &[]), "route/duplicate-name").is_empty());
        // Same root app: reported.
        b.root_app = a.root_app.clone();
        let mut fa = FileFacts::new(ua.clone());
        fa.url_for_sites.push(crate::state::UrlForSite {
            name: "dup".to_owned(),
            kwarg_names: vec![],
            has_splat_kwargs: false,
            range: Range::default(),
            name_range: None,
        });
        let state = state_for(vec![fa, FileFacts::new(ub.clone())], vec![a, b], |_| {});
        assert_eq!(
            with_code(&compute(&state, &ub, &[]), "route/duplicate-name").len(),
            1
        );
    }

    #[test]
    fn shadowed_silent_when_converter_cannot_match() {
        let uri = file_uri("r.py");
        let recs = vec![
            rec(&uri, "a", 0, 1, Method::Get, "/templates/{uuid}"),
            rec(&uri, "b", 1, 5, Method::Get, "/templates/"),
            rec(&uri, "c", 2, 9, Method::Get, "/n/{v:int}"),
            rec(&uri, "d", 3, 13, Method::Get, "/n/-1"),
        ];
        let state = state_for(vec![FileFacts::new(uri.clone())], recs, |_| {});
        let diags = compute(&state, &uri, &[]);
        assert!(with_code(&diags, "route/shadowed").is_empty(), "{diags:?}");
    }

    #[test]
    fn duplicate_reports_both_ends_across_files_with_related_location() {
        let (ua, ub) = (file_uri("a.py"), file_uri("b.py"));
        let a = rec(&ua, "one", 0, 3, Method::Get, "/items/{id}");
        let b = rec(&ub, "two", 1, 7, Method::Get, "/items/{item_id}");
        let (a_anchor, b_anchor) = (a.path_range.unwrap(), b.path_range.unwrap());
        let state = state_for(
            vec![FileFacts::new(ua.clone()), FileFacts::new(ub.clone())],
            vec![a, b],
            |_| {},
        );

        let diags_a = compute(&state, &ua, &[]);
        let dup_a = with_code(&diags_a, "route/duplicate");
        assert_eq!(dup_a.len(), 1);
        assert_eq!(dup_a[0].range, a_anchor);
        let related = &dup_a[0].related_information.as_ref().unwrap()[0];
        assert_eq!(related.location.uri, ub);
        assert_eq!(related.location.range, b_anchor);
        assert_eq!(related.message, "duplicate registration here");
        assert_eq!(dup_a[0].data.as_ref().unwrap()["code"], "route/duplicate");

        let diags_b = compute(&state, &ub, &[]);
        let dup_b = with_code(&diags_b, "route/duplicate");
        assert_eq!(dup_b.len(), 1);
        assert_eq!(dup_b[0].range, b_anchor);
        let related = &dup_b[0].related_information.as_ref().unwrap()[0];
        assert_eq!(related.location.range, a_anchor);
        assert_eq!(related.message, "first registration here");
    }

    #[test]
    fn duplicate_and_shadow_skip_other_apps_methods_and_unknown_roots() {
        let uri = file_uri("r.py");
        let variants: Vec<(Method, Option<&str>)> = vec![
            (Method::Post, Some("file:///main.py#app")),
            (Method::Get, Some("file:///other.py#app")),
            (Method::Get, None),
        ];
        // `/items/{id}` would shadow and `/items/x` would duplicate the target.
        for (method, root) in variants {
            for other_path in ["/items/{id}", "/items/x"] {
                let mut other = rec(&uri, "other", 0, 1, method.clone(), other_path);
                other.root_app = root.map(str::to_owned);
                let target = rec(&uri, "target", 1, 5, Method::Get, "/items/x");
                let state = state_for(
                    vec![FileFacts::new(uri.clone())],
                    vec![other, target],
                    |_| {},
                );
                let diags = compute(&state, &uri, &[]);
                assert!(with_code(&diags, "route/duplicate").is_empty(), "{diags:?}");
                assert!(with_code(&diags, "route/shadowed").is_empty(), "{diags:?}");
            }
        }
    }

    #[test]
    fn route_anchor_falls_back_to_handler_first_line() {
        let uri = file_uri("r.py");
        let mut a = rec(&uri, "a", 0, 3, Method::Get, "/x");
        a.path_range = None;
        let b = rec(&uri, "b", 1, 8, Method::Get, "/x");
        let handler_start = a.handler.range.start;
        let state = state_for(vec![FileFacts::new(uri.clone())], vec![a, b], |_| {});
        let diags = compute(&state, &uri, &[]);
        let anchors: Vec<Range> = with_code(&diags, "route/duplicate")
            .iter()
            .map(|d| d.range)
            .collect();
        assert!(anchors.contains(&Range {
            start: handler_start,
            end: Position::new(handler_start.line + 1, 0),
        }));
    }

    // ── route/duplicate-operation-id ──────────────────────────────────────────

    #[test]
    fn duplicate_operation_id_reports_both_ends() {
        let (ua, ub) = (file_uri("a.py"), file_uri("b.py"));
        let mut a = rec(&ua, "one", 0, 3, Method::Get, "/a");
        a.operation_id = Some("dup".to_owned());
        a.operation_id_range = Some(rng(3, 40, 43));
        let mut b = rec(&ub, "two", 1, 7, Method::Post, "/b");
        b.operation_id = Some("dup".to_owned());
        b.operation_id_range = Some(rng(7, 41, 44));
        let state = state_for(
            vec![FileFacts::new(ua.clone()), FileFacts::new(ub.clone())],
            vec![a, b],
            |_| {},
        );
        let diags_a = compute(&state, &ua, &[]);
        let d = with_code(&diags_a, "route/duplicate-operation-id");
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].range, rng(3, 40, 43));
        assert_eq!(
            d[0].related_information.as_ref().unwrap()[0].location.range,
            rng(7, 41, 44)
        );
        let diags_b = compute(&state, &ub, &[]);
        let d = with_code(&diags_b, "route/duplicate-operation-id");
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].range, rng(7, 41, 44));
    }

    #[test]
    fn duplicate_operation_id_silent_for_same_handler_other_apps_and_none() {
        let uri = file_uri("r.py");
        // Same handler mounted twice: not a conflict between two handlers.
        let mut a = rec(&uri, "one", 0, 3, Method::Get, "/a");
        a.operation_id = Some("same".to_owned());
        let mut a2 = a.clone();
        a2.id = RouteId("second-mount".to_owned());
        a2.resolved_path = ResolvedPath::Resolved("/v2/a".to_owned());
        // Same id in another app, and records without an id.
        let mut other_app = rec(&uri, "two", 1, 7, Method::Get, "/b");
        other_app.operation_id = Some("same".to_owned());
        other_app.root_app = Some("file:///other.py#app".to_owned());
        let plain = rec(&uri, "three", 2, 11, Method::Get, "/c");
        let state = state_for(
            vec![FileFacts::new(uri.clone())],
            vec![a, a2, other_app, plain],
            |_| {},
        );
        let diags = compute(&state, &uri, &[]);
        assert!(
            with_code(&diags, "route/duplicate-operation-id").is_empty(),
            "{diags:?}"
        );
    }

    // ── route/path-param-marker ───────────────────────────────────────────────

    #[test]
    fn path_param_marker_fires_only_for_path_parameter_names() {
        use crate::state::ParamMarker;
        let uri = file_uri("r.py");
        let mut r = rec(&uri, "get", 0, 3, Method::Get, "/items/{item_id}");
        r.path_params = vec![PathParam {
            name: "item_id".to_owned(),
            converter: PathConverter::Str,
        }];
        r.handler_params = vec!["item_id".to_owned(), "q".to_owned()];
        r.param_markers = vec![
            ParamMarker {
                name: "item_id".to_owned(),
                kind: "Query".to_owned(),
                range: rng(4, 20, 27),
            },
            ParamMarker {
                name: "q".to_owned(),
                kind: "Query".to_owned(),
                range: rng(4, 40, 47),
            },
        ];
        let state = state_for(vec![FileFacts::new(uri.clone())], vec![r], |_| {});
        let diags = compute(&state, &uri, &[]);
        let d = with_code(&diags, "route/path-param-marker");
        assert_eq!(d.len(), 1, "{d:?}");
        assert_eq!(d[0].range, rng(4, 20, 27));
        assert!(d[0].message.contains("item_id") && d[0].message.contains("Query"));
    }

    // ── route/prefix-* ────────────────────────────────────────────────────────

    #[test]
    fn prefix_diags_cover_leading_and_trailing_slash() {
        let codes = |p: PrefixValue| -> Vec<String> {
            let mut out = vec![];
            prefix_diags(&p, Range::default(), &mut out);
            out.into_iter()
                .map(|d| match d.code {
                    Some(NumberOrString::String(s)) => s,
                    _ => String::new(),
                })
                .collect()
        };
        let lit = |s: &str| PrefixValue::Literal(s.to_owned());
        assert!(codes(lit("")).is_empty(), "empty prefix is allowed");
        assert!(codes(lit("/api")).is_empty());
        assert!(codes(PrefixValue::Unresolved).is_empty());
        assert_eq!(codes(lit("api")), ["route/prefix-no-leading-slash"]);
        assert_eq!(codes(lit("/api/")), ["route/prefix-trailing-slash"]);
        assert_eq!(codes(lit("/")), ["route/prefix-trailing-slash"]);
        assert_eq!(
            codes(lit("api/")),
            [
                "route/prefix-no-leading-slash",
                "route/prefix-trailing-slash"
            ]
        );
    }

    #[test]
    fn prefix_checks_anchor_on_prefix_literal_and_skip_mounts() {
        use crate::state::{IncludeCall, RouterDecl};
        let uri = file_uri("app.py");
        let mut f = FileFacts::new(uri.clone());
        f.routers.push(RouterDecl {
            name: "r".to_owned(),
            prefix: PrefixValue::Literal("api".to_owned()),
            prefix_range: Some(rng(1, 20, 23)),
            range: rng(1, 0, 30),
            ..Default::default()
        });
        f.includes.push(IncludeCall {
            target: "r".to_owned(),
            prefix: PrefixValue::Literal("/v1/".to_owned()),
            prefix_range: Some(rng(4, 30, 35)),
            app_name: "app".to_owned(),
            range: rng(4, 0, 40),
            ..Default::default()
        });
        f.includes.push(IncludeCall {
            target: "sub".to_owned(),
            prefix: PrefixValue::Literal("ext".to_owned()),
            prefix_range: Some(rng(5, 0, 3)),
            is_mount: true,
            range: rng(5, 0, 20),
            ..Default::default()
        });
        let state = state_for(vec![f], vec![], |l| {
            l.included_routers.insert((uri.clone(), "r".to_owned()));
        });
        let diags = compute(&state, &uri, &[]);
        let lead = with_code(&diags, "route/prefix-no-leading-slash");
        let trail = with_code(&diags, "route/prefix-trailing-slash");
        assert_eq!(lead.len(), 1);
        assert_eq!(lead[0].range, rng(1, 20, 23));
        assert_eq!(trail.len(), 1);
        assert_eq!(trail[0].range, rng(4, 30, 35));
        assert_eq!(diags.len(), 2, "mount prefix is not checked: {diags:?}");
    }

    // ── route/include-before-routes ───────────────────────────────────────────

    fn include_order_state(
        include_line: u32,
        route_line: u32,
        include_scope: Option<&str>,
        route_target: &str,
    ) -> (std::sync::Arc<WorkspaceState>, Uri) {
        use crate::state::{IncludeCall, RouteFact, RouterDecl};
        let uri = file_uri("app.py");
        let mut f = FileFacts::new(uri.clone());
        f.routers.push(RouterDecl {
            name: "router".to_owned(),
            range: rng(0, 0, 10),
            ..Default::default()
        });
        f.includes.push(IncludeCall {
            target: "router".to_owned(),
            app_name: "app".to_owned(),
            scope: include_scope.map(str::to_owned),
            range: rng(include_line, 0, 30),
            ..Default::default()
        });
        f.routes.push(RouteFact {
            object_name: route_target.to_owned(),
            handler_range: Range {
                start: Position::new(route_line, 0),
                end: Position::new(route_line + 2, 0),
            },
            block_range: Range {
                start: Position::new(route_line, 0),
                end: Position::new(route_line + 2, 0),
            },
            ..Default::default()
        });
        let state = state_for(vec![f], vec![], |l| {
            l.included_routers
                .insert((uri.clone(), "router".to_owned()));
        });
        (state, uri)
    }

    #[test]
    fn include_before_routes_fires_when_route_registered_after_include() {
        let (state, uri) = include_order_state(5, 8, None, "router");
        let diags = compute(&state, &uri, &[]);
        let d = with_code(&diags, "route/include-before-routes");
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].range, rng(5, 0, 30));
        assert_eq!(
            d[0].related_information.as_ref().unwrap()[0]
                .location
                .range
                .start
                .line,
            8
        );
    }

    #[test]
    fn include_before_routes_uses_add_api_route_call_position() {
        // `router.add_api_route("/x", endpoint)` after the include, endpoint defined above it.
        let (state, uri) = include_order_state(5, 8, None, "router");
        {
            let mut f = state.file_facts.get_mut(&uri).unwrap();
            f.routes[0].handler_range = rng(1, 0, 10);
        }
        let diags = compute(&state, &uri, &[]);
        assert_eq!(with_code(&diags, "route/include-before-routes").len(), 1);
    }

    #[test]
    fn include_before_routes_silent_for_other_order_scope_or_router() {
        for (inc, route, scope, target) in [
            (8, 2, None, "router"),               // route added first (correct order)
            (5, 8, Some("create_app"), "router"), // include inside a function
            (5, 8, None, "other_router"),         // different router
        ] {
            let (state, uri) = include_order_state(inc, route, scope, target);
            let diags = compute(&state, &uri, &[]);
            assert!(
                with_code(&diags, "route/include-before-routes").is_empty(),
                "{inc} {route} {scope:?} {target}: {diags:?}"
            );
        }
    }

    // ── Linker-confirmed declarations and class-body scopes (real extraction) ───

    fn linked_state(files: &[(&str, &str)]) -> std::sync::Arc<WorkspaceState> {
        let state = WorkspaceState::new(crate::config::ResolvedConfig::default_for_root(
            std::path::PathBuf::from("/w"),
        ));
        for (path, src) in files {
            let u: Uri = format!("file:///w/{path}").parse().unwrap();
            let tree = crate::parsing::parse_file(src.as_bytes());
            let facts = crate::server::extract_all_facts(
                src.as_bytes(),
                &tree,
                &u,
                false,
                &[],
                Encoding::Utf8,
            );
            state.file_facts.insert(u, facts);
        }
        let linked = crate::linking::link_for_test(&state);
        state.linked.store(Arc::new(linked));
        state
    }

    fn codes_in(state: &WorkspaceState, path: &str, code: &str) -> usize {
        let u: Uri = format!("file:///w/{path}").parse().unwrap();
        with_code(&compute(state, &u, &[]), code).len()
    }

    #[test]
    fn subclass_built_router_from_another_file_is_checked_for_inclusion() {
        let base = "from fastapi import APIRouter\n\nclass AuditedRouter(APIRouter):\n    pass\n";
        let mk = "from app.base import AuditedRouter\nrouter = AuditedRouter(prefix=\"/x\")\n";
        let main = "from fastapi import FastAPI\nfrom app import used\napp = FastAPI()\napp.include_router(used.router)\n";
        let state = linked_state(&[
            ("app/base.py", base),
            ("app/used.py", mk),
            ("app/orphan.py", mk),
            ("app/main.py", main),
        ]);
        assert_eq!(
            codes_in(&state, "app/orphan.py", "route/router-not-included"),
            1
        );
        assert_eq!(
            codes_in(&state, "app/used.py", "route/router-not-included"),
            0
        );
    }

    #[test]
    fn class_body_route_after_module_include_is_include_before_routes() {
        let head = "from fastapi import APIRouter, FastAPI\nrouter = APIRouter()\napp = FastAPI()\napp.include_router(router)\n";
        let own = format!(
            "{head}class V:\n    router = APIRouter()\n\n    @router.get(\"/x\")\n    def x(self): ...\n"
        );
        let shared = format!("{head}class V:\n    @router.get(\"/x\")\n    def x(self): ...\n");
        let state = linked_state(&[("a.py", shared.as_str())]);
        assert_eq!(codes_in(&state, "a.py", "route/include-before-routes"), 1);
        let state = linked_state(&[("a.py", own.as_str())]);
        assert_eq!(codes_in(&state, "a.py", "route/include-before-routes"), 0);
    }

    #[test]
    fn class_body_router_is_silenced_by_unrelated_unresolved_include() {
        let src = "import ext\nfrom fastapi import APIRouter, FastAPI\napp = FastAPI()\norphan = APIRouter()\n\nclass V:\n    inner = APIRouter()\n\napp.include_router(ext.thing)\n";
        let state = linked_state(&[("a.py", src)]);
        let u: Uri = "file:///w/a.py".parse().unwrap();
        let diags = compute(&state, &u, &[]);
        let msgs: Vec<&str> = with_code(&diags, "route/router-not-included")
            .iter()
            .map(|d| d.message.as_str())
            .collect();
        assert_eq!(msgs, ["Router not included: orphan."]);
    }

    // ── H6: prefix params are path params ─────────────────────────────────────

    fn prefixed_item_route(uri: &Uri) -> RouteRecord {
        RouteRecord {
            resolved_path: ResolvedPath::Resolved("/orgs/{org_id}/items/{item_id}".to_owned()),
            decorator_path: "/items/{item_id}".to_owned(),
            path_params: vec![
                PathParam {
                    name: "org_id".to_owned(),
                    converter: PathConverter::Str,
                },
                PathParam {
                    name: "item_id".to_owned(),
                    converter: PathConverter::Str,
                },
            ],
            handler_params: vec!["item_id".to_owned()],
            ..rec(uri, "get_item", 0, 3, Method::Get, "/items/{item_id}")
        }
    }

    #[test]
    fn param_missing_arg_uses_resolved_path_params() {
        let uri = file_uri("r.py");
        let r = prefixed_item_route(&uri);
        let anchor = r.path_range.unwrap();
        let state = state_for(vec![FileFacts::new(uri.clone())], vec![r], |_| {});
        let diags = compute(&state, &uri, &[]);
        let d = with_code(&diags, "route/param-missing-arg");
        assert_eq!(d.len(), 1, "{d:?}");
        assert!(d[0].message.contains("org_id"));
        assert_eq!(
            d[0].range, anchor,
            "prefix param is not in the decorator literal"
        );
        assert_eq!(d[0].data.as_ref().unwrap()["param"], "org_id");
    }

    #[test]
    fn url_param_mismatch_counts_prefix_params_and_links_route() {
        use crate::state::UrlForSite;
        let uri = file_uri("r.py");
        let r = prefixed_item_route(&uri);
        let route_anchor_range = r.path_range.unwrap();
        let rid = r.id.clone();
        let site = |kwargs: &[&str]| UrlForSite {
            name: "get_item".to_owned(),
            kwarg_names: kwargs.iter().map(|k| (*k).to_owned()).collect(),
            has_splat_kwargs: false,
            range: rng(20, 0, 40),
            name_range: Some(rng(20, 14, 22)),
        };
        let caller = file_uri("caller.py");
        let mut f = FileFacts::new(caller.clone());
        f.url_for_sites.push(site(&["org_id", "item_id"]));
        let state = state_for(vec![f, FileFacts::new(uri.clone())], vec![r.clone()], |l| {
            l.route_names
                .insert("get_item".to_owned(), vec![rid.clone()]);
        });
        assert!(
            with_code(&compute(&state, &caller, &[]), "url/param-mismatch").is_empty(),
            "org_id comes from the router prefix"
        );

        let mut f = FileFacts::new(caller.clone());
        f.url_for_sites.push(site(&["item_id"]));
        let state = state_for(vec![f, FileFacts::new(uri.clone())], vec![r], |l| {
            l.route_names
                .insert("get_item".to_owned(), vec![rid.clone()]);
        });
        let diags = compute(&state, &caller, &[]);
        let d = with_code(&diags, "url/param-mismatch");
        assert_eq!(d.len(), 1);
        assert!(d[0].message.contains("missing: org_id"));
        assert_eq!(d[0].range, rng(20, 14, 22), "anchored on the name string");
        let related = &d[0].related_information.as_ref().unwrap()[0];
        assert_eq!(related.location.uri, uri);
        assert_eq!(related.location.range, route_anchor_range);
    }

    // ── env gating (H15) ──────────────────────────────────────────────────────

    fn env_site(key: &str) -> crate::state::EnvLookupSite {
        crate::state::EnvLookupSite {
            key: key.to_owned(),
            has_default: false,
            loader: crate::state::EnvLoader::OsEnviron,
            range: rng(1, 0, 20),
            key_range: rng(1, 10, 18),
            replace_range: rng(1, 11, 17),
        }
    }

    fn settings_class(keys: &[&str]) -> crate::state::SettingsClassDecl {
        crate::state::SettingsClassDecl {
            class_name: "Settings".to_owned(),
            superclass_names: vec!["BaseSettings".to_owned()],
            env_prefix: None,
            env_file: None,
            fields: keys
                .iter()
                .map(|k| crate::state::SettingsField {
                    field_name: k.to_lowercase(),
                    env_key: Some((*k).to_owned()),
                    has_default: false,
                    range: rng(3, 4, 20),
                })
                .collect(),
            range: rng(2, 0, 30),
        }
    }

    #[test]
    fn env_checks_silent_without_any_env_source() {
        let uri = file_uri("app.py");
        let mut f = FileFacts::new(uri.clone());
        f.env_lookups.push(env_site("SENTRY_DSN"));
        f.settings_classes
            .push(settings_class(&["APP_DATABASE_URL"]));
        let state = state_for(vec![f], vec![], |_| {});
        let diags = compute(&state, &uri, &[]);
        assert!(
            with_code(&diags, "env/undefined-key").is_empty(),
            "{diags:?}"
        );
        assert!(
            with_code(&diags, "settings/env-key-missing").is_empty(),
            "{diags:?}"
        );
    }

    #[test]
    fn env_checks_compare_keys_case_insensitively() {
        let uri = file_uri("app.py");
        let mut f = FileFacts::new(uri.clone());
        f.env_lookups.push(env_site("SENTRY_DSN"));
        f.env_lookups.push(env_site("OTHER_KEY"));
        f.settings_classes
            .push(settings_class(&["APP_DATABASE_URL", "APP_MISSING"]));
        let state = state_for(vec![f], vec![], |l| {
            l.env_index.insert(
                "sentry_dsn".to_owned(),
                crate::state::EnvEntry {
                    value: "x".to_owned(),
                    locations: vec![],
                    from_process_env: false,
                },
            );
            l.env_file_keys.insert("app_database_url".to_owned());
        });
        state.env_file_entries.insert(
            file_uri(".env"),
            vec![crate::parsing::dotenv::DotenvEntry {
                key: "app_database_url".to_owned(),
                value: "x".to_owned(),
                line: 0,
            }],
        );
        let diags = compute(&state, &uri, &[]);
        let undefined = with_code(&diags, "env/undefined-key");
        assert_eq!(undefined.len(), 1, "{undefined:?}");
        assert!(undefined[0].message.contains("OTHER_KEY"));
        assert_eq!(
            undefined[0].data.as_ref().unwrap()["code"],
            "env/undefined-key"
        );
        let missing = with_code(&diags, "settings/env-key-missing");
        assert_eq!(missing.len(), 1, "{missing:?}");
        assert!(missing[0].message.contains("APP_MISSING"));
    }

    // ── di/override-unused (H17) ──────────────────────────────────────────────

    #[test]
    fn override_unused_resolves_dotted_keys_and_aliases() {
        use crate::state::OverrideSite;
        let uri = file_uri("tests.py");
        let mut f = FileFacts::new(uri.clone());
        for (i, name) in ["deps.get_db", "db", "deps.gone"].into_iter().enumerate() {
            f.override_sites.push(OverrideSite {
                name: name.to_owned(),
                range: rng(i as u32, 0, 10),
            });
        }
        f.import_alias_originals
            .insert("db".to_owned(), "get_db".to_owned());
        let state = state_for(vec![f], vec![], |l| {
            l.dep_params.insert("get_db".to_owned(), vec![]);
        });
        let diags = compute(&state, &uri, &[]);
        let unused = with_code(&diags, "di/override-unused");
        assert_eq!(unused.len(), 1, "{unused:?}");
        assert!(unused[0].message.contains("deps.gone"));
    }

    // ── oauth2 / test-path gating ─────────────────────────────────────────────

    fn oauth_diag_count(tweak: impl FnOnce(&mut Linked, &Uri)) -> usize {
        let uri = file_uri("app.py");
        let mut f = FileFacts::new(uri.clone());
        f.security_scheme_sites
            .push(crate::state::SecuritySchemeSite {
                path: "/token".to_owned(),
                range: rng(1, 0, 10),
                replace_range: rng(1, 1, 9),
            });
        let state = state_for(vec![f], vec![], |l| tweak(l, &uri));
        with_code(&compute(&state, &uri, &[]), "oauth2/unknown-token-url").len()
    }

    #[test]
    fn oauth2_unknown_token_url_silent_when_any_route_is_unlinked() {
        assert_eq!(oauth_diag_count(|_, _| {}), 1);
        // REQ-DIAG-21: an unlinked route may be the one the reference points at.
        assert_eq!(oauth_diag_count(|l, _| l.has_unresolved_routes = true), 0);
        assert_eq!(oauth_diag_count(|l, _| l.has_unresolved_include = true), 0);
        assert_eq!(oauth_diag_count(|l, _| l.unresolvable_mounts = true), 0);
        // A matching route silences it.
        assert_eq!(
            oauth_diag_count(|l, uri| {
                let r = rec(uri, "token", 0, 5, Method::Post, "/token");
                l.route_index.insert(r.id.clone(), vec![r]);
            }),
            0
        );
    }

    fn client_call(path: &str) -> crate::state::ClientCall {
        crate::state::ClientCall {
            fixture_name: "client".to_owned(),
            method: Method::Get,
            path: path.to_owned(),
            is_prefix: false,
            path_depth: None,
            fstring_segments: None,
            range: rng(6, 4, 40),
            path_range: rng(6, 20, 20 + path.len() as u32),
        }
    }

    fn test_path_diags(path: &str, tweak: impl FnOnce(&mut Linked, &Uri)) -> Vec<Diagnostic> {
        let uri = file_uri("test_app.py");
        let mut f = FileFacts::new(uri.clone());
        f.client_calls.push(client_call(path));
        let route_uri = file_uri("app.py");
        let items = rec(&route_uri, "get_item", 0, 3, Method::Get, "/items/{id}");
        let state = state_for(vec![f], vec![items], |l| tweak(l, &uri));
        if let Ok(mut cfg) = state.config.try_write() {
            cfg.features.test_unknown_paths = true;
        }
        compute(&state, &uri, &[])
    }

    #[test]
    fn test_unknown_path_anchors_on_path_literal_with_suggestion() {
        let diags = test_path_diags("/itms/5", |_, _| {});
        let d = with_code(&diags, "test/unknown-path");
        assert_eq!(d.len(), 1, "{diags:?}");
        assert_eq!(d[0].range, rng(6, 20, 27));
        assert!(
            d[0].message.contains("Did you mean `/items/{id}`"),
            "{}",
            d[0].message
        );

        let diags = test_path_diags("/completely/else", |_, _| {});
        let d = with_code(&diags, "test/unknown-path");
        assert_eq!(d.len(), 1);
        assert!(!d[0].message.contains("Did you mean"));
    }

    #[test]
    fn test_unknown_path_skips_ambiguous_calls_and_opaque_includes() {
        let diags = test_path_diags("/itms/5", |l, uri| {
            l.ambiguous_client_calls
                .insert((uri.clone(), rng(6, 4, 40)));
        });
        assert!(with_code(&diags, "test/unknown-path").is_empty());
        let diags = test_path_diags("/itms/5", |l, _| l.has_unresolved_include = true);
        assert!(with_code(&diags, "test/unknown-path").is_empty());
        let diags = test_path_diags("/itms/5", |l, _| l.unresolvable_mounts = true);
        assert!(with_code(&diags, "test/unknown-path").is_empty());
    }

    #[test]
    fn apply_noqa_is_case_insensitive() {
        let source = "a  # NOQA\nb  # NoQA: ROUTE/DUPLICATE\nc  # NOQA: di/cycle";
        let kept = apply_noqa(
            vec![
                make_diag_on_line(0, "route/duplicate"),
                make_diag_on_line(1, "route/duplicate"),
                make_diag_on_line(2, "route/duplicate"),
            ],
            source,
        );
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].range.start.line, 2);
    }

    // ── Issue 1: route/duplicate-name gated on url_for usage ─────────────────

    fn make_dup_name_state(
        name: &str,
        path_a: &str,
        path_b: &str,
        url_for_name: Option<&str>,
    ) -> (std::sync::Arc<crate::state::WorkspaceState>, Uri) {
        use crate::config::ResolvedConfig;
        use crate::state::{
            FileFacts, Linked, Location as StateLocation, Method, ResolvedPath, RouteId,
            RouteRecord, UrlForSite,
        };
        use std::sync::Arc;
        use tower_lsp_server::ls_types::Position;

        let uri_a: Uri = "file:///a.py".parse().unwrap();
        let uri_b: Uri = "file:///b.py".parse().unwrap();

        let make_rec = |uri: &Uri, ordinal: u32, path: &str| -> (RouteId, RouteRecord) {
            let id = RouteId(format!("{}:{}:{}", uri.as_str(), path, ordinal));
            let rec = RouteRecord {
                id: id.clone(),
                ordinal,
                name: name.to_owned(),
                method: Method::Get,
                resolved_path: ResolvedPath::Resolved(path.to_owned()),
                decorator_path: path
                    .split('/')
                    .next_back()
                    .map(|s| format!("/{s}"))
                    .unwrap_or_else(|| path.to_owned()),
                chain: vec![],
                handler: StateLocation {
                    uri: uri.clone(),
                    range: Range {
                        start: Position::new(1, 0),
                        end: Position::new(1, 10),
                    },
                },
                path_params: vec![],
                response_model: None,
                response_model_range: None,
                return_annotation: None,
                dependencies: vec![],
                middleware: vec![],
                path_range: None,
                path_quote_width: None,
                handler_params: vec![],
                handler_param_ranges: vec![],
                param_insert: None,
                handler_has_splat_args: false,
                handler_params_known: true,
                ..crate::state::RouteRecord::test_default()
            };
            (id, rec)
        };

        let (rid_a, rec_a) = make_rec(&uri_a, 0, path_a);
        let (rid_b, rec_b) = make_rec(&uri_b, 1, path_b);

        let mut linked = Linked::default();
        linked.route_index.insert(rid_a, vec![rec_a]);
        linked.route_index.insert(rid_b, vec![rec_b]);

        let state = crate::state::WorkspaceState::new(ResolvedConfig::default_for_root(
            std::path::PathBuf::from("/tmp"),
        ));

        let mut facts_a = FileFacts::new(uri_a.clone());
        if let Some(n) = url_for_name {
            facts_a.url_for_sites.push(UrlForSite {
                name: n.to_owned(),
                kwarg_names: vec![],
                has_splat_kwargs: false,
                range: Range::default(),
                name_range: None,
            });
        }
        state.file_facts.insert(uri_a.clone(), facts_a);
        state
            .file_facts
            .insert(uri_b.clone(), FileFacts::new(uri_b));
        state.linked.store(Arc::new(linked));

        (state, uri_a)
    }

    #[test]
    fn route_duplicate_name_suppressed_when_not_used_in_url_for() {
        let (state, uri) = make_dup_name_state(
            "index_view",
            "/projects/list",
            "/companies/list",
            None, // no url_for call anywhere
        );
        let diags = compute(&state, &uri, &[]);
        let dup_name: Vec<_> = diags
            .iter()
            .filter(|d| d.code == Some(NumberOrString::String("route/duplicate-name".to_owned())))
            .collect();
        assert!(
            dup_name.is_empty(),
            "route/duplicate-name must not fire when name is never used in url_for; got {:?}",
            dup_name,
        );
    }

    #[test]
    fn route_duplicate_name_fires_when_name_used_in_url_for() {
        let (state, uri) = make_dup_name_state(
            "index_view",
            "/projects/list",
            "/companies/list",
            Some("index_view"), // url_for('index_view') present
        );
        let diags = compute(&state, &uri, &[]);
        let dup_name: Vec<_> = diags
            .iter()
            .filter(|d| d.code == Some(NumberOrString::String("route/duplicate-name".to_owned())))
            .collect();
        assert!(
            !dup_name.is_empty(),
            "route/duplicate-name must fire when name is used in url_for",
        );
    }

    // ── Issue 2: param-missing-arg with Depends() in handler signature ────────

    fn make_state_with_dep(
        path: &str,
        handler_params: Vec<String>,
        dep_in_signature: Option<&str>, // dep fn name used in handler signature Depends()
        dep_params: Vec<String>,        // params that dep fn accepts
        nested_dep: Option<(&str, Vec<String>)>, // (nested_dep_name, its_params)
    ) -> (std::sync::Arc<crate::state::WorkspaceState>, Uri) {
        use crate::config::ResolvedConfig;
        use crate::state::AnnotatedParam;
        use crate::state::{
            FileFacts, Linked, Location as StateLocation, Method, ResolvedPath, RouteId,
            RouteRecord,
        };
        use std::sync::Arc;

        let uri: Uri = "file:///router.py".parse().unwrap();
        let path_params = crate::util::extract_path_params(path);
        let id = RouteId(format!("app.handler:{path}:GET"));
        let rec = RouteRecord {
            id: id.clone(),
            ordinal: 0,
            name: "handler".to_owned(),
            method: Method::Get,
            resolved_path: ResolvedPath::Resolved(path.to_owned()),
            decorator_path: path.to_owned(),
            chain: vec![],
            handler: StateLocation {
                uri: uri.clone(),
                range: Range::default(),
            },
            path_params,
            response_model: None,
            response_model_range: None,
            return_annotation: None,
            dependencies: vec![],
            middleware: vec![],
            path_range: None,
            path_quote_width: None,
            handler_params,
            handler_param_ranges: vec![],
            param_insert: None,
            handler_has_splat_args: false,
            handler_params_known: true,
            ..crate::state::RouteRecord::test_default()
        };

        let mut linked = Linked::default();
        linked.route_index.insert(id, vec![rec]);
        if let Some(dep_name) = dep_in_signature {
            linked
                .dep_params
                .insert(dep_name.to_owned(), dep_params.clone());
        }
        if let Some((nested_name, nested_params)) = &nested_dep {
            linked
                .dep_params
                .insert(nested_name.to_string(), nested_params.clone());
        }

        let state = crate::state::WorkspaceState::new(ResolvedConfig::default_for_root(
            std::path::PathBuf::from("."),
        ));

        let mut facts = FileFacts::new(uri.clone());
        if let Some(dep_name) = dep_in_signature.as_ref().copied() {
            // Simulate: handler signature has `obj = Depends(dep_name)`
            facts.annotated_params.push(AnnotatedParam {
                containing_func: "handler".to_owned(),
                param_name: "obj".to_owned(),
                is_annotated: false,
                annotation_range: Range::default(),
                default_range: Some(Range::default()),
                type_text: "SomeType".to_owned(),
                depends_text: format!("Depends({dep_name})"),
                has_extra_args: false,
            });
            // If there's a nested dep, simulate that dep_name's signature also has a Depends
            if let Some((nested_name, _)) = &nested_dep {
                facts.annotated_params.push(AnnotatedParam {
                    containing_func: dep_name.to_owned(),
                    param_name: "inner".to_owned(),
                    is_annotated: false,
                    annotation_range: Range::default(),
                    default_range: Some(Range::default()),
                    type_text: "InnerType".to_owned(),
                    depends_text: format!("Depends({nested_name})"),
                    has_extra_args: false,
                });
            }
        }
        state.file_facts.insert(uri.clone(), facts);
        state
            .linked
            .store(Arc::new(with_param_caches(&state, linked)));

        (state, uri)
    }

    #[test]
    fn param_not_unbound_when_dep_in_handler_signature_consumes_it() {
        // @router.get("/{id}")
        // async def handler(obj: Project = Depends(get_project)):
        //     pass
        // get_project(id: int) → dep_params["get_project"] = ["id"]
        let (state, uri) = make_state_with_dep(
            "/{id}",
            vec!["obj".to_owned()],
            Some("get_project"),
            vec!["id".to_owned()],
            None,
        );
        let diags = compute(&state, &uri, &[]);
        let missing: Vec<_> = diags
            .iter()
            .filter(|d| {
                d.code == Some(NumberOrString::String("route/param-missing-arg".to_owned()))
            })
            .collect();
        assert!(
            missing.is_empty(),
            "param-missing-arg must not fire when dep in handler signature consumes the path param; got {:?}",
            missing,
        );
    }

    #[test]
    fn param_not_unbound_when_dep_is_nested_two_levels() {
        // @router.get("/{id}")
        // async def handler(obj = Depends(check_auth)):
        //     pass
        // check_auth has inner = Depends(get_project)
        // get_project(id: int)
        let (state, uri) = make_state_with_dep(
            "/{id}",
            vec!["obj".to_owned()],
            Some("check_auth"),
            vec!["inner".to_owned()], // check_auth's direct params
            Some(("get_project", vec!["id".to_owned()])),
        );
        let diags = compute(&state, &uri, &[]);
        let missing: Vec<_> = diags
            .iter()
            .filter(|d| {
                d.code == Some(NumberOrString::String("route/param-missing-arg".to_owned()))
            })
            .collect();
        assert!(
            missing.is_empty(),
            "param-missing-arg must not fire when nested dep consumes the path param; got {:?}",
            missing,
        );
    }

    #[test]
    fn param_bound_by_type_alias_dep_suppresses_diag() {
        // Models the CurrentProject pattern:
        //   CurrentProject = Annotated[Project, Depends(fetch_project)]
        //   async def view_project(project: CurrentProject): ...  (path /{id:uuid})
        // fetch_project(id: uuid.UUID) consumes the path param — no diagnostic expected.
        let state = WorkspaceState::new(crate::config::ResolvedConfig::default_for_root(
            std::path::PathBuf::from("."),
        ));
        let uri: Uri = "file:///router.py".parse().unwrap();
        let mut facts = FileFacts::new(uri.clone());
        facts
            .dep_type_aliases
            .insert("CurrentProject".to_owned(), "fetch_project".to_owned());
        facts
            .plain_typed_params
            .push(crate::state::PlainTypedParam {
                containing_func: "handler".to_owned(),
                param_name: "project".to_owned(),
                type_name: "CurrentProject".to_owned(),
                annotation_range: Range::default(),
            });
        state.file_facts.insert(uri.clone(), facts);

        let path_params = vec![PathParam {
            name: "id".to_owned(),
            converter: PathConverter::Uuid,
        }];
        let (route_id, record) = make_route_record_with_params(
            &uri,
            "/projects/{id:uuid}",
            path_params,
            vec!["project".to_owned()],
            false,
            true,
        );
        let mut linked = Linked::default();
        linked.route_index.insert(route_id, vec![record]);
        linked
            .dep_params
            .insert("fetch_project".to_owned(), vec!["id".to_owned()]);
        state
            .linked
            .store(Arc::new(with_param_caches(&state, linked)));

        let diags = compute(&state, &uri, &[]);
        let missing: Vec<_> = diags
            .iter()
            .filter(|d| {
                d.code == Some(NumberOrString::String("route/param-missing-arg".to_owned()))
            })
            .collect();
        assert!(
            missing.is_empty(),
            "param-missing-arg must not fire when path param is consumed via type alias dep; got {:?}",
            missing,
        );
    }

    // ── test/unknown-path ────────────────────────────────────────────────────

    #[test]
    fn test_unknown_path_diag_properties() {
        use tower_lsp_server::ls_types::Position;
        let range = Range {
            start: Position::new(5, 10),
            end: Position::new(5, 30),
        };
        let d = test_unknown_path_diag("/api/missing", None, range);
        assert!(!d.message.contains("Did you mean"));
        let d = test_unknown_path_diag("/api/missing", Some("/api/messing"), range);
        assert!(d.message.contains("Did you mean `/api/messing`"));
        assert_eq!(d.severity, Some(DiagnosticSeverity::WARNING));
        assert_eq!(
            d.code,
            Some(NumberOrString::String("test/unknown-path".to_owned()))
        );
        assert!(d.message.contains("/api/missing"));
        assert_eq!(d.source, Some("fastapi-lsp".to_owned()));
    }

    // ── apply_noqa ───────────────────────────────────────────────────────────

    fn make_diag_on_line(line: u32, code: &str) -> Diagnostic {
        use tower_lsp_server::ls_types::Position;
        Diagnostic {
            range: Range {
                start: Position::new(line, 0),
                end: Position::new(line, 10),
            },
            severity: Some(DiagnosticSeverity::WARNING),
            code: Some(NumberOrString::String(code.to_owned())),
            source: Some("fastapi-lsp".to_owned()),
            message: format!("test: {code}"),
            ..Default::default()
        }
    }

    #[test]
    fn apply_noqa_bare_suppresses_all_on_line() {
        let source = "x = 1\ny = 2  # noqa\nz = 3";
        let diags = vec![
            make_diag_on_line(0, "route/duplicate"),
            make_diag_on_line(1, "route/duplicate"),
            make_diag_on_line(1, "di/cycle"),
        ];
        let result = apply_noqa(diags, source);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].range.start.line, 0);
    }

    #[test]
    fn apply_noqa_code_suppresses_only_matching_code() {
        let source = "x = 1  # noqa: route/duplicate";
        let diags = vec![
            make_diag_on_line(0, "route/duplicate"),
            make_diag_on_line(0, "di/cycle"),
        ];
        let result = apply_noqa(diags, source);
        assert_eq!(result.len(), 1);
        assert_eq!(
            result[0].code,
            Some(NumberOrString::String("di/cycle".to_owned()))
        );
    }

    #[test]
    fn apply_noqa_multi_code_suppresses_listed_codes() {
        let source = "x = 1  # noqa: route/duplicate, di/cycle";
        let diags = vec![
            make_diag_on_line(0, "route/duplicate"),
            make_diag_on_line(0, "di/cycle"),
            make_diag_on_line(0, "url/unknown-name"),
        ];
        let result = apply_noqa(diags, source);
        assert_eq!(result.len(), 1);
        assert_eq!(
            result[0].code,
            Some(NumberOrString::String("url/unknown-name".to_owned()))
        );
    }

    #[test]
    fn apply_noqa_no_noqa_returns_all() {
        let source = "x = 1\ny = 2";
        let diags = vec![
            make_diag_on_line(0, "route/duplicate"),
            make_diag_on_line(1, "di/cycle"),
        ];
        let result = apply_noqa(diags, source);
        assert_eq!(result.len(), 2);
    }

    #[test]
    fn apply_noqa_wrong_line_not_suppressed() {
        let source = "x = 1\ny = 2  # noqa";
        let diags = vec![make_diag_on_line(0, "route/duplicate")];
        let result = apply_noqa(diags, source);
        assert_eq!(result.len(), 1);
    }

    #[test]
    fn apply_noqa_edge_cases() {
        let source = "a  #noqa\n\
                      b  # noqa: route/duplicate di/cycle\n\
                      c  # noqa: route/duplicate - legacy\n\
                      d = \"# noqa\"\n\
                      e = \"\"\"\n# noqa\n\"\"\"\n\
                      f  # noqa: other/code\n\
                      g  # type: ignore  # noqa: di/cycle\n\
                      h  # noqa-ish\n";
        let diags = [
            (0, "route/duplicate"),
            (1, "di/cycle"),
            (2, "route/duplicate"),
            (3, "route/duplicate"),
            (5, "route/duplicate"),
            (7, "route/duplicate"),
            (8, "di/cycle"),
            (9, "route/duplicate"),
        ];
        let kept: Vec<u32> = apply_noqa(
            diags
                .iter()
                .map(|(l, c)| make_diag_on_line(*l, c))
                .collect(),
            source,
        )
        .iter()
        .map(|d| d.range.start.line)
        .collect();
        assert_eq!(kept, [3, 5, 7, 9]);
    }
}
