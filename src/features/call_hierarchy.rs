use std::collections::HashMap;

use tower_lsp_server::ls_types::{
    CallHierarchyIncomingCall, CallHierarchyItem, CallHierarchyOutgoingCall, Position, Range,
    SymbolKind, Uri,
};

use super::linked_editing::contains_incl;
use super::rename::DepIndex;
use crate::offset::Encoding;
use crate::state::{Linked, NodeId, ResolvedPath, WorkspaceState};

/// A route handler as seen by the hierarchy: its decorator-to-body span and a `GET /path` label.
struct Handler {
    block: Range,
    detail: String,
}

fn range_within(inner: Range, outer: Range) -> bool {
    contains_incl(outer, inner.start) && contains_incl(outer, inner.end)
}

struct Ctx {
    linked: std::sync::Arc<Linked>,
    index: DepIndex,
    handlers: HashMap<NodeId, Handler>,
}

impl Ctx {
    fn new(state: &WorkspaceState) -> Self {
        let linked = state.linked.load_full();
        let mut handlers = HashMap::new();
        for record in linked.route_index.values().flatten() {
            // `handler.range` spans the whole `def`; key by the name range used by dep defs.
            let Some(name_range) = state.file_facts.get(&record.handler.uri).and_then(|f| {
                f.dep_defs
                    .iter()
                    .map(|d| d.node_id.range)
                    .find(|r| range_within(*r, record.handler.range))
            }) else {
                continue;
            };
            let node = NodeId {
                uri: record.handler.uri.clone(),
                range: name_range,
            };
            let path = match &record.resolved_path {
                ResolvedPath::Resolved(p) => p.as_str(),
                ResolvedPath::Unresolved => record.decorator_path.as_str(),
            };
            handlers.entry(node).or_insert_with(|| Handler {
                block: record.block_range,
                detail: format!("{} {}", record.method, path),
            });
        }
        Self {
            linked,
            index: DepIndex::from_state(state),
            handlers,
        }
    }
}

pub fn prepare(
    state: &WorkspaceState,
    uri: &Uri,
    pos: Position,
    _enc: Encoding,
) -> Option<Vec<CallHierarchyItem>> {
    let ctx = Ctx::new(state);
    let from_def = {
        let facts = state.file_facts.get(uri)?;
        facts
            .dep_defs
            .iter()
            .find(|d| contains_incl(d.node_id.range, pos))
            .map(|d| d.node_id.clone())
            .or_else(|| {
                facts
                    .dep_refs
                    .iter()
                    .find(|r| !r.name.is_empty() && contains_incl(r.range, pos))
                    .and_then(|r| ctx.index.resolve(&r.name, uri))
            })
    };
    let node = from_def.or_else(|| {
        ctx.handlers
            .keys()
            .find(|n| &n.uri == uri && contains_incl(n.range, pos))
            .cloned()
    })?;
    let graph = &ctx.linked.dep_graph;
    if !ctx.handlers.contains_key(&node)
        && !graph.uses.contains_key(&node)
        && !graph.used_by.contains_key(&node)
    {
        return None;
    }
    make_item(state, &ctx, &node).map(|item| vec![item])
}

pub fn incoming(
    state: &WorkspaceState,
    item: &CallHierarchyItem,
) -> Vec<CallHierarchyIncomingCall> {
    let ctx = Ctx::new(state);
    let callee = NodeId {
        uri: item.uri.clone(),
        range: item.selection_range,
    };
    let Some(callee_name) = def_name(state, &callee) else {
        return vec![];
    };

    ctx.linked
        .dep_graph
        .used_by
        .get(&callee)
        .into_iter()
        .flatten()
        .filter_map(|caller| {
            let from = make_item(state, &ctx, caller)?;
            Some(CallHierarchyIncomingCall {
                from_ranges: or_selection(signature_refs(state, caller, &callee_name), &from),
                from,
            })
        })
        .collect()
}

pub fn outgoing(
    state: &WorkspaceState,
    item: &CallHierarchyItem,
) -> Vec<CallHierarchyOutgoingCall> {
    let ctx = Ctx::new(state);
    let caller = NodeId {
        uri: item.uri.clone(),
        range: item.selection_range,
    };
    ctx.linked
        .dep_graph
        .uses
        .get(&caller)
        .into_iter()
        .flatten()
        .filter_map(|callee| {
            let to = make_item(state, &ctx, callee)?;
            let ranges = signature_refs(state, &caller, &to.name);
            Some(CallHierarchyOutgoingCall {
                from_ranges: or_selection(ranges, item),
                to,
            })
        })
        .collect()
}

/// `fromRanges` must not be empty for the client to navigate; fall back to the item's name.
fn or_selection(ranges: Vec<Range>, item: &CallHierarchyItem) -> Vec<Range> {
    if ranges.is_empty() {
        vec![item.selection_range]
    } else {
        ranges
    }
}

fn def_name(state: &WorkspaceState, node: &NodeId) -> Option<String> {
    let facts = state.file_facts.get(&node.uri)?;
    facts
        .dep_defs
        .iter()
        .find(|d| d.node_id == *node)
        .map(|d| d.name.clone())
        .or_else(|| {
            facts
                .routes
                .iter()
                .find(|r| range_within(node.range, r.handler_range))
                .map(|r| r.handler_name.clone())
        })
}

/// `Depends(callee_name)` ranges written inside `caller`'s own function.
fn signature_refs(state: &WorkspaceState, caller: &NodeId, callee_name: &str) -> Vec<Range> {
    let caller_name = def_name(state, caller);
    let Some(facts) = state.file_facts.get(&caller.uri) else {
        return vec![];
    };
    facts
        .dep_refs
        .iter()
        .filter(|r| r.name == callee_name)
        .filter(|r| match &r.caller_node_id {
            Some(id) => id == caller,
            None => r.containing_func.is_some() && r.containing_func == caller_name,
        })
        .map(|r| r.range)
        .collect()
}

fn make_item(state: &WorkspaceState, ctx: &Ctx, node: &NodeId) -> Option<CallHierarchyItem> {
    let name = def_name(state, node)?;
    let handler = ctx.handlers.get(node);
    Some(CallHierarchyItem {
        name,
        kind: SymbolKind::FUNCTION,
        tags: None,
        detail: handler.map(|h| h.detail.clone()),
        uri: node.uri.clone(),
        range: handler.map_or(node.range, |h| h.block),
        selection_range: node.range,
        data: None,
    })
}

#[cfg(test)]
mod tests {
    use super::super::linked_editing::testing::*;
    use super::*;
    use std::sync::Arc;

    const SRC: &str = "def get_db():\n    return 1\n\ndef get_user(db = Depends(get_db)):\n    return db\n\n@app.get(\"/me\", dependencies=[Depends(get_db)])\ndef me(user = Depends(get_user)):\n    return user\n";

    async fn setup() -> (Arc<WorkspaceState>, Uri) {
        let state = new_state();
        let u = uri("file:///app.py");
        index_python(&state, &u, SRC, Encoding::Utf16);
        crate::linking::relink(&state).await;
        (state, u)
    }

    #[tokio::test]
    async fn prepare_on_dependency_def_and_ref() {
        let (state, u) = setup().await;
        let on_def = prepare(&state, &u, pos_of(SRC, "get_db", 1), Encoding::Utf16).expect("item");
        assert_eq!(on_def[0].name, "get_db");
        assert_eq!(on_def[0].selection_range.start, Position::new(0, 4));

        let on_ref = prepare(
            &state,
            &u,
            pos_of(SRC, "Depends(get_db", 9),
            Encoding::Utf16,
        )
        .expect("item");
        assert_eq!(on_ref[0].name, "get_db");
    }

    #[tokio::test]
    async fn prepare_on_route_handler_has_route_detail() {
        let (state, u) = setup().await;
        let items = prepare(&state, &u, pos_of(SRC, "def me", 5), Encoding::Utf16).expect("item");
        assert_eq!(items[0].name, "me");
        assert_eq!(items[0].detail.as_deref(), Some("GET /me"));
    }

    #[tokio::test]
    async fn prepare_ignores_unrelated_function() {
        let state = new_state();
        let u = uri("file:///app.py");
        index_python(&state, &u, "def helper():\n    pass\n", Encoding::Utf16);
        crate::linking::relink(&state).await;
        assert!(prepare(&state, &u, Position::new(0, 5), Encoding::Utf16).is_none());
    }

    #[tokio::test]
    async fn incoming_lists_dep_callers_and_route_callers() {
        let (state, u) = setup().await;
        let item = prepare(&state, &u, pos_of(SRC, "get_db", 1), Encoding::Utf16)
            .expect("item")
            .remove(0);
        let calls = incoming(&state, &item);
        let mut names: Vec<_> = calls.iter().map(|c| c.from.name.clone()).collect();
        names.sort();
        // get_user via its signature; me via the route decorator `dependencies=[...]`.
        assert_eq!(names, vec!["get_user", "me"]);
        let me = calls.iter().find(|c| c.from.name == "me").expect("me");
        assert_eq!(me.from.detail.as_deref(), Some("GET /me"));
        assert_eq!(me.from_ranges.len(), 1);
        assert_eq!(me.from_ranges[0].start.line, 6);
    }

    #[tokio::test]
    async fn outgoing_of_route_lists_signature_dependencies() {
        let (state, u) = setup().await;
        let item = prepare(&state, &u, pos_of(SRC, "def me", 5), Encoding::Utf16)
            .expect("item")
            .remove(0);
        let calls = outgoing(&state, &item);
        let mut names: Vec<_> = calls.iter().map(|c| c.to.name.clone()).collect();
        names.sort();
        assert_eq!(names, vec!["get_db", "get_user"]);
        let user = calls
            .iter()
            .find(|c| c.to.name == "get_user")
            .expect("get_user");
        assert_eq!(user.from_ranges[0].start.line, 7);
    }

    #[tokio::test]
    async fn outgoing_of_plain_dependency() {
        let (state, u) = setup().await;
        let item = prepare(&state, &u, pos_of(SRC, "def get_user", 5), Encoding::Utf16)
            .expect("item")
            .remove(0);
        let calls = outgoing(&state, &item);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].to.name, "get_db");
        assert_eq!(calls[0].from_ranges[0].start.line, 3);
    }
}
