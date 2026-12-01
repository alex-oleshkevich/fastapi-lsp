use tower_lsp_server::ls_types::Position;
use tree_sitter::{Node, Point};

#[allow(dead_code)]
pub fn position_to_ts_point(p: Position) -> Point {
    Point {
        row: p.line as usize,
        column: p.character as usize,
    }
}

/// Returns true if `pos` lies within `[start, end)` — end-exclusive, matching tree-sitter and LSP.
pub fn position_in_range(pos: Position, start: Position, end: Position) -> bool {
    (pos.line > start.line || (pos.line == start.line && pos.character >= start.character))
        && (pos.line < end.line || (pos.line == end.line && pos.character < end.character))
}

#[allow(dead_code)]
pub fn find_enclosing_call<'a>(node: Node<'a>, kinds: &[&str]) -> Option<Node<'a>> {
    let mut cur = node;
    loop {
        if kinds.contains(&cur.kind()) {
            return Some(cur);
        }
        cur = cur.parent()?;
    }
}

#[allow(dead_code)]
pub fn node_text<'a>(node: Node<'_>, src: &'a [u8]) -> &'a str {
    node.utf8_text(src).unwrap_or("")
}

pub fn is_secret_key(key: &str) -> bool {
    let lower = key.to_lowercase();
    ["secret", "token", "password", "key", "credential"]
        .iter()
        .any(|s| lower.contains(s))
}

/// Extract `{name}` and `{name:converter}` path parameters from a path string.
///
/// Like Starlette, only identifier names count (`{item-id}` is literal text) and a name that
/// appears twice is reported once.
pub fn extract_path_params(path: &str) -> Vec<crate::state::PathParam> {
    let mut params: Vec<crate::state::PathParam> = vec![];
    let mut rest = path;
    while let Some(start) = rest.find('{') {
        rest = &rest[start + 1..];
        let end = match rest.find('}') {
            Some(e) => e,
            None => break,
        };
        let inner = &rest[..end];
        rest = &rest[end + 1..];

        let (name, converter) = if let Some(colon) = inner.find(':') {
            let name = &inner[..colon];
            let converter = match &inner[colon + 1..] {
                "int" => crate::state::PathConverter::Int,
                "float" => crate::state::PathConverter::Float,
                "uuid" => crate::state::PathConverter::Uuid,
                "path" => crate::state::PathConverter::Path,
                _ => crate::state::PathConverter::Str,
            };
            (name, converter)
        } else {
            (inner, crate::state::PathConverter::Str)
        };

        if is_identifier(name) && !params.iter().any(|p| p.name == name) {
            params.push(crate::state::PathParam {
                name: name.to_owned(),
                converter,
            });
        }
    }
    params
}

fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::PathConverter;

    fn names(path: &str) -> Vec<String> {
        extract_path_params(path)
            .into_iter()
            .map(|p| p.name)
            .collect()
    }

    #[test]
    fn non_identifier_names_are_literal_text() {
        assert_eq!(names("/a/{item-id}/{ok}/{1x}/{ spaced }/{}"), vec!["ok"]);
    }

    #[test]
    fn duplicate_names_are_reported_once() {
        assert_eq!(names("/{id}/x/{id}"), vec!["id"]);
    }

    #[test]
    fn converters_are_parsed() {
        let params = extract_path_params("/{a:int}/{b:path}/{c}");
        assert!(matches!(params[0].converter, PathConverter::Int));
        assert!(matches!(params[1].converter, PathConverter::Path));
        assert!(matches!(params[2].converter, PathConverter::Str));
    }
}
