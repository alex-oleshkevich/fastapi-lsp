use tower_lsp_server::ls_types::{
    GotoDefinitionResponse, Location as LspLocation, Position, Range, Uri,
};

use crate::state::WorkspaceState;
use crate::util::position_in_range;

pub fn goto(state: &WorkspaceState, uri: &Uri, pos: Position) -> Option<GotoDefinitionResponse> {
    let edge = edge_at(state, uri, pos)?;
    let mut locations = resolve_edge(state, edge);
    match locations.len() {
        0 => None,
        1 => locations.pop().map(GotoDefinitionResponse::Scalar),
        _ => Some(GotoDefinitionResponse::Array(locations)),
    }
}

pub fn references(
    state: &WorkspaceState,
    uri: &Uri,
    pos: Position,
    include_declaration: bool,
) -> Vec<LspLocation> {
    let facts = match state.file_facts.get(uri) {
        Some(f) => f,
        None => return vec![],
    };
    let linked = state.linked.load();
    let mut locs: Vec<LspLocation> = vec![];

    // References on a handler: url_for call sites + client call sites (REQ-NAV-02).
    // Not early-returning so a function that is both a handler and a dep target reports both.
    if let Some(route) = linked
        .route_index
        .values()
        .flat_map(|r| r.iter())
        .find(|r| {
            &r.handler.uri == uri
                && position_in_range(pos, r.handler.range.start, r.handler.range.end)
        })
    {
        if include_declaration {
            locs.push(LspLocation {
                uri: uri.clone(),
                range: route.handler.range,
            });
        }
        let name = route.name.clone();
        let route_id = route.id.clone();

        collect_route_name_refs(state, &name, &route_id, &linked, &mut locs);
    }

    // References on a route `name=` kwarg string — same set as handler references.
    // Cursor on `name="foo"` in a decorator → find all url_for("foo") + template sites + test refs.
    'name_range: {
        for route in &facts.routes {
            if let (Some(name), Some(range)) = (&route.route_name, route.route_name_range) {
                if !position_in_range(pos, range.start, range.end) {
                    continue;
                }
                // Find the route_id by matching handler URI + handler name in linked index.
                let route_id = linked
                    .route_index
                    .values()
                    .flat_map(|rs| rs.iter())
                    .find(|r| r.handler.uri == *uri && r.name == *name)
                    .map(|r| r.id.clone());

                if let Some(rid) = route_id {
                    collect_route_name_refs(state, name, &rid, &linked, &mut locs);
                } else {
                    // Route not yet linked — still collect url_for + template sites by name.
                    collect_url_for_refs_by_name(state, name, &mut locs);
                }
                break 'name_range;
            }
        }
    }

    // References on a dependency def: Depends call sites + override sites (REQ-DI-05).
    // Checked independently — not else-if — in case the cursor is on a function that is both
    // a route handler and used as a Depends target.
    if let Some(dep) = facts
        .dep_defs
        .iter()
        .find(|d| position_in_range(pos, d.node_id.range.start, d.node_id.range.end))
    {
        if include_declaration {
            locs.push(LspLocation {
                uri: uri.clone(),
                range: dep.node_id.range,
            });
        }
        let dep_name = dep.name.clone();
        let dep_node_id = dep.node_id.clone();
        for fe in state.file_facts.iter() {
            let fv = fe.value();
            for dep_ref in &fv.dep_refs {
                if dep_ref.name == dep_name {
                    locs.push(LspLocation {
                        uri: fv.uri.clone(),
                        range: dep_ref.range,
                    });
                }
            }
        }
        // Also find usages via type aliases (`Alias = Annotated[T, Depends(this_dep)]`).
        // Those have no dep_ref — the alias handler params are in plain_typed_params instead.
        let alias_names: std::collections::HashSet<String> = state
            .file_facts
            .iter()
            .flat_map(|e| {
                e.value()
                    .dep_type_aliases
                    .iter()
                    .filter(|(_, fn_name)| fn_name.as_str() == dep_name)
                    .map(|(alias, _)| alias.clone())
                    .collect::<Vec<_>>()
            })
            .collect();
        if !alias_names.is_empty() {
            for fe in state.file_facts.iter() {
                let fv = fe.value();
                for param in &fv.plain_typed_params {
                    if alias_names.contains(&param.type_name) {
                        locs.push(LspLocation {
                            uri: fv.uri.clone(),
                            range: param.annotation_range,
                        });
                    }
                }
            }
        }
        // Include override sites from the dep graph (REQ-DI-05)
        if let Some(sites) = linked.dep_graph.override_sites.get(&dep_node_id) {
            for site in sites {
                locs.push(LspLocation {
                    uri: site.uri.clone(),
                    range: site.range,
                });
            }
        }
    }

    locs
}

// ── Shared reference collectors ───────────────────────────────────────────────

/// Collect all url_for/url_path_for call sites (Python files + Jinja templates) with the
/// given route name, plus test-client call sites, into `locs`.
fn collect_route_name_refs(
    state: &WorkspaceState,
    name: &str,
    route_id: &crate::state::RouteId,
    linked: &crate::state::Linked,
    locs: &mut Vec<LspLocation>,
) {
    collect_url_for_refs_by_name(state, name, locs);

    if let Some(sites) = linked.test_refs.get(route_id) {
        for site in sites {
            locs.push(LspLocation {
                uri: site.location.uri.clone(),
                range: site.location.range,
            });
        }
    }
}

/// Collect Python + template url_for call sites whose route name matches `name`.
fn collect_url_for_refs_by_name(state: &WorkspaceState, name: &str, locs: &mut Vec<LspLocation>) {
    for fe in state.file_facts.iter() {
        let fv = fe.value();
        for site in &fv.url_for_sites {
            if site.name == name {
                locs.push(LspLocation {
                    uri: fv.uri.clone(),
                    range: site.range,
                });
            }
        }
    }
    for te in state.template_facts.iter() {
        let tv = te.value();
        let tpl_uri = te.key().clone();
        for site in tv.iter() {
            if site.name == name {
                locs.push(LspLocation {
                    uri: tpl_uri.clone(),
                    range: Range {
                        start: site.string_range.start,
                        end: site.string_range.end,
                    },
                });
            }
        }
    }
}

// ── Edge dispatch ─────────────────────────────────────────────────────────────

enum Edge {
    UrlForName(String),
    /// `include_router` / `mount` target expression, seen in the given file.
    IncludeTarget(Uri, String),
    /// `Depends(name)` reference (bare or dotted), seen in the given file.
    DependsName(Uri, String),
    EnvKey(String),
    /// Cursor is on a client-call path string; navigate to the matched handler(s).
    ClientPath(Uri, Range),
    /// Cursor is on a template name string; navigate to the template file (REQ-NAV-01).
    TemplateName(String),
    /// Cursor is on an OAuth2 tokenUrl/authorizationUrl string; navigate to the handler (REQ-NAV-04).
    SecurityTokenUrl(String),
}

fn edge_at(state: &WorkspaceState, uri: &Uri, pos: Position) -> Option<Edge> {
    // Template url_for sites (Jinja2 .html files — REQ-TPL-06).
    // Template files are not in file_facts; they live in state.template_facts.
    if let Some(tpl_sites) = state.template_facts.get(uri) {
        for site in tpl_sites.iter() {
            if position_in_range(pos, site.string_range.start, site.string_range.end) {
                return Some(Edge::UrlForName(site.name.clone()));
            }
        }
    }

    let facts = state.file_facts.get(uri)?;

    // url_for call sites
    for site in &facts.url_for_sites {
        if position_in_range(pos, site.range.start, site.range.end) {
            return Some(Edge::UrlForName(site.name.clone()));
        }
    }

    // Route `name=` kwarg string in a route decorator — navigate to the named handler.
    for route in &facts.routes {
        if let (Some(name), Some(range)) = (&route.route_name, route.route_name_range)
            && position_in_range(pos, range.start, range.end)
        {
            return Some(Edge::UrlForName(name.clone()));
        }
    }

    // include_router targets
    for inc in &facts.includes {
        if position_in_range(pos, inc.range.start, inc.range.end) {
            return Some(Edge::IncludeTarget(uri.clone(), inc.target.clone()));
        }
    }

    // Depends references
    for dep_ref in &facts.dep_refs {
        if position_in_range(pos, dep_ref.range.start, dep_ref.range.end) {
            return Some(Edge::DependsName(uri.clone(), dep_ref.name.clone()));
        }
    }

    // Env lookup sites
    for site in &facts.env_lookups {
        if position_in_range(pos, site.range.start, site.range.end) {
            return Some(Edge::EnvKey(site.key.clone()));
        }
    }

    // Client call path strings (in test files).
    // Hit-test against path_range (the static path portion) — not the whole call expression —
    // so clicking inside f-string interpolations doesn't hijack normal goto-definition.
    for call in &facts.client_calls {
        if position_in_range(pos, call.path_range.start, call.path_range.end) {
            return Some(Edge::ClientPath(uri.clone(), call.range));
        }
    }

    // Template name strings — TemplateResponse / get_template calls (REQ-NAV-01)
    for tpl in &facts.templates {
        if position_in_range(pos, tpl.range.start, tpl.range.end) {
            return Some(Edge::TemplateName(tpl.path.clone()));
        }
    }

    // OAuth2 security scheme tokenUrl / authorizationUrl strings (REQ-NAV-04)
    for site in &facts.security_scheme_sites {
        if position_in_range(pos, site.range.start, site.range.end) {
            return Some(Edge::SecurityTokenUrl(site.path.clone()));
        }
    }

    None
}

fn to_lsp(locs: Vec<crate::state::Location>) -> Vec<LspLocation> {
    locs.into_iter()
        .map(|l| LspLocation {
            uri: l.uri,
            range: l.range,
        })
        .collect()
}

fn resolve_edge(state: &WorkspaceState, edge: Edge) -> Vec<LspLocation> {
    match edge {
        Edge::UrlForName(name) => {
            let linked = state.linked.load();
            linked
                .route_names
                .get(&name)
                .into_iter()
                .flat_map(|ids| ids.iter())
                .filter_map(|id| {
                    linked
                        .route_index
                        .get(id)
                        .and_then(|records| records.first())
                        .map(|r| LspLocation {
                            uri: r.handler.uri.clone(),
                            range: r.handler.range,
                        })
                })
                .collect()
        }

        // Import-bound resolution (not first-by-name): all candidates when still ambiguous.
        Edge::IncludeTarget(from, target) => to_lsp(crate::linking::resolve_include_target(
            state, &from, &target,
        )),

        Edge::DependsName(from, name) => {
            to_lsp(crate::linking::resolve_dep_target(state, &from, &name))
        }

        Edge::EnvKey(key) => {
            let linked = state.linked.load();
            linked
                .env_index
                .get(&key)
                .map(|entry| {
                    entry
                        .locations
                        .iter()
                        .map(|loc| LspLocation {
                            uri: loc.uri.clone(),
                            range: loc.range,
                        })
                        .collect()
                })
                .unwrap_or_default()
        }

        // Navigate from client-call path string to the matched handler(s) (REQ-NAV-01).
        // Uses call_site_index for O(1) lookup; multiple matches return all for picker.
        Edge::ClientPath(call_uri, call_range) => {
            let linked = state.linked.load();
            let mut locs: Vec<LspLocation> = vec![];
            let mut seen: std::collections::HashSet<(Uri, Range)> =
                std::collections::HashSet::new();
            if let Some(route_ids) = linked.call_site_index.get(&(call_uri, call_range)) {
                for route_id in route_ids {
                    if let Some(records) = linked.route_index.get(route_id) {
                        for record in records {
                            let key = (record.handler.uri.clone(), record.handler.range);
                            if seen.insert(key) {
                                locs.push(LspLocation {
                                    uri: record.handler.uri.clone(),
                                    range: record.handler.range,
                                });
                            }
                        }
                    }
                }
            }
            locs
        }

        Edge::TemplateName(path) => {
            let linked = state.linked.load();
            if let Some(tpl_uri) = linked.template_index.get(&path) {
                // Navigate to the top of the template file (line 0, col 0).
                let loc = LspLocation {
                    uri: tpl_uri.clone(),
                    range: Range::default(),
                };
                vec![loc]
            } else {
                vec![]
            }
        }

        // REQ-NAV-04: tokenUrl/authorizationUrl → matched route handler(s).
        Edge::SecurityTokenUrl(path) => {
            let linked = state.linked.load();
            let mut seen: std::collections::HashSet<(Uri, Range)> =
                std::collections::HashSet::new();
            linked
                .route_index
                .values()
                .flat_map(|records| records.iter())
                .filter(|r| {
                    matches!(&r.resolved_path, crate::state::ResolvedPath::Resolved(p) if p == &path)
                })
                .filter_map(|r| {
                    let key = (r.handler.uri.clone(), r.handler.range);
                    if seen.insert(key) {
                        Some(LspLocation {
                            uri: r.handler.uri.clone(),
                            range: r.handler.range,
                        })
                    } else {
                        None
                    }
                })
                .collect()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tower_lsp_server::ls_types::{Position, Range};

    use crate::config::ResolvedConfig;
    use crate::state::{DepDef, DepRef, FileFacts, Linked, Location as StateLocation, NodeId};

    #[test]
    fn goto_client_call_navigates_to_handler() {
        use crate::state::{
            ClientCall, ClientCallSite, FileFacts, Linked, Location as StateLocation, Method,
            ResolvedPath, RouteId, RouteRecord,
        };

        let uri_test: Uri = "file:///tests/test_routes.py".parse().unwrap();
        let uri_app: Uri = "file:///app.py".parse().unwrap();

        let call_range = Range {
            start: Position::new(5, 18),
            end: Position::new(5, 30),
        };
        let handler_range = Range {
            start: Position::new(10, 4),
            end: Position::new(10, 14),
        };

        let mut facts = FileFacts::new(uri_test.clone());
        let path_range = Range {
            start: Position::new(5, 19),
            end: Position::new(5, 29),
        };
        facts.client_calls.push(ClientCall {
            fixture_name: "client".to_owned(),
            method: Method::Get,
            path: "/items".to_owned(),
            is_prefix: false,
            path_depth: None,
            fstring_segments: None,
            range: call_range,
            path_range,
        });

        let state = crate::state::WorkspaceState::new(ResolvedConfig::default_for_root(
            std::path::PathBuf::from("/tmp"),
        ));
        state.file_facts.insert(uri_test.clone(), facts);

        let route_id = RouteId("app.list_items".to_owned());
        let site = ClientCallSite {
            method: Method::Get,
            path: "/items".to_owned(),
            location: StateLocation {
                uri: uri_test.clone(),
                range: call_range,
            },
        };

        let mut linked = Linked::default();
        linked.test_refs.insert(route_id.clone(), vec![site]);
        linked
            .call_site_index
            .entry((uri_test.clone(), call_range))
            .or_default()
            .push(route_id.clone());
        linked.route_index.insert(
            route_id,
            vec![RouteRecord {
                id: RouteId("app.list_items".to_owned()),
                ordinal: 0,
                name: "list_items".to_owned(),
                method: Method::Get,
                resolved_path: ResolvedPath::Resolved("/items".to_owned()),
                decorator_path: "/items".to_owned(),
                chain: vec![],
                handler: StateLocation {
                    uri: uri_app.clone(),
                    range: handler_range,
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
                block_range: Range::default(),
                operation_id: None,
                operation_id_range: None,
                tags: vec![],
                param_markers: vec![],
                root_app: None,
                handler_has_splat_args: false,
                handler_params_known: false,
            }],
        );
        state.linked.store(Arc::new(linked));

        let result = goto(&state, &uri_test, Position::new(5, 22)).unwrap();
        let locs = match result {
            tower_lsp_server::ls_types::GotoDefinitionResponse::Scalar(l) => vec![l],
            tower_lsp_server::ls_types::GotoDefinitionResponse::Array(ls) => ls,
            _ => vec![],
        };
        assert_eq!(locs.len(), 1);
        assert_eq!(locs[0].uri, uri_app);
        assert_eq!(locs[0].range, handler_range);
    }

    #[test]
    fn clicking_inside_fstring_interpolation_does_not_jump_to_route() {
        // Clicking on `uuid.uuid4` inside `{uuid.uuid4()}` must NOT jump to the router —
        // that position is inside the interpolation, not the static path prefix.
        use crate::state::{
            ClientCall, FileFacts, Linked, Location as StateLocation, Method, ResolvedPath,
            RouteId, RouteRecord,
        };

        let uri_test: Uri = "file:///tests/test_routes.py".parse().unwrap();
        let uri_app: Uri = "file:///app.py".parse().unwrap();

        // Simulate: client.delete(f"/v1/{item_id}")
        // call_range covers the whole expression; path_range covers only the prefix `/v1/`
        let call_range = Range {
            start: Position::new(0, 0),
            end: Position::new(0, 40),
        };
        let handler_range = Range {
            start: Position::new(10, 4),
            end: Position::new(10, 14),
        };
        // path_range covers only the f-string prefix before first interpolation: f"/v1/"
        let path_range = Range {
            start: Position::new(0, 15),
            end: Position::new(0, 20),
        };

        let mut facts = FileFacts::new(uri_test.clone());
        facts.client_calls.push(ClientCall {
            fixture_name: "client".to_owned(),
            method: Method::Delete,
            path: "/v1/".to_owned(),
            is_prefix: true,
            path_depth: Some(3),
            fstring_segments: None,
            range: call_range,
            path_range,
        });

        let state = crate::state::WorkspaceState::new(
            crate::config::ResolvedConfig::default_for_root(std::path::PathBuf::from("/tmp")),
        );
        state.file_facts.insert(uri_test.clone(), facts);

        let route_id = RouteId("app.delete_item".to_owned());
        let mut linked = Linked::default();
        linked
            .call_site_index
            .entry((uri_test.clone(), call_range))
            .or_default()
            .push(route_id.clone());
        linked.route_index.insert(
            route_id,
            vec![RouteRecord {
                id: RouteId("app.delete_item".to_owned()),
                ordinal: 0,
                name: "delete_item".to_owned(),
                method: Method::Delete,
                resolved_path: ResolvedPath::Resolved("/v1/{item_id}".to_owned()),
                decorator_path: "/v1/{item_id}".to_owned(),
                chain: vec![],
                handler: StateLocation {
                    uri: uri_app.clone(),
                    range: handler_range,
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
                block_range: Range::default(),
                operation_id: None,
                operation_id_range: None,
                tags: vec![],
                param_markers: vec![],
                root_app: None,
                handler_has_splat_args: false,
                handler_params_known: false,
            }],
        );
        state.linked.store(Arc::new(linked));

        // Click at col 30 — inside `{item_id}` interpolation, OUTSIDE the path_range (cols 15-20)
        let result = goto(&state, &uri_test, Position::new(0, 30));
        // Must return None (no goto target) — interpolation clicks fall through to normal goto
        assert!(
            result.is_none(),
            "clicking inside f-string interpolation must not jump to route handler"
        );
    }

    #[test]
    fn references_on_route_handler_includes_client_call_sites() {
        use crate::state::{
            ClientCallSite, FileFacts, Linked, Location as StateLocation, Method, ResolvedPath,
            RouteId, RouteRecord,
        };

        let uri_app: Uri = "file:///app.py".parse().unwrap();
        let uri_test: Uri = "file:///tests/test_routes.py".parse().unwrap();

        let handler_range = Range {
            start: Position::new(3, 4),
            end: Position::new(3, 14),
        };
        let call_range = Range {
            start: Position::new(8, 18),
            end: Position::new(8, 26),
        };

        let facts_app = FileFacts::new(uri_app.clone());
        let state = crate::state::WorkspaceState::new(ResolvedConfig::default_for_root(
            std::path::PathBuf::from("/tmp"),
        ));
        state.file_facts.insert(uri_app.clone(), facts_app);

        let route_id = RouteId("app.get_user".to_owned());
        let site = ClientCallSite {
            method: Method::Get,
            path: "/users/1".to_owned(),
            location: StateLocation {
                uri: uri_test.clone(),
                range: call_range,
            },
        };

        let mut linked = Linked::default();
        linked.test_refs.insert(route_id.clone(), vec![site]);
        linked.route_index.insert(
            route_id,
            vec![RouteRecord {
                id: RouteId("app.get_user".to_owned()),
                ordinal: 0,
                name: "get_user".to_owned(),
                method: Method::Get,
                resolved_path: ResolvedPath::Resolved("/users/{id}".to_owned()),
                decorator_path: "/users/{id}".to_owned(),
                chain: vec![],
                handler: StateLocation {
                    uri: uri_app.clone(),
                    range: handler_range,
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
                block_range: Range::default(),
                operation_id: None,
                operation_id_range: None,
                tags: vec![],
                param_markers: vec![],
                root_app: None,
                handler_has_splat_args: false,
                handler_params_known: false,
            }],
        );
        state.linked.store(Arc::new(linked));

        let locs = references(&state, &uri_app, Position::new(3, 8), false);
        assert_eq!(locs.len(), 1, "expected the client call site");
        assert_eq!(locs[0].uri, uri_test);
        assert_eq!(locs[0].range, call_range);
    }

    #[test]
    fn references_include_declaration_adds_handler_location() {
        use crate::state::{
            FileFacts, Linked, Location as StateLocation, Method, ResolvedPath, RouteId,
            RouteRecord,
        };

        let uri_app: Uri = "file:///app.py".parse().unwrap();
        let handler_range = Range {
            start: Position::new(2, 4),
            end: Position::new(2, 12),
        };

        let facts_app = FileFacts::new(uri_app.clone());
        let state = crate::state::WorkspaceState::new(ResolvedConfig::default_for_root(
            std::path::PathBuf::from("/tmp"),
        ));
        state.file_facts.insert(uri_app.clone(), facts_app);

        let route_id = RouteId("app.ping:GET".to_owned());
        let mut linked = Linked::default();
        linked.route_index.insert(
            route_id,
            vec![RouteRecord {
                id: RouteId("app.ping:GET".to_owned()),
                ordinal: 0,
                name: "ping".to_owned(),
                method: Method::Get,
                resolved_path: ResolvedPath::Resolved("/ping".to_owned()),
                decorator_path: "/ping".to_owned(),
                chain: vec![],
                handler: StateLocation {
                    uri: uri_app.clone(),
                    range: handler_range,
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
                block_range: Range::default(),
                operation_id: None,
                operation_id_range: None,
                tags: vec![],
                param_markers: vec![],
                root_app: None,
                handler_has_splat_args: false,
                handler_params_known: false,
            }],
        );
        state.linked.store(Arc::new(linked));

        // include_declaration=false → no handler range
        let locs = references(&state, &uri_app, Position::new(2, 6), false);
        assert!(
            !locs.iter().any(|l| l.range == handler_range),
            "declaration should not appear when include_declaration=false"
        );

        // include_declaration=true → handler range appears
        let locs_with = references(&state, &uri_app, Position::new(2, 6), true);
        assert!(
            locs_with
                .iter()
                .any(|l| l.range == handler_range && l.uri == uri_app),
            "declaration should appear when include_declaration=true"
        );
    }

    #[test]
    fn references_on_dep_def_returns_dep_refs_and_override_sites() {
        let uri_app: Uri = "file:///app.py".parse().unwrap();
        let uri_test: Uri = "file:///tests/conftest.py".parse().unwrap();

        let def_range = Range {
            start: Position::new(1, 4),
            end: Position::new(1, 10),
        };
        let dep_ref_range = Range {
            start: Position::new(5, 20),
            end: Position::new(5, 26),
        };
        let override_range = Range {
            start: Position::new(10, 32),
            end: Position::new(10, 38),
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
        facts_app.dep_refs.push(DepRef {
            name: "get_db".to_owned(),
            range: dep_ref_range,
            is_called: false,
            callee_range: None,
            containing_func: Some("my_route".to_owned()),
            caller_node_id: None,
        });

        let state = crate::state::WorkspaceState::new(ResolvedConfig::default_for_root(
            std::path::PathBuf::from("/tmp"),
        ));
        state.file_facts.insert(uri_app.clone(), facts_app);

        let def_node = NodeId {
            uri: uri_app.clone(),
            range: def_range,
        };
        let mut linked = Linked::default();
        linked.dep_graph.override_sites.insert(
            def_node,
            vec![StateLocation {
                uri: uri_test.clone(),
                range: override_range,
            }],
        );
        state.linked.store(Arc::new(linked));

        let locs = references(&state, &uri_app, Position::new(1, 6), false);

        assert_eq!(locs.len(), 2, "expected dep_ref + override site");
        let ranges: Vec<Range> = locs.iter().map(|l| l.range).collect();
        assert!(ranges.contains(&dep_ref_range), "missing dep_ref location");
        assert!(
            ranges.contains(&override_range),
            "missing override site location"
        );
        let override_loc = locs.iter().find(|l| l.range == override_range).unwrap();
        assert_eq!(override_loc.uri, uri_test);
    }

    #[test]
    fn references_on_dep_def_includes_type_alias_usages() {
        // `CurrentPrivateContract = Annotated[T, Depends(_fetch_private_contract)]`
        // handler param `contract: CurrentPrivateContract` is a plain_typed_param, not a dep_ref.
        // references() must still include the param annotation range.
        let uri_deps: Uri = "file:///app/deps.py".parse().unwrap();
        let uri_handler: Uri = "file:///app/routes.py".parse().unwrap();

        let def_range = Range {
            start: Position::new(3, 4),
            end: Position::new(3, 28),
        };
        let alias_param_range = Range {
            start: Position::new(10, 15),
            end: Position::new(10, 37),
        };

        let mut dep_facts = FileFacts::new(uri_deps.clone());
        dep_facts.dep_defs.push(DepDef {
            is_class: false,
            name: "_fetch_private_contract".to_owned(),
            node_id: NodeId {
                uri: uri_deps.clone(),
                range: def_range,
            },
            has_yield: false,
            param_names: vec![],
        });
        dep_facts.dep_type_aliases.insert(
            "CurrentPrivateContract".to_owned(),
            "_fetch_private_contract".to_owned(),
        );

        let mut handler_facts = FileFacts::new(uri_handler.clone());
        handler_facts
            .plain_typed_params
            .push(crate::state::PlainTypedParam {
                containing_func: "get_contract".to_owned(),
                param_name: "contract".to_owned(),
                type_name: "CurrentPrivateContract".to_owned(),
                annotation_range: alias_param_range,
            });

        let state = crate::state::WorkspaceState::new(ResolvedConfig::default_for_root(
            std::path::PathBuf::from("/tmp"),
        ));
        state.file_facts.insert(uri_deps.clone(), dep_facts);
        state.file_facts.insert(uri_handler.clone(), handler_facts);
        state.linked.store(Arc::new(Linked::default()));

        let locs = references(&state, &uri_deps, Position::new(3, 10), false);
        assert!(
            locs.iter()
                .any(|l| l.range == alias_param_range && l.uri == uri_handler),
            "alias usage in plain_typed_param must appear in references; got: {locs:?}"
        );
    }

    // ── Import-bound include / Depends navigation (H16) ───────────────────────

    fn named_range(row: u32) -> Range {
        Range::new(Position::new(row, 0), Position::new(row, 6))
    }

    fn router_decl(name: &str, row: u32) -> crate::state::RouterDecl {
        crate::state::RouterDecl {
            name: name.to_owned(),
            range: named_range(row),
            ..Default::default()
        }
    }

    #[test]
    fn goto_dotted_include_target_binds_through_import() {
        let main: Uri = "file:///app/main.py".parse().unwrap();
        let alpha: Uri = "file:///app/pkg/alpha.py".parse().unwrap();
        let gamma: Uri = "file:///app/pkg/gamma.py".parse().unwrap();
        let state = crate::state::WorkspaceState::new(ResolvedConfig::default_for_root(
            std::path::PathBuf::from("/app"),
        ));
        let mut a = FileFacts::new(alpha.clone());
        a.routers.push(router_decl("router", 3));
        let mut g = FileFacts::new(gamma.clone());
        g.routers.push(router_decl("router", 7));
        let mut m = FileFacts::new(main.clone());
        m.imported_from.insert("gamma".to_owned(), "pkg".to_owned());
        m.includes.push(crate::state::IncludeCall {
            target: "gamma.router".to_owned(),
            app_name: "app".to_owned(),
            range: Range::new(Position::new(10, 0), Position::new(10, 40)),
            ..Default::default()
        });
        state.file_facts.insert(alpha, a);
        state.file_facts.insert(gamma.clone(), g);
        state.file_facts.insert(main.clone(), m);

        let Some(GotoDefinitionResponse::Scalar(loc)) = goto(&state, &main, Position::new(10, 5))
        else {
            panic!("expected a single location")
        };
        assert_eq!(loc.uri, gamma);
        assert_eq!(loc.range, named_range(7));
    }

    #[test]
    fn goto_depends_dotted_name_binds_through_import() {
        let main: Uri = "file:///app/main.py".parse().unwrap();
        let deps: Uri = "file:///app/deps.py".parse().unwrap();
        let other: Uri = "file:///app/other.py".parse().unwrap();
        let state = crate::state::WorkspaceState::new(ResolvedConfig::default_for_root(
            std::path::PathBuf::from("/app"),
        ));
        let def = |uri: &Uri, row: u32| DepDef {
            is_class: false,
            name: "get_db".to_owned(),
            node_id: NodeId {
                uri: uri.clone(),
                range: named_range(row),
            },
            has_yield: false,
            param_names: vec![],
        };
        let mut d = FileFacts::new(deps.clone());
        d.dep_defs.push(def(&deps, 2));
        let mut o = FileFacts::new(other.clone());
        o.dep_defs.push(def(&other, 9));
        let mut m = FileFacts::new(main.clone());
        m.imported_from.insert("deps".to_owned(), "app".to_owned());
        m.dep_refs.push(DepRef {
            name: "deps.get_db".to_owned(),
            range: Range::new(Position::new(4, 10), Position::new(4, 30)),
            is_called: false,
            callee_range: None,
            containing_func: None,
            caller_node_id: None,
        });
        state.file_facts.insert(deps.clone(), d);
        state.file_facts.insert(other, o);
        state.file_facts.insert(main.clone(), m);

        let Some(GotoDefinitionResponse::Scalar(loc)) = goto(&state, &main, Position::new(4, 12))
        else {
            panic!("expected a single location")
        };
        assert_eq!(loc.uri, deps);
    }
}
