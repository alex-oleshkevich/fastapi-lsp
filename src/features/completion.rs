use tower_lsp_server::ls_types::{
    CompletionItem, CompletionItemKind, CompletionList, CompletionResponse, CompletionTextEdit,
    Documentation, InsertTextFormat, MarkupContent, MarkupKind, Position, Range, TextEdit, Uri,
};

use crate::check::uri_to_display_path;
use crate::state::{ResolvedPath, WorkspaceState};
use crate::util::{is_secret_key, position_in_range};

/// `snippets` is the client's `completionItem.snippetSupport`; when false no item uses
/// `InsertTextFormat::SNIPPET` and the snippet-only completions (route stub, `Depends(...)`,
/// `url_for(...)`) are not offered.
pub fn completion(
    state: &WorkspaceState,
    uri: &Uri,
    pos: Position,
    snippets: bool,
) -> Option<CompletionResponse> {
    let facts = state.file_facts.get(uri)?;

    // url_for name completion: cursor inside (or at the edge of) the route-name string argument.
    // Use inclusive end check so an empty string '' (start==end) still triggers.
    if let Some(site) = facts.url_for_sites.iter().find(|s| {
        s.name_range.is_some_and(|r| {
            let after_start = pos.line > r.start.line
                || (pos.line == r.start.line && pos.character >= r.start.character);
            let before_end = pos.line < r.end.line
                || (pos.line == r.end.line && pos.character <= r.end.character);
            after_start && before_end
        })
    }) {
        return url_for_name_completions(state, site.name_range.unwrap());
    }
    // Env key completion: cursor must be inside the key string itself. While typing, the
    // string is usually unterminated and the tree holds ERROR nodes, so the lookup sites (and
    // their ranges) are unreliable: derive the key span from the current line instead.
    if let Some(range) = env_key_range_from_text(state, uri, pos) {
        return env_key_completions(state, range);
    }
    if let Some(site) = facts
        .env_lookups
        .iter()
        .find(|s| position_in_range(pos, s.key_range.start, s.key_range.end))
    {
        return env_key_completions(state, site.replace_range);
    }

    // Client-call path completion (REQ-CPL-02): cursor inside the path string of a test client call.
    if let Some(call) = facts
        .client_calls
        .iter()
        .find(|c| position_in_range(pos, c.path_range.start, c.path_range.end))
    {
        return client_path_completions(state, &call.method, call.path_range, snippets);
    }

    // OAuth2 tokenUrl/authorizationUrl completion (REQ-CPL-07): cursor inside the URL string.
    if let Some(site) = facts
        .security_scheme_sites
        .iter()
        .find(|s| position_in_range(pos, s.range.start, s.range.end))
    {
        return security_url_completions(state, site.replace_range);
    }

    // Template path completion (REQ-CPL-04): cursor inside a recognised template string.
    // TemplateRef.range uses tree-sitter's exclusive end_position(); position_in_range uses <.
    if let Some(tpl) = facts
        .templates
        .iter()
        .find(|t| position_in_range(pos, t.range.start, t.range.end))
    {
        // inner_range: content between the quotes (quotes are always ASCII — +1/-1 is safe).
        let inner_range = Range {
            start: Position::new(tpl.range.start.line, tpl.range.start.character + 1),
            end: Position::new(
                tpl.range.end.line,
                tpl.range.end.character.saturating_sub(1),
            ),
        };
        return template_path_completions(state, &tpl.path, inner_range);
    }

    if snippets {
        return snippet_completions(state, uri, pos, &facts);
    }

    None
}

// ── Snippet completions (route stub, Depends, url_for) ───────────────────────

/// Escape the characters that are special inside a snippet body.
fn snippet_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '$' | '}' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// True when the file has an `import`/`from … import` of `fastapi` or `starlette` (or one of
/// their submodules) anywhere in its syntax tree.
fn imports_fastapi_or_starlette(node: tree_sitter::Node<'_>, src: &[u8]) -> bool {
    let is_framework = |module: tree_sitter::Node<'_>| {
        module.utf8_text(src).is_ok_and(|m| {
            ["fastapi", "starlette"]
                .iter()
                .any(|root| m == *root || m.strip_prefix(root).is_some_and(|r| r.starts_with('.')))
        })
    };
    match node.kind() {
        "import_from_statement" => {
            return node
                .child_by_field_name("module_name")
                .is_some_and(is_framework);
        }
        "import_statement" => {
            let mut cur = node.walk();
            return node.children_by_field_name("name", &mut cur).any(|n| {
                if n.kind() == "aliased_import" {
                    n.child_by_field_name("name").is_some_and(is_framework)
                } else {
                    is_framework(n)
                }
            });
        }
        // Statements that cannot contain imports.
        "expression_statement" | "return_statement" | "assignment" | "decorator" => return false,
        _ => {}
    }
    let mut cur = node.walk();
    node.named_children(&mut cur)
        .any(|c| imports_fastapi_or_starlette(c, src))
}

/// True when `offset` lies inside a comment or a string literal's text (not in an f-string
/// replacement field). Falls back to a line scan for unterminated quotes when the tree has
/// syntax errors.
fn in_comment_or_string(root: tree_sitter::Node<'_>, before: &str, offset: usize) -> bool {
    let probe = offset.saturating_sub(1);
    let mut node = root.descendant_for_byte_range(probe, offset);
    while let Some(n) = node {
        match n.kind() {
            "comment" if n.start_byte() < offset && offset <= n.end_byte() => return true,
            "interpolation" => return false,
            "string" if n.start_byte() < offset && offset < n.end_byte() => return true,
            _ => {}
        }
        node = n.parent();
    }
    if !root.has_error() {
        return false;
    }
    let line = before.rsplit('\n').next().unwrap_or(before);
    let mut quote: Option<char> = None;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(_), '\\') => {
                chars.next();
            }
            (Some(q), c) if c == q => quote = None,
            (None, '"' | '\'') => quote = Some(c),
            (None, '#') => return true,
            _ => {}
        }
    }
    quote.is_some()
}

/// Snippets matching the identifier typed before the cursor (`rou…`, `Dep…`, `url_f…`); an empty
/// prefix (blank line, manual trigger) offers the route stub and `Depends`.
/// Only called when the client supports snippets.
fn snippet_completions(
    state: &WorkspaceState,
    uri: &Uri,
    pos: Position,
    facts: &crate::state::FileFacts,
) -> Option<CompletionResponse> {
    let src = state.file_sources.get(uri)?;
    let enc = state.get_encoding();
    let bytes = src.as_bytes();
    let offset = crate::offset::position_to_offset(bytes, pos, enc).min(bytes.len());
    let before = src.get(..offset)?;
    {
        let tree = state.parse_trees.get(uri)?;
        if !imports_fastapi_or_starlette(tree.root_node(), bytes)
            || in_comment_or_string(tree.root_node(), before, offset)
        {
            return None;
        }
    }
    let word_start = before
        .char_indices()
        .rev()
        .take_while(|(_, c)| c.is_alphanumeric() || *c == '_')
        .last()
        .map(|(i, _)| i)
        .unwrap_or(offset);
    let word = &before[word_start..];
    let word_lc = word.to_lowercase();
    let range = Range {
        start: crate::offset::offset_to_position(bytes, word_start, enc),
        end: pos,
    };
    let make = |label: String, detail: &str, body: String| CompletionItem {
        filter_text: Some(label.clone()),
        label,
        kind: Some(CompletionItemKind::SNIPPET),
        detail: Some(detail.to_owned()),
        text_edit: Some(CompletionTextEdit::Edit(TextEdit {
            range,
            new_text: body,
        })),
        insert_text_format: Some(InsertTextFormat::SNIPPET),
        ..Default::default()
    };

    let mut items: Vec<CompletionItem> = vec![];
    if "route".starts_with(&word_lc) {
        let linked = state.linked.load();
        let object = linked
            .routers_of(facts)
            .next()
            .map(|r| r.name.as_str())
            .or_else(|| linked.apps_of(facts).next().map(|a| a.name.as_str()))
            .unwrap_or("router");
        items.push(make(
            "route".to_owned(),
            "FastAPI route stub",
            format!(
                "@{}.get(\"/$1\")\nasync def ${{2:handler}}($3):\n    $0",
                snippet_escape(object)
            ),
        ));
    }
    if "depends".starts_with(&word_lc) {
        items.push(make(
            "Depends".to_owned(),
            "Depends(dependency)",
            "Depends(${1:dep})".to_owned(),
        ));
    }
    if !word.is_empty() && "url_for".starts_with(&word_lc) {
        let linked = state.linked.load();
        let mut named: Vec<(&String, &crate::state::RouteRecord)> = linked
            .route_names
            .iter()
            .filter_map(|(name, ids)| {
                let record = ids
                    .first()
                    .and_then(|id| linked.route_index.get(id))
                    .and_then(|v| v.first())?;
                Some((name, record))
            })
            .collect();
        named.sort_by(|a, b| a.0.cmp(b.0));
        for (name, record) in named {
            let params: String = record
                .path_params
                .iter()
                .enumerate()
                .map(|(i, p)| format!(", {0}=${{{1}:{0}}}", snippet_escape(&p.name), i + 1))
                .collect();
            items.push(make(
                format!("url_for(\"{name}\")"),
                &format!("{} {}", record.method, record.decorator_path),
                format!("url_for(\"{}\"{params})", snippet_escape(name)),
            ));
        }
    }

    if items.is_empty() {
        return None;
    }
    Some(CompletionResponse::List(CompletionList {
        is_incomplete: false,
        items,
    }))
}

// ── Env key completion (REQ-CPL-05) ──────────────────────────────────────────

/// Replace range of the env key being typed at `pos`, found by scanning the current line for
/// `os.environ[`, `environ.get(` or `getenv(` followed by an open quote. Only used when the
/// syntax tree has errors; `None` when the cursor is not in such a string (or is in a comment).
fn env_key_range_from_text(state: &WorkspaceState, uri: &Uri, pos: Position) -> Option<Range> {
    let src = state.file_sources.get(uri)?;
    if !state.parse_trees.get(uri)?.root_node().has_error() {
        return None;
    }
    let enc = state.get_encoding();
    let bytes = src.as_bytes();
    let offset = crate::offset::position_to_offset(bytes, pos, enc).min(bytes.len());
    let line_start = src.get(..offset)?.rfind('\n').map_or(0, |i| i + 1);
    let line_end = src[offset..].find('\n').map_or(src.len(), |i| offset + i);
    let line = src.get(line_start..line_end)?;
    let (start, end) = env_key_span(line, offset - line_start)?;
    Some(Range {
        start: crate::offset::offset_to_position(bytes, line_start + start, enc),
        end: crate::offset::offset_to_position(bytes, line_start + end, enc),
    })
}

/// Byte span (within `line`) of the key content when `cursor` lies in a string opened right
/// after an env lookup. The span ends at the closing quote when there is one, else at `cursor`.
fn env_key_span(line: &str, cursor: usize) -> Option<(usize, usize)> {
    let mut open: Option<(char, usize)> = None;
    let mut chars = line[..cursor].char_indices();
    while let Some((i, c)) = chars.next() {
        match (open, c) {
            (Some(_), '\\') => {
                chars.next();
            }
            (Some((q, _)), c) if c == q => open = None,
            (None, '"' | '\'') => {
                if line[i..].starts_with(&c.to_string().repeat(3)) {
                    return None;
                }
                open = Some((c, i));
            }
            (None, '#') => return None,
            _ => {}
        }
    }
    let (quote, qi) = open?;
    let head = line[..qi]
        .trim_end_matches(['r', 'R', 'b', 'B', 'u', 'U'])
        .trim_end();
    let is_lookup = if let Some(h) = head.strip_suffix('[') {
        ends_with_word(h.trim_end(), "environ")
    } else if let Some(h) = head.strip_suffix('(') {
        let h = h.trim_end();
        ends_with_word(h, "environ.get") || ends_with_word(h, "getenv")
    } else {
        false
    };
    if !is_lookup {
        return None;
    }
    let mut end = cursor;
    let mut rest = line[cursor..].char_indices();
    while let Some((j, c)) = rest.next() {
        match c {
            '\\' => {
                rest.next();
            }
            c if c == quote => {
                end = cursor + j;
                break;
            }
            _ => {}
        }
    }
    Some((qi + 1, end))
}

/// True when `s` ends with `word` and the char before it is not an identifier character.
fn ends_with_word(s: &str, word: &str) -> bool {
    s.strip_suffix(word)
        .is_some_and(|p| !p.ends_with(|c: char| c.is_alphanumeric() || c == '_'))
}

fn env_key_completions(state: &WorkspaceState, replace_range: Range) -> Option<CompletionResponse> {
    let linked = state.linked.load();
    if linked.env_index.is_empty() {
        return None;
    }

    let items: Vec<CompletionItem> = linked
        .env_index
        .iter()
        .map(|(key, entry)| {
            let value_display = if is_secret_key(key) {
                "••••••".to_owned()
            } else {
                entry.value.clone()
            };

            CompletionItem {
                label: key.clone(),
                kind: Some(CompletionItemKind::CONSTANT),
                detail: Some(format!("`{value_display}`")),
                documentation: Some(Documentation::MarkupContent(MarkupContent {
                    kind: MarkupKind::Markdown,
                    value: format!("`{key}` = `{value_display}`"),
                })),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit {
                    range: replace_range,
                    new_text: key.clone(),
                })),
                filter_text: Some(key.clone()),
                insert_text_format: Some(InsertTextFormat::PLAIN_TEXT),
                ..Default::default()
            }
        })
        .collect();

    Some(CompletionResponse::List(CompletionList {
        is_incomplete: false,
        items,
    }))
}

// ── url_for name completion ───────────────────────────────────────────────────

fn url_for_name_completions(
    state: &WorkspaceState,
    replace_range: Range,
) -> Option<CompletionResponse> {
    let linked = state.linked.load();
    if linked.route_names.is_empty() {
        return None;
    }

    let items: Vec<CompletionItem> = linked
        .route_names
        .iter()
        .filter_map(|(name, ids)| {
            let record = ids
                .first()
                .and_then(|id| linked.route_index.get(id))
                .and_then(|v| v.first())?;
            let path = match &record.resolved_path {
                ResolvedPath::Resolved(p) => p.as_str(),
                ResolvedPath::Unresolved => return None,
            };
            Some(CompletionItem {
                label: name.clone(),
                kind: Some(CompletionItemKind::VALUE),
                detail: Some(format!("{} {}", record.method, path)),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit {
                    range: replace_range,
                    new_text: name.clone(),
                })),
                filter_text: Some(name.clone()),
                insert_text_format: Some(InsertTextFormat::PLAIN_TEXT),
                ..Default::default()
            })
        })
        .collect();

    if items.is_empty() {
        return None;
    }

    Some(CompletionResponse::List(CompletionList {
        is_incomplete: false,
        items,
    }))
}

// ── Client-call path completion (REQ-CPL-02) ─────────────────────────────────

fn client_path_completions(
    state: &WorkspaceState,
    method: &crate::state::Method,
    replace_range: Range,
    snippets: bool,
) -> Option<CompletionResponse> {
    let linked = state.linked.load();

    let items: Vec<CompletionItem> = linked
        .route_index
        .values()
        .flat_map(|records| records.iter())
        .filter(|r| &r.method == method)
        .filter_map(|r| {
            let path = match &r.resolved_path {
                ResolvedPath::Resolved(p) => p.clone(),
                ResolvedPath::Unresolved => return None,
            };
            let snippet = if snippets {
                path_to_snippet(&path)
            } else {
                path.clone()
            };
            let is_snippet = snippet != path;
            Some(CompletionItem {
                label: path.clone(),
                kind: Some(CompletionItemKind::REFERENCE),
                detail: Some(format!("{}", r.method)),
                documentation: Some(Documentation::MarkupContent(MarkupContent {
                    kind: MarkupKind::Markdown,
                    value: format!(
                        "**{}**\n\n{}",
                        r.name,
                        uri_to_display_path(r.handler.uri.as_str()),
                    ),
                })),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit {
                    range: replace_range,
                    new_text: snippet,
                })),
                filter_text: Some(path),
                insert_text_format: Some(if is_snippet {
                    InsertTextFormat::SNIPPET
                } else {
                    InsertTextFormat::PLAIN_TEXT
                }),
                ..Default::default()
            })
        })
        .collect();

    if items.is_empty() {
        return None;
    }

    Some(CompletionResponse::List(CompletionList {
        is_incomplete: false,
        items,
    }))
}

// ── OAuth2 tokenUrl / authorizationUrl completion (REQ-CPL-07) ───────────────

fn security_url_completions(
    state: &WorkspaceState,
    replace_range: Range,
) -> Option<CompletionResponse> {
    let linked = state.linked.load();
    let mut seen = std::collections::HashSet::new();

    let items: Vec<CompletionItem> = linked
        .route_index
        .values()
        .flat_map(|records| records.iter())
        .filter_map(|r| {
            let path = match &r.resolved_path {
                ResolvedPath::Resolved(p) => p.clone(),
                ResolvedPath::Unresolved => return None,
            };
            if !seen.insert(path.clone()) {
                return None;
            }
            Some(CompletionItem {
                label: path.clone(),
                kind: Some(CompletionItemKind::REFERENCE),
                detail: Some(format!("{} — {}", r.name, r.method)),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit {
                    range: replace_range,
                    new_text: path,
                })),
                insert_text_format: Some(InsertTextFormat::PLAIN_TEXT),
                ..Default::default()
            })
        })
        .collect();

    if items.is_empty() {
        return None;
    }

    Some(CompletionResponse::List(CompletionList {
        is_incomplete: false,
        items,
    }))
}

/// Convert a route path to a snippet string.
/// `{param}` and `{name:path}` segments become `${N:name}` tab stops.
fn path_to_snippet(path: &str) -> String {
    let mut counter = 0u32;
    let segments: Vec<String> = path
        .split('/')
        .map(|seg| {
            if seg.starts_with('{') && seg.ends_with('}') {
                counter += 1;
                let inner = &seg[1..seg.len() - 1];
                let name = inner.split(':').next().unwrap_or(inner);
                format!("${{{counter}:{name}}}")
            } else {
                seg.to_owned()
            }
        })
        .collect();
    segments.join("/")
}

// ── Middleware kwarg completion (REQ-CPL-06) ──────────────────────────────────

// ── Template path completion (REQ-CPL-04) ─────────────────────────────────────

/// Return completions for a template path string.
///
/// `prefix` is the text the user has already typed inside the string (= `TemplateRef.path`
/// from the last parse).  `replace_range` is the range of the string content (no quotes).
///
/// Entries that start with `prefix` are returned; subdirectory entries are deduplicated to
/// the immediate next path segment, completing one level at a time.  When any directory
/// entries are returned the list is marked `isIncomplete` so the client re-triggers on `/`.
fn template_path_completions(
    state: &WorkspaceState,
    prefix: &str,
    replace_range: Range,
) -> Option<CompletionResponse> {
    let linked = state.linked.load();
    if linked.template_index.is_empty() {
        return None;
    }

    let mut seen_dirs: std::collections::HashSet<String> = Default::default();
    let mut items: Vec<CompletionItem> = vec![];
    let mut has_dirs = false;

    for key in linked.template_index.keys() {
        if !key.starts_with(prefix) {
            continue;
        }
        let rest = &key[prefix.len()..];
        if let Some(slash_pos) = rest.find('/') {
            // Entry lives in a subdirectory — emit the immediate child directory once.
            let dir_completion = format!("{}{}/", prefix, &rest[..slash_pos]);
            if seen_dirs.insert(dir_completion.clone()) {
                has_dirs = true;
                items.push(CompletionItem {
                    label: dir_completion.clone(),
                    kind: Some(CompletionItemKind::FOLDER),
                    filter_text: Some(dir_completion.clone()),
                    text_edit: Some(CompletionTextEdit::Edit(TextEdit {
                        range: replace_range,
                        new_text: dir_completion,
                    })),
                    insert_text_format: Some(InsertTextFormat::PLAIN_TEXT),
                    // Auto-reopen the completion list after inserting the directory separator.
                    command: Some(tower_lsp_server::ls_types::Command {
                        title: String::new(),
                        command: "editor.action.triggerSuggest".to_owned(),
                        arguments: None,
                    }),
                    ..Default::default()
                });
            }
        } else {
            // Entry is a file directly at the current prefix level.
            let full_path = linked
                .template_index
                .get(key)
                .map(|u| uri_to_display_path(u.as_str()));
            items.push(CompletionItem {
                label: key.clone(),
                kind: Some(CompletionItemKind::FILE),
                filter_text: Some(key.clone()),
                documentation: full_path.map(|p| {
                    Documentation::MarkupContent(MarkupContent {
                        kind: MarkupKind::Markdown,
                        value: p,
                    })
                }),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit {
                    range: replace_range,
                    new_text: key.clone(),
                })),
                insert_text_format: Some(InsertTextFormat::PLAIN_TEXT),
                ..Default::default()
            });
        }
    }

    if items.is_empty() {
        return None;
    }

    Some(CompletionResponse::List(CompletionList {
        is_incomplete: has_dirs,
        items,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tower_lsp_server::ls_types::Position;

    use crate::config::ResolvedConfig;
    use crate::state::{
        ClientCall, FileFacts, Linked, Location as StateLocation, Method, ResolvedPath, RouteId,
        RouteRecord, UrlForSite,
    };

    fn make_route(name: &str, path: &str, method: Method, uri_str: &str) -> (RouteId, RouteRecord) {
        let uri: Uri = uri_str.parse().unwrap();
        let id = RouteId(format!("app.{name}"));
        let record = RouteRecord {
            id: id.clone(),
            name: name.to_owned(),
            method,
            resolved_path: ResolvedPath::Resolved(path.to_owned()),
            decorator_path: path.to_owned(),
            handler: StateLocation {
                uri,
                range: Range::default(),
            },
            ..RouteRecord::test_default()
        };
        (id, record)
    }

    #[test]
    fn path_to_snippet_no_params_is_plain() {
        assert_eq!(path_to_snippet("/items"), "/items");
        assert_eq!(path_to_snippet("/api/books"), "/api/books");
    }

    #[test]
    fn path_to_snippet_single_param() {
        assert_eq!(path_to_snippet("/items/{item_id}"), "/items/${1:item_id}");
    }

    #[test]
    fn path_to_snippet_multiple_params() {
        assert_eq!(
            path_to_snippet("/users/{user_id}/posts/{post_id}"),
            "/users/${1:user_id}/posts/${2:post_id}"
        );
    }

    #[test]
    fn path_to_snippet_path_converter_uses_name_only() {
        assert_eq!(
            path_to_snippet("/files/{filepath:path}"),
            "/files/${1:filepath}"
        );
    }

    #[test]
    fn client_path_completion_offers_matching_method_routes() {
        let uri: Uri = "file:///tests/test_routes.py".parse().unwrap();
        // path_range covers the empty string literal `""` at col 14; end is exclusive
        let path_range = Range {
            start: Position::new(3, 14),
            end: Position::new(3, 16),
        };

        let mut facts = FileFacts::new(uri.clone());
        facts.client_calls.push(ClientCall {
            fixture_name: "client".to_owned(),
            method: Method::Get,
            path: String::new(),
            is_prefix: false,
            path_depth: None,
            fstring_segments: None,
            range: Range::default(),
            path_range,
        });

        let state = crate::state::WorkspaceState::new(ResolvedConfig::default_for_root(
            std::path::PathBuf::from("/tmp"),
        ));
        state.file_facts.insert(uri.clone(), facts);

        let mut linked = Linked::default();
        let (id1, r1) = make_route("list_items", "/items", Method::Get, "file:///app.py");
        let (id2, r2) = make_route("get_item", "/items/{id}", Method::Get, "file:///app.py");
        let (id3, r3) = make_route("create_item", "/items", Method::Post, "file:///app.py");
        linked.route_index.insert(id1, vec![r1]);
        linked.route_index.insert(id2, vec![r2]);
        linked.route_index.insert(id3, vec![r3]); // POST — should NOT appear
        state.linked.store(Arc::new(linked));

        let resp = completion(&state, &uri, Position::new(3, 14), true).unwrap();
        let items = match resp {
            CompletionResponse::List(l) => l.items,
            CompletionResponse::Array(a) => a,
        };

        assert_eq!(items.len(), 2, "only GET routes should appear");
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert!(labels.contains(&"/items"), "plain route should appear");
        assert!(labels.contains(&"/items/{id}"), "param route should appear");

        // Param route should have SNIPPET format
        let param_item = items.iter().find(|i| i.label == "/items/{id}").unwrap();
        assert_eq!(
            param_item.insert_text_format,
            Some(InsertTextFormat::SNIPPET)
        );
        if let Some(CompletionTextEdit::Edit(edit)) = &param_item.text_edit {
            assert_eq!(edit.new_text, "/items/${1:id}");
            assert_eq!(edit.range, path_range);
        } else {
            panic!("expected a TextEdit");
        }

        // Plain route should have PLAIN_TEXT format
        let plain_item = items.iter().find(|i| i.label == "/items").unwrap();
        assert_eq!(
            plain_item.insert_text_format,
            Some(InsertTextFormat::PLAIN_TEXT)
        );
    }

    // ── Template path completion (REQ-CPL-04) ─────────────────────────────────

    fn make_template_state(prefix: &str) -> (Arc<crate::state::WorkspaceState>, Uri) {
        use crate::state::TemplateRef;
        let uri: Uri = "file:///project/app/main.py".parse().unwrap();
        let tpl_range = Range {
            start: Position::new(3, 40),
            end: Position::new(3, 52),
        };
        let mut facts = FileFacts::new(uri.clone());
        facts.templates.push(TemplateRef {
            path: prefix.to_owned(),
            range: tpl_range,
            env_var: None,
        });

        let state = crate::state::WorkspaceState::new(ResolvedConfig::default_for_root(
            std::path::PathBuf::from("/project"),
        ));
        state.file_facts.insert(uri.clone(), facts);
        (state, uri)
    }

    fn store_index(state: &crate::state::WorkspaceState, entries: &[(&str, &str)]) {
        use crate::state::Linked;
        let mut linked = Linked::default();
        for (k, v) in entries {
            linked
                .template_index
                .insert(k.to_string(), v.parse().unwrap());
        }
        state.linked.store(Arc::new(linked));
    }

    #[test]
    fn flat_files_complete_with_file_kind() {
        let (state, uri) = make_template_state("");
        store_index(
            &state,
            &[
                ("index.html", "file:///project/tpl/index.html"),
                ("about.html", "file:///project/tpl/about.html"),
            ],
        );

        let resp = completion(&state, &uri, Position::new(3, 41), true);
        let items = match resp.unwrap() {
            CompletionResponse::List(l) => l.items,
            CompletionResponse::Array(a) => a,
        };
        assert_eq!(items.len(), 2);
        let kinds: Vec<_> = items.iter().map(|i| i.kind).collect();
        assert!(kinds.iter().all(|k| *k == Some(CompletionItemKind::FILE)));
    }

    #[test]
    fn directory_items_have_folder_kind_and_incomplete_list() {
        let (state, uri) = make_template_state("");
        store_index(
            &state,
            &[
                ("admin/index.html", "file:///project/tpl/admin/index.html"),
                ("admin/users.html", "file:///project/tpl/admin/users.html"),
                ("index.html", "file:///project/tpl/index.html"),
            ],
        );

        let resp = completion(&state, &uri, Position::new(3, 41), true).unwrap();
        let list = match resp {
            CompletionResponse::List(l) => l,
            _ => panic!("expected list"),
        };
        assert!(
            list.is_incomplete,
            "must be incomplete when directories present"
        );
        let folder_items: Vec<_> = list
            .items
            .iter()
            .filter(|i| i.kind == Some(CompletionItemKind::FOLDER))
            .collect();
        assert_eq!(folder_items.len(), 1, "admin/ deduped to one entry");
        assert_eq!(folder_items[0].label, "admin/");
    }

    #[test]
    fn prefix_filters_to_next_level() {
        use crate::state::TemplateRef;
        let uri: Uri = "file:///project/app/main.py".parse().unwrap();
        let tpl_range = Range {
            start: Position::new(3, 40),
            end: Position::new(3, 55),
        };
        let mut facts = FileFacts::new(uri.clone());
        // User has typed "admin/" so TemplateRef.path = "admin/"
        facts.templates.push(TemplateRef {
            path: "admin/".to_owned(),
            range: tpl_range,
            env_var: None,
        });
        let state = crate::state::WorkspaceState::new(ResolvedConfig::default_for_root(
            std::path::PathBuf::from("/project"),
        ));
        state.file_facts.insert(uri.clone(), facts);
        store_index(
            &state,
            &[
                ("admin/index.html", "file:///project/tpl/admin/index.html"),
                ("admin/users.html", "file:///project/tpl/admin/users.html"),
                ("index.html", "file:///project/tpl/index.html"), // does NOT start with "admin/"
            ],
        );

        let resp = completion(&state, &uri, Position::new(3, 46), true).unwrap();
        let list = match resp {
            CompletionResponse::List(l) => l,
            _ => panic!("expected list"),
        };
        assert_eq!(list.items.len(), 2, "only admin/ entries");
        let labels: Vec<&str> = list.items.iter().map(|i| i.label.as_str()).collect();
        assert!(labels.contains(&"admin/index.html"));
        assert!(labels.contains(&"admin/users.html"));
        assert!(!list.is_incomplete, "no dirs at this level → complete");
    }

    #[test]
    fn empty_index_returns_none() {
        let (state, uri) = make_template_state("");
        use crate::state::Linked;
        state.linked.store(Arc::new(Linked::default()));

        let resp = completion(&state, &uri, Position::new(3, 41), true);
        assert!(resp.is_none(), "no completion when index empty");
    }

    #[test]
    fn cursor_outside_template_string_returns_none() {
        let (state, uri) = make_template_state("");
        store_index(&state, &[("index.html", "file:///project/tpl/index.html")]);

        // Cursor is on a completely different line
        let resp = completion(&state, &uri, Position::new(10, 0), true);
        assert!(resp.is_none());
    }

    #[test]
    fn cursor_at_exclusive_end_of_string_node_returns_none() {
        // tpl_range = (3, 40)..(3, 52): tree-sitter exclusive end is col 52 (one past closing quote).
        // A cursor at col 52 is on the character AFTER the closing quote — must NOT trigger.
        let (state, uri) = make_template_state("");
        store_index(&state, &[("index.html", "file:///project/tpl/index.html")]);

        let resp = completion(&state, &uri, Position::new(3, 52), true);
        assert!(
            resp.is_none(),
            "col 52 is past the closing quote — must not trigger completion"
        );
    }

    #[test]
    fn text_edit_range_excludes_quotes() {
        use crate::state::TemplateRef;
        let uri: Uri = "file:///project/app/main.py".parse().unwrap();
        // String range: `"index.html"` starts at col 40, ends at col 52
        let tpl_range = Range {
            start: Position::new(3, 40),
            end: Position::new(3, 52),
        };
        let mut facts = FileFacts::new(uri.clone());
        facts.templates.push(TemplateRef {
            path: "".to_owned(),
            range: tpl_range,
            env_var: None,
        });
        let state = crate::state::WorkspaceState::new(ResolvedConfig::default_for_root(
            std::path::PathBuf::from("/project"),
        ));
        state.file_facts.insert(uri.clone(), facts);
        store_index(&state, &[("index.html", "file:///project/tpl/index.html")]);

        let resp = completion(&state, &uri, Position::new(3, 41), true).unwrap();
        let items = match resp {
            CompletionResponse::List(l) => l.items,
            CompletionResponse::Array(a) => a,
        };
        let edit = match &items[0].text_edit {
            Some(CompletionTextEdit::Edit(e)) => e,
            _ => panic!("expected text edit"),
        };
        // Replace range should be col 41..51 (content between quotes)
        assert_eq!(edit.range.start.character, 41, "start after opening quote");
        assert_eq!(edit.range.end.character, 51, "end before closing quote");
    }

    #[test]
    fn url_for_completion_returns_all_route_names() {
        let uri: Uri = "file:///app/views.py".parse().unwrap();
        let name_range = Range {
            start: Position::new(0, 20),
            end: Position::new(0, 20),
        };
        let mut facts = FileFacts::new(uri.clone());
        facts.url_for_sites.push(UrlForSite {
            name: String::new(),
            kwarg_names: vec![],
            has_splat_kwargs: false,
            range: Range::default(),
            name_range: Some(name_range),
        });

        let state = crate::state::WorkspaceState::new(ResolvedConfig::default_for_root(
            std::path::PathBuf::from("/project"),
        ));
        state.file_facts.insert(uri.clone(), facts);

        let mut linked = Linked::default();
        let (id1, r1) = make_route("list_items", "/items", Method::Get, "file:///app.py");
        let (id2, r2) = make_route("create_item", "/items", Method::Post, "file:///app.py");
        linked.route_index.insert(id1.clone(), vec![r1]);
        linked.route_index.insert(id2.clone(), vec![r2]);
        linked
            .route_names
            .insert("list_items".to_owned(), vec![id1]);
        linked
            .route_names
            .insert("create_item".to_owned(), vec![id2]);
        state.linked.store(Arc::new(linked));

        let resp = completion(&state, &uri, Position::new(0, 20), true).unwrap();
        let items = match resp {
            CompletionResponse::List(l) => l.items,
            CompletionResponse::Array(a) => a,
        };

        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert!(
            labels.contains(&"list_items"),
            "GET route name should appear"
        );
        assert!(
            labels.contains(&"create_item"),
            "POST route name should appear"
        );

        let item = items.iter().find(|i| i.label == "list_items").unwrap();
        if let Some(CompletionTextEdit::Edit(edit)) = &item.text_edit {
            assert_eq!(edit.range, name_range);
            assert_eq!(edit.new_text, "list_items");
        } else {
            panic!("expected a TextEdit for list_items");
        }
    }

    // ── Snippet gating and snippet completions (L3) ───────────────────────────

    fn client_state() -> (Arc<crate::state::WorkspaceState>, Uri, Range) {
        let uri: Uri = "file:///tests/test_routes.py".parse().unwrap();
        let path_range = Range {
            start: Position::new(3, 14),
            end: Position::new(3, 16),
        };
        let mut facts = FileFacts::new(uri.clone());
        facts.client_calls.push(ClientCall {
            fixture_name: "client".to_owned(),
            method: Method::Get,
            path: String::new(),
            is_prefix: false,
            path_depth: None,
            fstring_segments: None,
            range: Range::default(),
            path_range,
        });
        let state = crate::state::WorkspaceState::new(ResolvedConfig::default_for_root(
            std::path::PathBuf::from("/tmp"),
        ));
        state.file_facts.insert(uri.clone(), facts);
        let mut linked = Linked::default();
        let (id, r) = make_route("get_item", "/items/{id}", Method::Get, "file:///app.py");
        linked.route_index.insert(id, vec![r]);
        state.linked.store(Arc::new(linked));
        (state, uri, path_range)
    }

    #[test]
    fn no_snippet_items_without_client_support() {
        let (state, uri, _) = client_state();
        let resp = completion(&state, &uri, Position::new(3, 14), false).unwrap();
        let items = match resp {
            CompletionResponse::List(l) => l.items,
            CompletionResponse::Array(a) => a,
        };
        for item in &items {
            assert_eq!(item.insert_text_format, Some(InsertTextFormat::PLAIN_TEXT));
            if let Some(CompletionTextEdit::Edit(e)) = &item.text_edit {
                assert_eq!(e.new_text, "/items/{id}", "must insert the plain path");
            }
        }
    }

    fn snippet_state(src: &str) -> (Arc<crate::state::WorkspaceState>, Uri) {
        let uri: Uri = "file:///app/views.py".parse().unwrap();
        let mut facts = FileFacts::new(uri.clone());
        facts.routers.push(crate::state::RouterDecl {
            name: "api".to_owned(),
            ..Default::default()
        });
        let state = crate::state::WorkspaceState::new(ResolvedConfig::default_for_root(
            std::path::PathBuf::from("/project"),
        ));
        state.file_facts.insert(uri.clone(), facts);
        state.file_sources.insert(uri.clone(), src.to_owned());
        state
            .parse_trees
            .insert(uri.clone(), crate::parsing::parse_file(src.as_bytes()));
        let mut linked = Linked::default();
        let (id, mut r) = make_route("get_item", "/items/{id}", Method::Get, "file:///app.py");
        r.path_params = vec![crate::state::PathParam {
            name: "id".to_owned(),
            converter: crate::state::PathConverter::Int,
        }];
        linked
            .route_names
            .insert("get_item".to_owned(), vec![id.clone()]);
        linked.route_index.insert(id, vec![r]);
        state.linked.store(Arc::new(linked));
        (state, uri)
    }

    fn snippet_items(
        state: &crate::state::WorkspaceState,
        uri: &Uri,
        pos: Position,
    ) -> Vec<CompletionItem> {
        match completion(state, uri, pos, true) {
            Some(CompletionResponse::List(l)) => l.items,
            Some(CompletionResponse::Array(a)) => a,
            None => vec![],
        }
    }

    const IMPORT: &str = "from fastapi import APIRouter\n";

    #[test]
    fn route_stub_snippet_uses_declared_router() {
        let (state, uri) = snippet_state(&format!("{IMPORT}rou"));
        let items = snippet_items(&state, &uri, Position::new(1, 3));
        let item = items
            .iter()
            .find(|i| i.label == "route")
            .expect("route stub");
        let Some(CompletionTextEdit::Edit(e)) = &item.text_edit else {
            panic!("expected edit")
        };
        assert_eq!(
            e.new_text,
            "@api.get(\"/$1\")\nasync def ${2:handler}($3):\n    $0"
        );
        assert_eq!(e.range.start, Position::new(1, 0));
        assert_eq!(item.insert_text_format, Some(InsertTextFormat::SNIPPET));
        // Blank position (manual trigger): stub offered, url_for needs a prefix.
        let blank = snippet_items(&state, &uri, Position::new(1, 0));
        assert!(blank.iter().any(|i| i.label == "route"));
        assert!(blank.iter().all(|i| !i.label.starts_with("url_for")));
        assert!(completion(&state, &uri, Position::new(1, 3), false).is_none());
    }

    #[test]
    fn depends_and_url_for_snippets() {
        let (state, uri) = snippet_state(&format!("{IMPORT}x = Dep\ny = url_f"));
        let dep = snippet_items(&state, &uri, Position::new(1, 7));
        assert!(dep.iter().any(|i| matches!(&i.text_edit,
            Some(CompletionTextEdit::Edit(e)) if e.new_text == "Depends(${1:dep})")));
        let url = snippet_items(&state, &uri, Position::new(2, 9));
        let item = url
            .iter()
            .find(|i| i.label == "url_for(\"get_item\")")
            .expect("url_for item");
        let Some(CompletionTextEdit::Edit(e)) = &item.text_edit else {
            panic!("expected edit")
        };
        assert_eq!(e.new_text, "url_for(\"get_item\", id=${1:id})");
        assert_eq!(e.range.start, Position::new(2, 4));
    }

    #[test]
    fn no_snippets_inside_comments_or_strings() {
        // (source, cursor line, cursor column)
        let cases: &[(&str, u32, u32)] = &[
            ("# rou", 1, 5),
            ("x = 1  # Dep", 1, 12),
            ("x = \"", 1, 5),
            ("x = \"rou", 1, 8),
            ("x = 'url_f", 1, 10),
            ("x = \"rou\"", 1, 8),
            ("x = \"\"\"\nrou\n\"\"\"", 2, 3),
            ("x = f\"{a} rou\"", 1, 13),
        ];
        for (body, line, col) in cases {
            let (state, uri) = snippet_state(&format!("{IMPORT}{body}"));
            let items = snippet_items(&state, &uri, Position::new(*line, *col));
            assert!(items.is_empty(), "{body:?} offered {} items", items.len());
        }
        // Plain code after strings and comments still completes.
        let (state, uri) = snippet_state(&format!("{IMPORT}x = f\"{{a}}\"\ny = 1  # c\nz = Dep"));
        assert!(
            snippet_items(&state, &uri, Position::new(3, 7))
                .iter()
                .any(|i| i.label == "Depends")
        );
    }

    #[test]
    fn no_snippets_without_fastapi_or_starlette_import() {
        for src in [
            "rou",
            "import os\nfrom app.routers import api\nrou",
            "from . import fastapi\nrou",
            "from fastapi_utils import x\nrou",
        ] {
            let (state, uri) = snippet_state(src);
            let last = src.lines().count() as u32 - 1;
            assert!(
                snippet_items(&state, &uri, Position::new(last, 3)).is_empty(),
                "{src:?}"
            );
        }
        for src in [
            "import fastapi\nrou",
            "import os, fastapi.routing as r\nrou",
            "from starlette.routing import Route\nrou",
            "def f():\n    from fastapi import Depends\nrou",
        ] {
            let (state, uri) = snippet_state(src);
            let last = src.lines().count() as u32 - 1;
            assert!(
                !snippet_items(&state, &uri, Position::new(last, 3)).is_empty(),
                "{src:?}"
            );
        }
    }

    // ── Env key completion while typing ───────────────────────────────────────

    fn env_state(src: &str) -> (Arc<crate::state::WorkspaceState>, Uri) {
        let uri: Uri = "file:///app/main.py".parse().unwrap();
        let state = crate::state::WorkspaceState::new(ResolvedConfig::default_for_root(
            std::path::PathBuf::from("/project"),
        ));
        let tree = crate::parsing::parse_file(src.as_bytes());
        let mut facts = FileFacts::new(uri.clone());
        crate::parsing::env::extract(src.as_bytes(), &tree, &mut facts, state.get_encoding());
        state.file_facts.insert(uri.clone(), facts);
        state.file_sources.insert(uri.clone(), src.to_owned());
        state.parse_trees.insert(uri.clone(), tree);
        let mut linked = Linked::default();
        for k in ["APP_ENV", "APP_PORT"] {
            linked.env_index.insert(
                k.to_owned(),
                crate::state::EnvEntry {
                    value: "v".to_owned(),
                    locations: vec![],
                    from_process_env: false,
                },
            );
        }
        state.linked.store(Arc::new(linked));
        (state, uri)
    }

    /// Completion at the end of `needle` (first occurrence, or just before its end when
    /// `back` > 0 chars) on the last line; returns sorted labels and the edit range.
    fn env_complete(src: &str, needle: &str, back: usize) -> (Vec<String>, Option<Range>) {
        let (state, uri) = env_state(src);
        let line_idx = src.lines().count() as u32 - 1;
        let line = src.lines().last().unwrap();
        let at = line.rfind(needle).unwrap() + needle.len() - back;
        let col = match state.get_encoding() {
            crate::offset::Encoding::Utf8 => at as u32,
            crate::offset::Encoding::Utf16 => line[..at].encode_utf16().count() as u32,
        };
        let items = snippet_items(&state, &uri, Position::new(line_idx, col));
        let range = items.first().and_then(|i| match &i.text_edit {
            Some(CompletionTextEdit::Edit(e)) => Some(e.range),
            _ => None,
        });
        let mut labels: Vec<String> = items.into_iter().map(|i| i.label).collect();
        labels.sort();
        (labels, range)
    }

    #[test]
    fn env_completes_inside_unterminated_strings() {
        for line in [
            "x = os.environ[\"APP_E",
            "x = os.environ['APP_E",
            "x = os.getenv(\"APP_E",
            "x = os.environ.get('APP_E",
            "x = environ[\"APP_E",
        ] {
            let src = format!("import os\n{line}");
            let (labels, range) = env_complete(&src, "APP_E", 0);
            assert_eq!(labels, ["APP_ENV", "APP_PORT"], "{line:?}");
            let r = range.unwrap();
            let w = line.len() as u32;
            assert_eq!((r.start.character, r.end.character), (w - 5, w), "{line:?}");
        }
    }

    #[test]
    fn env_completes_in_terminated_string_with_cursor_inside() {
        for line in [
            "x = os.environ[\"APP_E\"]",
            "x = os.getenv('APP_E')",
            "x = os.environ.get(\"APP_E\")",
        ] {
            let src = format!("import os\n{line}");
            let (labels, range) = env_complete(&src, "APP_E", 0);
            assert_eq!(labels, ["APP_ENV", "APP_PORT"], "{line:?}");
            let r = range.unwrap();
            assert_eq!(r.end.character - r.start.character, 5, "{line:?}");
        }
    }

    #[test]
    fn env_completes_unterminated_with_non_ascii_before_string() {
        let src = "import os\ns = '😀é'; x = os.environ[\"APP_E";
        let (state, _) = env_state(src);
        let (labels, range) = env_complete(src, "APP_E", 0);
        assert_eq!(labels, ["APP_ENV", "APP_PORT"]);
        let r = range.unwrap();
        let line = src.lines().last().unwrap();
        let units = |s: &str| match state.get_encoding() {
            crate::offset::Encoding::Utf8 => s.len() as u32,
            crate::offset::Encoding::Utf16 => s.encode_utf16().count() as u32,
        };
        assert_eq!(r.end.character, units(line));
        assert_eq!(r.start.character, units(line) - 5);
    }

    #[test]
    fn no_env_completion_in_comment_or_unrelated_string() {
        for line in [
            "x = 1  # os.environ[\"APP_E",
            "x = os.environ[\"APP_E\"]  # \"APP_E",
            "x = print(\"APP_E",
            "x = 'APP_E",
            "x = notenviron[\"APP_E",
        ] {
            let src = format!("import os\n{line}");
            let (labels, _) = env_complete(&src, "APP_E", 0);
            assert!(labels.is_empty(), "{line:?}: {labels:?}");
        }
    }
}
