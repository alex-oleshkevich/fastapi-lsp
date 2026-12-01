use std::collections::HashMap;

use tower_lsp_server::ls_types::{
    InlayHint, InlayHintKind, InlayHintLabel, InlayHintLabelPart, InlayHintTooltip, Location,
    MarkupContent, MarkupKind, Position, Range, Uri,
};

use crate::state::{ResolvedPath, RouteRecord, WorkspaceState};

// (start_line, start_char, end_line, end_char) — Range isn't Hash
type RangeKey = (u32, u32, u32, u32);

struct Group<'a> {
    position: Position,
    handler: Range,
    records: Vec<&'a RouteRecord>,
}

pub fn inlay_hints(state: &WorkspaceState, uri: &Uri, range: Range) -> Vec<InlayHint> {
    let linked = state.linked.load();

    // group by (decorator_path, handler_range_key, anchor_key) → records mounted at that decorator
    let mut groups: HashMap<(String, RangeKey, (u32, u32)), Group<'_>> = HashMap::new();

    for records in linked.route_index.values() {
        for r in records {
            if &r.handler.uri != uri {
                continue;
            }
            if !matches!(&r.resolved_path, ResolvedPath::Resolved(p) if p != &r.decorator_path) {
                continue; // only hint when a prefix was applied
            }
            let Some(position) = anchor(state, uri, r) else {
                continue;
            };
            if position.line < range.start.line || position.line > range.end.line {
                continue;
            }
            let key = (
                r.decorator_path.clone(),
                range_key(r.handler.range),
                (position.line, position.character),
            );
            groups
                .entry(key)
                .or_insert_with(|| Group {
                    position,
                    handler: r.handler.range,
                    records: vec![],
                })
                .records
                .push(r);
        }
    }

    let mut hints: Vec<InlayHint> = groups
        .into_values()
        .map(|mut g| {
            g.records
                .sort_by(|a, b| a.id.cmp(&b.id).then(a.ordinal.cmp(&b.ordinal)));
            let paths: Vec<&str> = g
                .records
                .iter()
                .filter_map(|r| match &r.resolved_path {
                    ResolvedPath::Resolved(p) => Some(p.as_str()),
                    ResolvedPath::Unresolved => None,
                })
                .collect();
            let label = if paths.len() == 1 {
                format!("→ {}", paths[0])
            } else {
                format!("→ {} mounts (hover for paths)", paths.len())
            };
            InlayHint {
                position: g.position,
                label: InlayHintLabel::LabelParts(vec![InlayHintLabelPart {
                    value: label,
                    tooltip: None,
                    location: Some(Location {
                        uri: uri.clone(),
                        range: g.handler,
                    }),
                    command: None,
                }]),
                kind: Some(InlayHintKind::TYPE),
                text_edits: None,
                tooltip: Some(InlayHintTooltip::MarkupContent(MarkupContent {
                    kind: MarkupKind::Markdown,
                    value: tooltip(&g.records),
                })),
                padding_left: Some(true),
                padding_right: None,
                data: None,
            }
        })
        .collect();
    hints.sort_by_key(|h| (h.position.line, h.position.character));
    hints
}

/// End of the decorator's path literal; the end of the first decorator line when the path is not
/// a literal. `None` when neither is known.
fn anchor(state: &WorkspaceState, uri: &Uri, r: &RouteRecord) -> Option<Position> {
    if let Some(pr) = r.path_range {
        return Some(pr.end);
    }
    let line = r.block_range.start.line;
    let src = state.file_sources.get(uri)?;
    let text = src.lines().nth(line as usize)?;
    let enc = state.get_encoding();
    let bytes = src.as_bytes();
    let offset = crate::offset::position_to_offset(bytes, Position::new(line, 0), enc)
        + text.trim_end_matches('\r').len();
    Some(crate::offset::offset_to_position(bytes, offset, enc))
}

fn tooltip(records: &[&RouteRecord]) -> String {
    let mut blocks: Vec<String> = vec![];
    for r in records {
        let mut lines = vec![];
        if let ResolvedPath::Resolved(p) = &r.resolved_path {
            lines.push(format!("**{}** `{p}`", r.method));
        }
        if let Some(chain) = super::hover::chain_line(r) {
            lines.push(format!("- chain: {chain}"));
        }
        if !r.dependencies.is_empty() {
            lines.push(format!("- dependencies: {}", r.dependencies.join(", ")));
        }
        blocks.push(lines.join("\n"));
    }
    blocks.join("\n\n")
}

fn range_key(r: Range) -> RangeKey {
    (r.start.line, r.start.character, r.end.line, r.end.character)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::config::ResolvedConfig;
    use crate::state::{ChainLink, Linked, Location as StateLocation, RouteId};

    fn record(id: &str, uri: &Uri, resolved: &str, path_range: Option<Range>) -> RouteRecord {
        RouteRecord {
            id: RouteId(id.to_owned()),
            name: "h".to_owned(),
            resolved_path: ResolvedPath::Resolved(resolved.to_owned()),
            decorator_path: "/x".to_owned(),
            handler: StateLocation {
                uri: uri.clone(),
                range: Range::new(Position::new(2, 0), Position::new(7, 18)),
            },
            path_range,
            block_range: Range::new(Position::new(1, 0), Position::new(7, 18)),
            dependencies: vec!["get_db".to_owned()],
            chain: vec![ChainLink {
                prefix: "/api".to_owned(),
                object_name: "router".to_owned(),
            }],
            ..RouteRecord::test_default()
        }
    }

    fn state_with(records: Vec<RouteRecord>) -> Arc<WorkspaceState> {
        let state = WorkspaceState::new(ResolvedConfig::default_for_root("/tmp".into()));
        let mut linked = Linked::default();
        for r in records {
            linked.route_index.entry(r.id.clone()).or_default().push(r);
        }
        state.linked.store(Arc::new(linked));
        state
    }

    fn whole() -> Range {
        Range::new(Position::new(0, 0), Position::new(100, 0))
    }

    #[test]
    fn hint_anchors_after_decorator_path_with_tooltip_and_location() {
        let uri: Uri = "file:///a.py".parse().unwrap();
        let pr = Range::new(Position::new(1, 12), Position::new(1, 16));
        let state = state_with(vec![record("a:h:GET", &uri, "/api/x", Some(pr))]);
        let hints = inlay_hints(&state, &uri, whole());
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].position, Position::new(1, 16));
        let InlayHintLabel::LabelParts(parts) = &hints[0].label else {
            panic!("label parts expected")
        };
        assert_eq!(parts[0].value, "→ /api/x");
        assert_eq!(
            parts[0].location.as_ref().unwrap().range.start,
            Position::new(2, 0)
        );
        let Some(InlayHintTooltip::MarkupContent(t)) = &hints[0].tooltip else {
            panic!("tooltip expected")
        };
        assert!(t.value.contains("router `/api`"), "{}", t.value);
        assert!(t.value.contains("get_db"), "{}", t.value);
    }

    #[test]
    fn hint_falls_back_to_decorator_line_end_without_path_range() {
        let uri: Uri = "file:///a.py".parse().unwrap();
        let state = state_with(vec![record("a:h:GET", &uri, "/api/x", None)]);
        state.file_sources.insert(
            uri.clone(),
            "import x\n@router.get(PATH)\ndef h():\n    pass\n".to_owned(),
        );
        let hints = inlay_hints(&state, &uri, whole());
        assert_eq!(hints[0].position, Position::new(1, 17));
    }

    #[test]
    fn multiple_mounts_collapse_into_one_hint() {
        let uri: Uri = "file:///a.py".parse().unwrap();
        let pr = Range::new(Position::new(1, 12), Position::new(1, 16));
        let state = state_with(vec![
            record("a:h:GET", &uri, "/v1/x", Some(pr)),
            record("a:h:GET", &uri, "/v2/x", Some(pr)),
        ]);
        let hints = inlay_hints(&state, &uri, whole());
        assert_eq!(hints.len(), 1);
        let InlayHintLabel::LabelParts(parts) = &hints[0].label else {
            panic!()
        };
        assert!(parts[0].value.contains("2 mounts"));
    }
}
