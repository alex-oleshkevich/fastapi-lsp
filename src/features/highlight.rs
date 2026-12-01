use tower_lsp_server::ls_types::{
    DocumentHighlight, DocumentHighlightKind, Location as LspLocation, Position, Uri,
};

use super::linked_editing::{contains_incl, param_group_at, source, string_content_range};
use super::rename::{DepIndex, dep_name_range, route_name_at};
use crate::offset::Encoding;
use crate::state::WorkspaceState;

/// Highlights for FastAPI links within one file: route name literal <-> `url_for` sites,
/// decorator path parameter <-> handler parameter.
pub fn document_highlights(
    state: &WorkspaceState,
    uri: &Uri,
    pos: Position,
    enc: Encoding,
) -> Option<Vec<DocumentHighlight>> {
    let src = source(state, uri).unwrap_or_default();

    if let Some((name, _)) = route_name_at(state, uri, &src, pos, enc) {
        let mut out = vec![];
        if let Some(sites) = state.template_facts.get(uri) {
            out.extend(
                sites
                    .iter()
                    .filter(|s| s.name == name)
                    .map(|s| highlight(s.string_range, DocumentHighlightKind::READ)),
            );
        }
        if let Some(facts) = state.file_facts.get(uri) {
            for route in facts
                .routes
                .iter()
                .filter(|r| r.route_name.as_ref() == Some(&name))
            {
                if let Some(range) = route.route_name_range
                    && let Some(content) = string_content_range(&src, range, enc)
                {
                    out.push(highlight(content, DocumentHighlightKind::WRITE));
                }
            }
            out.extend(
                facts
                    .url_for_sites
                    .iter()
                    .filter(|s| s.name == name)
                    .filter_map(|s| s.name_range)
                    .map(|r| highlight(r, DocumentHighlightKind::READ)),
            );
        }
        return (!out.is_empty()).then_some(out);
    }

    let group = param_group_at(state, uri, &src, pos, enc)?;
    let mut out: Vec<DocumentHighlight> = group
        .path_sites
        .into_iter()
        .map(|r| highlight(r, DocumentHighlightKind::READ))
        .collect();
    out.push(highlight(group.param, DocumentHighlightKind::WRITE));
    Some(out)
}

/// Dependency function under the cursor (definition or `Depends(...)`) -> the
/// `dependency_overrides[...]` sites that replace it.
pub fn implementations(
    state: &WorkspaceState,
    uri: &Uri,
    pos: Position,
    enc: Encoding,
) -> Option<Vec<LspLocation>> {
    let src = source(state, uri).unwrap_or_default();
    // Resolve under the facts guard, then drop it before scanning the whole workspace.
    let (def_node, ref_name) = {
        let facts = state.file_facts.get(uri)?;
        let def = facts
            .dep_defs
            .iter()
            .find(|d| contains_incl(d.node_id.range, pos))
            .map(|d| d.node_id.clone());
        let ref_name = facts
            .dep_refs
            .iter()
            .find(|r| {
                !r.name.is_empty()
                    && !r.name.contains('.')
                    && contains_incl(r.range, pos)
                    && dep_name_range(&src, r.range, &r.name, enc)
                        .is_some_and(|nr| contains_incl(nr, pos))
            })
            .map(|r| r.name.clone());
        (def, ref_name)
    };
    let node = match (def_node, ref_name) {
        (Some(node), _) => node,
        (None, Some(name)) => DepIndex::from_state(state).resolve(&name, uri)?,
        (None, None) => return None,
    };

    let linked = state.linked.load();
    let sites = linked.dep_graph.override_sites.get(&node)?;
    let locations: Vec<LspLocation> = sites
        .iter()
        .map(|l| LspLocation {
            uri: l.uri.clone(),
            range: l.range,
        })
        .collect();
    (!locations.is_empty()).then_some(locations)
}

fn highlight(
    range: tower_lsp_server::ls_types::Range,
    kind: DocumentHighlightKind,
) -> DocumentHighlight {
    DocumentHighlight {
        range,
        kind: Some(kind),
    }
}

#[cfg(test)]
mod tests {
    use super::super::linked_editing::testing::*;
    use super::*;

    const SRC: &str = "@app.get(\"/items/{item_id}\", name=\"item\")\ndef read(item_id: int):\n    return request.url_for(\"item\", item_id=1)\n";

    #[test]
    fn route_name_highlights_decl_and_url_for() {
        let state = new_state();
        let u = uri("file:///app.py");
        index_python(&state, &u, SRC, Encoding::Utf16);
        let pos = pos_of(SRC, "item\")\ndef", 1);
        let got = document_highlights(&state, &u, pos, Encoding::Utf16).expect("highlights");
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].kind, Some(DocumentHighlightKind::WRITE));
        assert_eq!(got[1].kind, Some(DocumentHighlightKind::READ));
        assert_eq!(got[1].range.start.line, 2);
    }

    #[test]
    fn url_for_literal_highlights_same_set() {
        let state = new_state();
        let u = uri("file:///app.py");
        index_python(&state, &u, SRC, Encoding::Utf16);
        let pos = pos_of(SRC, "url_for(\"item", 10);
        let got = document_highlights(&state, &u, pos, Encoding::Utf16).expect("highlights");
        assert_eq!(got.len(), 2);
    }

    #[test]
    fn template_url_for_highlights_sites_in_that_template() {
        let state = new_state();
        let t = uri("file:///t/a.html");
        state.template_facts.insert(
            t.clone(),
            crate::parsing::templates::scan_url_for_sites(
                b"{{ url_for('x') }} {{ url_for('x') }} {{ url_for('y') }}",
            ),
        );
        let got = document_highlights(&state, &t, Position::new(0, 12), Encoding::Utf16)
            .expect("highlights");
        assert_eq!(got.len(), 2);
    }

    #[test]
    fn path_param_highlights_decorator_and_signature() {
        let state = new_state();
        let u = uri("file:///app.py");
        index_python(&state, &u, SRC, Encoding::Utf16);
        let pos = pos_of(SRC, "item_id: int", 1);
        let got = document_highlights(&state, &u, pos, Encoding::Utf16).expect("highlights");
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].range.start, Position::new(0, 18));
        assert_eq!(got[1].range.start, Position::new(1, 9));
    }

    #[test]
    fn plain_symbol_has_no_highlights() {
        let state = new_state();
        let u = uri("file:///app.py");
        index_python(&state, &u, SRC, Encoding::Utf16);
        let pos = pos_of(SRC, "return", 1);
        assert!(document_highlights(&state, &u, pos, Encoding::Utf16).is_none());
    }

    #[tokio::test]
    async fn implementations_lists_override_sites() {
        let state = new_state();
        let u = uri("file:///app.py");
        let src = "def get_db():\n    pass\n\nx = Depends(get_db)\napp.dependency_overrides[get_db] = fake\n";
        index_python(&state, &u, src, Encoding::Utf16);
        crate::linking::relink(&state).await;

        let on_def =
            implementations(&state, &u, Position::new(0, 5), Encoding::Utf16).expect("overrides");
        assert_eq!(on_def.len(), 1);
        assert_eq!(on_def[0].range.start.line, 4);

        let on_ref = implementations(
            &state,
            &u,
            pos_of(src, "Depends(get_db", 10),
            Encoding::Utf16,
        )
        .expect("overrides");
        assert_eq!(on_ref.len(), 1);

        assert!(implementations(&state, &u, Position::new(1, 6), Encoding::Utf16).is_none());
    }
}
