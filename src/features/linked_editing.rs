use tower_lsp_server::ls_types::{LinkedEditingRanges, Position, Range, Uri};

use crate::offset::{Encoding, offset_to_position, position_to_offset};
use crate::state::{PrefixValue, RouteFact, WorkspaceState};

/// Word pattern clients use to validate edits made to the linked ranges.
const WORD_PATTERN: &str = "[A-Za-z_][A-Za-z0-9_]*";

/// A path parameter linked between route decorator path(s) and the handler signature.
pub(super) struct ParamGroup {
    pub name: String,
    /// `{name}` occurrences (name part only) in every decorator path of the handler.
    pub path_sites: Vec<Range>,
    /// The handler parameter's name range.
    pub param: Range,
    /// Name range of the handler function (the key for body-rename helpers).
    pub handler_range: Range,
    /// The range (a path site or the parameter) the cursor is on.
    pub focus: Range,
}

/// Linked editing: `{item_id}` in the decorator path <-> the same-named handler parameter.
pub fn linked_editing_ranges(
    state: &WorkspaceState,
    uri: &Uri,
    pos: Position,
    enc: Encoding,
) -> Option<LinkedEditingRanges> {
    let src = source(state, uri)?;
    let group = param_group_at(state, uri, &src, pos, enc)?;
    let mut ranges = group.path_sites;
    ranges.push(group.param);
    Some(LinkedEditingRanges {
        ranges,
        word_pattern: Some(WORD_PATTERN.to_owned()),
    })
}

/// Clone of the document text; callers must not hold a `file_sources` guard across work.
pub(super) fn source(state: &WorkspaceState, uri: &Uri) -> Option<String> {
    state.file_sources.get(uri).map(|s| s.clone())
}

/// End-inclusive containment: a cursor right after a word still belongs to it.
pub(super) fn contains_incl(range: Range, pos: Position) -> bool {
    (pos.line > range.start.line
        || (pos.line == range.start.line && pos.character >= range.start.character))
        && (pos.line < range.end.line
            || (pos.line == range.end.line && pos.character <= range.end.character))
}

/// Shrink a string-literal range (quotes and prefix included) to its content.
/// `None` when the text under `range` is not a plain (non-f) string literal.
pub(super) fn string_content_range(src: &str, range: Range, enc: Encoding) -> Option<Range> {
    let bytes = src.as_bytes();
    let start = position_to_offset(bytes, range.start, enc);
    let end = position_to_offset(bytes, range.end, enc);
    let raw = src.get(start..end)?;
    let body = raw.trim_start_matches(|c: char| c.is_ascii_alphabetic());
    let prefix = raw.len() - body.len();
    if raw[..prefix].contains(['f', 'F']) {
        return None;
    }
    let quote_len = if body.starts_with("\"\"\"") || body.starts_with("'''") {
        3
    } else if body.starts_with('"') || body.starts_with('\'') {
        1
    } else {
        return None;
    };
    if body.len() < 2 * quote_len || !body.ends_with(&body[..quote_len]) {
        return None;
    }
    Some(Range {
        start: offset_to_position(bytes, start + prefix + quote_len, enc),
        end: offset_to_position(bytes, end - quote_len, enc),
    })
}

pub(super) fn is_word(s: &str) -> bool {
    let mut chars = s.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Name ranges of every `{name}` / `{name:conv}` parameter in the route's literal decorator path.
pub(super) fn path_param_sites(
    src: &str,
    route: &RouteFact,
    enc: Encoding,
) -> Vec<(String, Range)> {
    if !matches!(route.path, PrefixValue::Literal(_)) {
        return vec![];
    }
    let Some(path_range) = route.path_range else {
        return vec![];
    };
    let Some(content) = string_content_range(src, path_range, enc) else {
        return vec![];
    };
    let bytes = src.as_bytes();
    let base = position_to_offset(bytes, content.start, enc);
    let end = position_to_offset(bytes, content.end, enc);
    let Some(text) = src.get(base..end) else {
        return vec![];
    };

    let mut sites = vec![];
    let mut from = 0;
    while let Some(open) = text[from..].find('{') {
        let inner_start = from + open + 1;
        let Some(close) = text[inner_start..].find('}') else {
            break;
        };
        let inner = &text[inner_start..inner_start + close];
        let name_part = &inner[..inner.find(':').unwrap_or(inner.len())];
        let name = name_part.trim();
        if is_word(name) {
            let lead = name_part.len() - name_part.trim_start().len();
            let at = base + inner_start + lead;
            sites.push((
                name.to_owned(),
                Range {
                    start: offset_to_position(bytes, at, enc),
                    end: offset_to_position(bytes, at + name.len(), enc),
                },
            ));
        }
        from = inner_start + close + 1;
    }
    sites
}

/// Resolve the cursor to a decorator path parameter or a handler parameter that the
/// handler actually declares, gathering every linked occurrence.
pub(super) fn param_group_at(
    state: &WorkspaceState,
    uri: &Uri,
    src: &str,
    pos: Position,
    enc: Encoding,
) -> Option<ParamGroup> {
    let facts = state.file_facts.get(uri)?;
    for route in &facts.routes {
        if !route.handler_params_known {
            continue;
        }
        let sites = path_param_sites(src, route, enc);
        if sites.is_empty() {
            continue;
        }

        let mut hit = sites
            .iter()
            .find(|(_, r)| contains_incl(*r, pos))
            .map(|(n, r)| (n.clone(), *r));
        if hit.is_none() {
            hit = route
                .handler_param_ranges
                .iter()
                .zip(&route.handler_params)
                .find(|(r, n)| contains_incl(**r, pos) && sites.iter().any(|(s, _)| s == *n))
                .map(|(r, n)| (n.clone(), *r));
        }
        let Some((name, focus)) = hit else {
            continue;
        };

        let Some(param) = route
            .handler_params
            .iter()
            .position(|p| *p == name)
            .and_then(|idx| route.handler_param_ranges.get(idx).copied())
        else {
            continue;
        };

        // Stacked decorators on one handler all name the same signature parameter.
        let mut path_sites = vec![];
        for other in facts
            .routes
            .iter()
            .filter(|r| r.handler_range == route.handler_range)
        {
            for (n, r) in path_param_sites(src, other, enc) {
                if n == name && !path_sites.contains(&r) {
                    path_sites.push(r);
                }
            }
        }
        return Some(ParamGroup {
            name,
            path_sites,
            param,
            handler_range: route.handler_range,
            focus,
        });
    }
    None
}

#[cfg(test)]
pub(super) mod testing {
    use std::sync::Arc;

    use super::*;

    /// Run the real extractors on `src` and store facts, text and tree like the server does.
    pub fn index_python(state: &WorkspaceState, uri: &Uri, src: &str, enc: Encoding) {
        let tree = crate::parsing::parse_file(src.as_bytes());
        let facts = crate::server::extract_all_facts(src.as_bytes(), &tree, uri, false, &[], enc);
        state.file_facts.insert(uri.clone(), facts);
        state.file_sources.insert(uri.clone(), src.to_owned());
        state.parse_trees.insert(uri.clone(), tree);
    }

    pub fn new_state() -> Arc<WorkspaceState> {
        WorkspaceState::new(crate::config::ResolvedConfig::default_for_root(
            std::path::PathBuf::from("/tmp"),
        ))
    }

    pub fn uri(s: &str) -> Uri {
        s.parse().expect("test uri")
    }

    /// Position of the first occurrence of `needle` plus `delta` bytes (ASCII lines only).
    pub fn pos_of(src: &str, needle: &str, delta: usize) -> Position {
        let off = src.find(needle).expect("needle") + delta;
        offset_to_position(src.as_bytes(), off, Encoding::Utf8)
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;

    const SRC: &str = "from fastapi import FastAPI\napp = FastAPI()\n\n@app.get(\"/items/{item_id}\")\ndef read_item(item_id: int, q: str = None):\n    return item_id\n";

    #[test]
    fn linked_from_decorator_path_to_param() {
        let state = new_state();
        let u = uri("file:///app.py");
        index_python(&state, &u, SRC, Encoding::Utf16);
        let pos = pos_of(SRC, "{item_id}", 3);
        let got = linked_editing_ranges(&state, &u, pos, Encoding::Utf16).expect("ranges");
        assert_eq!(got.ranges.len(), 2);
        assert_eq!(got.ranges[0].start, Position::new(3, 18));
        assert_eq!(got.ranges[0].end, Position::new(3, 25));
        assert_eq!(got.ranges[1].start, Position::new(4, 14));
        assert_eq!(got.ranges[1].end, Position::new(4, 21));
        assert_eq!(got.word_pattern.as_deref(), Some(WORD_PATTERN));
    }

    #[test]
    fn linked_from_param_to_decorator_path() {
        let state = new_state();
        let u = uri("file:///app.py");
        index_python(&state, &u, SRC, Encoding::Utf16);
        let pos = pos_of(SRC, "item_id: int", 2);
        let got = linked_editing_ranges(&state, &u, pos, Encoding::Utf16).expect("ranges");
        assert_eq!(got.ranges[0].start, Position::new(3, 18));
    }

    #[test]
    fn param_not_in_path_is_not_linked() {
        let state = new_state();
        let u = uri("file:///app.py");
        index_python(&state, &u, SRC, Encoding::Utf16);
        let pos = pos_of(SRC, "q: str", 0);
        assert!(linked_editing_ranges(&state, &u, pos, Encoding::Utf16).is_none());
    }

    #[test]
    fn path_param_without_handler_param_is_not_linked() {
        let src = "@app.get(\"/items/{item_id}\")\ndef read_item(other: int):\n    pass\n";
        let state = new_state();
        let u = uri("file:///app.py");
        index_python(&state, &u, src, Encoding::Utf16);
        let pos = pos_of(src, "{item_id}", 3);
        assert!(linked_editing_ranges(&state, &u, pos, Encoding::Utf16).is_none());
    }

    #[test]
    fn converter_is_excluded_from_name_range() {
        let src = "@app.get(\"/items/{item_id:int}\")\ndef read_item(item_id):\n    pass\n";
        let state = new_state();
        let u = uri("file:///app.py");
        index_python(&state, &u, src, Encoding::Utf16);
        let pos = pos_of(src, "item_id:int", 1);
        let got = linked_editing_ranges(&state, &u, pos, Encoding::Utf16).expect("ranges");
        assert_eq!(
            got.ranges[0].end.character - got.ranges[0].start.character,
            7
        );
    }

    // `é` is 2 bytes / 1 UTF-16 unit; `😀` is 4 bytes / 2 UTF-16 units: the columns differ.
    const UNICODE_SRC: &str =
        "@app.get(\"/é😀/{item_id}\")\ndef read_item(item_id: int):\n    pass\n";

    #[test]
    fn non_ascii_line_utf16_columns() {
        let state = new_state();
        let u = uri("file:///app.py");
        index_python(&state, &u, UNICODE_SRC, Encoding::Utf16);
        let off = UNICODE_SRC.find("{item_id}").unwrap() + 3;
        let pos = offset_to_position(UNICODE_SRC.as_bytes(), off, Encoding::Utf16);
        let got = linked_editing_ranges(&state, &u, pos, Encoding::Utf16).expect("ranges");
        // `@app.get("` = 10 units, `/` 1, `é` 1, `😀` 2, `/` 1, `{` 1 => name starts at 16.
        assert_eq!(got.ranges[0].start, Position::new(0, 16));
        assert_eq!(got.ranges[0].end, Position::new(0, 23));
    }

    #[test]
    fn non_ascii_line_utf8_columns() {
        let state = new_state();
        let u = uri("file:///app.py");
        index_python(&state, &u, UNICODE_SRC, Encoding::Utf8);
        let off = UNICODE_SRC.find("{item_id}").unwrap() + 3;
        let pos = offset_to_position(UNICODE_SRC.as_bytes(), off, Encoding::Utf8);
        let got = linked_editing_ranges(&state, &u, pos, Encoding::Utf8).expect("ranges");
        // `é` 2 bytes, `😀` 4 bytes => name starts at 10 + 1 + 2 + 4 + 1 + 1 = 19.
        assert_eq!(got.ranges[0].start, Position::new(0, 19));
        assert_eq!(got.ranges[0].end, Position::new(0, 26));
    }

    #[test]
    fn string_content_range_rejects_non_literals() {
        let src = "name=SOME_CONST";
        let r = Range {
            start: Position::new(0, 5),
            end: Position::new(0, 15),
        };
        assert!(string_content_range(src, r, Encoding::Utf8).is_none());
    }
}
