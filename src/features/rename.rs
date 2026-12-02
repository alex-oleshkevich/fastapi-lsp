use std::collections::HashMap;

use tower_lsp_server::ls_types::{
    Position, PrepareRenameResponse, Range, TextEdit, Uri, WorkspaceEdit,
};

use super::linked_editing::{contains_incl, is_word, param_group_at, source, string_content_range};
use crate::offset::{Encoding, offset_to_position, position_to_offset};
use crate::state::{NodeId, WorkspaceState};

const PYTHON_KEYWORDS: &[&str] = &[
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
    "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import",
    "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
    "with", "yield",
];

/// Workspace-wide `name -> definitions` index mirroring the linker's resolution rule:
/// same file first, then a unique workspace match; ambiguous names resolve to nothing.
pub(super) struct DepIndex(HashMap<String, Vec<NodeId>>);

impl DepIndex {
    pub(super) fn from_state(state: &WorkspaceState) -> Self {
        let mut map: HashMap<String, Vec<NodeId>> = HashMap::new();
        for entry in state.file_facts.iter() {
            for def in &entry.value().dep_defs {
                map.entry(def.name.clone())
                    .or_default()
                    .push(def.node_id.clone());
            }
        }
        Self(map)
    }

    pub(super) fn resolve(&self, name: &str, file: &Uri) -> Option<NodeId> {
        let candidates = self.0.get(name)?;
        let mut local = candidates.iter().filter(|id| &id.uri == file);
        if let (Some(id), None) = (local.next(), local.next()) {
            return Some(id.clone());
        }
        match candidates.as_slice() {
            [only] => Some(only.clone()),
            _ => None,
        }
    }
}

/// Range of the dependency name inside a `Depends(...)` expression (after the opening paren).
pub(super) fn dep_name_range(src: &str, expr: Range, name: &str, enc: Encoding) -> Option<Range> {
    let bytes = src.as_bytes();
    let start = position_to_offset(bytes, expr.start, enc);
    let end = position_to_offset(bytes, expr.end, enc);
    let text = src.get(start..end)?;
    let search_from = text.find('(').map_or(0, |i| i + 1);
    let mut from = search_from;
    while let Some(found) = text[from..].find(name) {
        let at = from + found;
        let after = at + name.len();
        let before_ok = text[..at]
            .chars()
            .next_back()
            .is_none_or(|c| !(c.is_alphanumeric() || c == '_' || c == '.'));
        let after_ok = text[after..]
            .chars()
            .next()
            .is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
        if before_ok && after_ok {
            return Some(Range {
                start: offset_to_position(bytes, start + at, enc),
                end: offset_to_position(bytes, start + after, enc),
            });
        }
        from = after;
    }
    None
}

enum Kind {
    RouteName,
    PathParam {
        handler_range: Range,
        path_sites: Vec<Range>,
        param: Range,
    },
}

struct Target {
    kind: Kind,
    name: String,
    range: Range,
}

pub fn prepare_rename(
    state: &WorkspaceState,
    uri: &Uri,
    pos: Position,
    enc: Encoding,
) -> Option<PrepareRenameResponse> {
    let target = target_at(state, uri, pos, enc)?;
    if let Kind::PathParam { handler_range, .. } = &target.kind
        && dependency_binding(state, uri, *handler_range, &target.name).is_some()
    {
        return None;
    }
    Some(PrepareRenameResponse::RangeWithPlaceholder {
        range: target.range,
        placeholder: target.name,
    })
}

pub fn rename(
    state: &WorkspaceState,
    uri: &Uri,
    pos: Position,
    new_name: &str,
    enc: Encoding,
) -> Result<Option<WorkspaceEdit>, String> {
    let Some(target) = target_at(state, uri, pos, enc) else {
        return Ok(None);
    };
    if new_name == target.name {
        return Ok(None);
    }
    let changes = match target.kind {
        Kind::RouteName => rename_route_name(state, &target.name, new_name, enc)?,
        Kind::PathParam {
            handler_range,
            path_sites,
            param,
        } => rename_path_param(
            state,
            uri,
            &target.name,
            new_name,
            handler_range,
            path_sites,
            param,
            enc,
        )?,
    };
    Ok(Some(WorkspaceEdit {
        changes: Some(changes),
        ..Default::default()
    }))
}

type Changes = HashMap<Uri, Vec<TextEdit>>;

fn push_edit(changes: &mut Changes, uri: &Uri, range: Range, new_text: &str) {
    let edits = changes.entry(uri.clone()).or_default();
    if !edits.iter().any(|e| e.range == range) {
        edits.push(TextEdit {
            range,
            new_text: new_text.to_owned(),
        });
    }
}

fn check_identifier(new_name: &str) -> Result<(), String> {
    if !is_word(new_name) || PYTHON_KEYWORDS.contains(&new_name) {
        return Err(format!("`{new_name}` is not a valid Python identifier"));
    }
    Ok(())
}

// ── Target resolution ────────────────────────────────────────────────────────

fn target_at(state: &WorkspaceState, uri: &Uri, pos: Position, enc: Encoding) -> Option<Target> {
    let src = source(state, uri).unwrap_or_default();

    if let Some((name, range)) = route_name_at(state, uri, &src, pos, enc) {
        return Some(Target {
            kind: Kind::RouteName,
            name,
            range,
        });
    }
    if let Some(group) = param_group_at(state, uri, &src, pos, enc) {
        return Some(Target {
            kind: Kind::PathParam {
                handler_range: group.handler_range,
                path_sites: group.path_sites,
                param: group.param,
            },
            name: group.name,
            range: group.focus,
        });
    }
    None
}

/// A route name string under the cursor: `name="..."` in a decorator, a python
/// `url_for`/`url_path_for` literal, or a `url_for` literal in a template.
pub(super) fn route_name_at(
    state: &WorkspaceState,
    uri: &Uri,
    src: &str,
    pos: Position,
    enc: Encoding,
) -> Option<(String, Range)> {
    if let Some(sites) = state.template_facts.get(uri) {
        for site in sites.iter() {
            if contains_incl(site.string_range, pos) {
                return Some((site.name.clone(), site.string_range));
            }
        }
    }
    let facts = state.file_facts.get(uri)?;
    for route in &facts.routes {
        if let (Some(name), Some(range)) = (&route.route_name, route.route_name_range)
            && !name.is_empty()
            && let Some(content) = string_content_range(src, range, enc)
            && contains_incl(content, pos)
        {
            return Some((name.clone(), content));
        }
    }
    for site in &facts.url_for_sites {
        if let Some(range) = site.name_range
            && contains_incl(range, pos)
        {
            return Some((site.name.clone(), range));
        }
    }
    None
}

// ── Route names ──────────────────────────────────────────────────────────────

fn rename_route_name(
    state: &WorkspaceState,
    old: &str,
    new_name: &str,
    enc: Encoding,
) -> Result<Changes, String> {
    if new_name.is_empty()
        || new_name
            .chars()
            .any(|c| matches!(c, '"' | '\'' | '\\') || c.is_control())
    {
        return Err("route names must be non-empty and contain no quotes or backslashes".into());
    }
    if state.linked.load().route_names.contains_key(new_name) {
        return Err(format!("a route named `{new_name}` already exists"));
    }

    struct FileSites {
        uri: Uri,
        decls: Vec<Range>,
        url_for: Vec<Range>,
    }
    let files: Vec<FileSites> = state
        .file_facts
        .iter()
        .filter_map(|entry| {
            let facts = entry.value();
            let decls: Vec<Range> = facts
                .routes
                .iter()
                .filter(|r| r.route_name.as_deref() == Some(old))
                .filter_map(|r| r.route_name_range)
                .collect();
            let url_for: Vec<Range> = facts
                .url_for_sites
                .iter()
                .filter(|s| s.name == old)
                .filter_map(|s| s.name_range)
                .collect();
            (!decls.is_empty() || !url_for.is_empty()).then(|| FileSites {
                uri: facts.uri.clone(),
                decls,
                url_for,
            })
        })
        .collect();

    let mut changes = Changes::new();
    let mut declared = false;
    for file in &files {
        if !file.decls.is_empty() {
            let src = source(state, &file.uri).unwrap_or_default();
            for range in &file.decls {
                if let Some(content) = string_content_range(&src, *range, enc) {
                    push_edit(&mut changes, &file.uri, content, new_name);
                    declared = true;
                }
            }
        }
        for range in &file.url_for {
            push_edit(&mut changes, &file.uri, *range, new_name);
        }
    }
    if !declared {
        return Err(format!(
            "route `{old}` has no literal `name=`; rename the handler function instead"
        ));
    }
    for entry in state.template_facts.iter() {
        for site in entry.value().iter().filter(|s| s.name == old) {
            push_edit(&mut changes, entry.key(), site.string_range, new_name);
        }
    }
    Ok(changes)
}

// ── Path parameters ──────────────────────────────────────────────────────────

/// A dependency (transitively) bound by any route served by the handler at
/// `handler_range` whose signature declares a parameter named `old`. That parameter
/// receives the path value, so renaming only the handler's side would change it.
fn dependency_binding(
    state: &WorkspaceState,
    uri: &Uri,
    handler_range: Range,
    old: &str,
) -> Option<String> {
    let linked = state.linked.load();
    let mut seen = std::collections::HashSet::new();
    let mut found: Option<String> = None;
    for record in linked
        .route_index
        .values()
        .flatten()
        .filter(|r| r.handler.uri == *uri && r.handler.range == handler_range)
    {
        let func = crate::linking::handler_func_name(record);
        let mut queue: std::collections::VecDeque<String> =
            record.dependencies.iter().cloned().collect();
        if let Some(deps) = linked.sig_deps_map.get(func) {
            queue.extend(deps.iter().cloned());
        }
        if let Some(types) = linked.plain_typed_params.get(func) {
            queue.extend(
                types
                    .iter()
                    .filter_map(|t| linked.dep_type_aliases.get(t).cloned()),
            );
        }
        while let Some(dep) = queue.pop_front() {
            if !seen.insert(dep.clone()) {
                continue;
            }
            if linked
                .dep_params
                .get(&dep)
                .is_some_and(|params| params.iter().any(|p| p == old))
                && found.as_ref().is_none_or(|f| dep < *f)
            {
                found = Some(dep.clone());
            }
            if let Some(nested) = linked.sig_deps_map.get(&dep) {
                queue.extend(nested.iter().cloned());
            }
        }
    }
    found
}

#[allow(clippy::too_many_arguments)]
fn rename_path_param(
    state: &WorkspaceState,
    uri: &Uri,
    old: &str,
    new_name: &str,
    handler_range: Range,
    path_sites: Vec<Range>,
    param: Range,
    enc: Encoding,
) -> Result<Changes, String> {
    check_identifier(new_name)?;
    if let Some(dep) = dependency_binding(state, uri, handler_range, old) {
        return Err(format!(
            "dependency `{dep}` also binds `{old}` from the path; renaming only the handler would turn it into a query parameter"
        ));
    }
    let src = source(state, uri).ok_or("document text is not available")?;
    {
        let facts = state.file_facts.get(uri).ok_or("document is not indexed")?;
        for route in facts
            .routes
            .iter()
            .filter(|r| r.handler_range == handler_range)
        {
            if route.handler_params.iter().any(|p| p == new_name)
                || super::linked_editing::path_param_sites(&src, route, enc)
                    .iter()
                    .any(|(n, _)| n == new_name)
            {
                return Err(format!(
                    "`{new_name}` already names a parameter of this handler"
                ));
            }
        }
    }
    let tree = state
        .parse_trees
        .get(uri)
        .map(|t| t.clone())
        .ok_or("syntax tree is not available")?;
    let body_edits =
        super::code_actions::param_rename_edits(&src, &tree, handler_range, old, new_name, enc)
            .ok_or_else(|| {
                format!(
                    "cannot safely rename `{old}` inside the handler: its body shadows or rebinds `{old}` (assignment, comprehension, nested scope), already uses `{new_name}`, or has syntax errors"
                )
            })?;
    let kwarg_edits = url_for_keyword_edits(state, uri, handler_range, old, new_name, enc)?;

    let mut changes = kwarg_edits;
    for range in path_sites {
        push_edit(&mut changes, uri, range, new_name);
    }
    push_edit(&mut changes, uri, param, new_name);
    for edit in body_edits {
        push_edit(&mut changes, uri, edit.range, &edit.new_text);
    }
    Ok(changes)
}

// ── Path parameter keyword arguments ─────────────────────────────────────────

/// Start/end byte offsets of every top-level `name=` keyword in the call whose first
/// argument literal ends at `from` (the string content end). Scanning stops at the call's
/// closing parenthesis.
fn keyword_arg_offsets(text: &str, from: usize, name: &str, python: bool) -> Vec<(usize, usize)> {
    let b = text.as_bytes();
    let mut out = vec![];
    let mut i = from;
    if matches!(b.get(i), Some(b'"' | b'\'')) {
        i += 1;
    }
    let mut depth = 0usize;
    // Last significant byte; the name literal counts as a preceding argument.
    let mut prev = b',';
    while i < b.len() {
        let c = b[i];
        match c {
            b'"' | b'\'' => {
                i += 1;
                while i < b.len() && b[i] != c {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
                i += 1;
                prev = c;
            }
            b'#' if python => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'(' | b'[' | b'{' => {
                depth += 1;
                prev = c;
                i += 1;
            }
            b')' | b']' | b'}' => {
                if depth == 0 {
                    break;
                }
                depth -= 1;
                prev = c;
                i += 1;
            }
            c if c.is_ascii_alphabetic() || c == b'_' => {
                let mut j = i;
                while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                    j += 1;
                }
                if depth == 0 && prev == b',' && &text[i..j] == name {
                    let mut k = j;
                    while k < b.len() && b[k].is_ascii_whitespace() {
                        k += 1;
                    }
                    if b.get(k) == Some(&b'=') && b.get(k + 1) != Some(&b'=') {
                        out.push((i, j));
                    }
                }
                prev = b'a';
                i = j;
            }
            c => {
                if !c.is_ascii_whitespace() {
                    prev = c;
                }
                i += 1;
            }
        }
    }
    out
}

struct KeywordRename<'a> {
    old: &'a str,
    new_name: &'a str,
    enc: Encoding,
}

impl KeywordRename<'_> {
    fn push(&self, changes: &mut Changes, uri: &Uri, text: &str, name_end: Position, python: bool) {
        let bytes = text.as_bytes();
        let from = position_to_offset(bytes, name_end, self.enc);
        for (s, e) in keyword_arg_offsets(text, from, self.old, python) {
            let range = Range {
                start: offset_to_position(bytes, s, self.enc),
                end: offset_to_position(bytes, e, self.enc),
            };
            push_edit(changes, uri, range, self.new_name);
        }
    }
}

/// Text of a template: the open document if any, else the file on disk.
fn template_text(state: &WorkspaceState, uri: &Uri) -> Option<String> {
    source(state, uri).or_else(|| std::fs::read_to_string(crate::uri::uri_to_path(uri)?).ok())
}

/// Edits for the `old=` keyword of every `url_for`/`url_path_for` call (Python and
/// template) that targets a route of this handler. Refuses when a call names a route
/// shared with another handler, since its keyword cannot be proven to be ours.
fn url_for_keyword_edits(
    state: &WorkspaceState,
    uri: &Uri,
    handler_range: Range,
    old: &str,
    new_name: &str,
    enc: Encoding,
) -> Result<Changes, String> {
    let mut bases: Vec<String> = vec![];
    if let Some(facts) = state.file_facts.get(uri) {
        for route in facts
            .routes
            .iter()
            .filter(|r| r.handler_range == handler_range)
        {
            for method in &route.methods {
                bases.push(crate::state::RouteId::new(uri, &route.handler_name, method).0);
            }
        }
    }
    let owned = |id: &crate::state::RouteId| {
        bases.iter().any(|b| {
            id.0 == *b
                || id
                    .0
                    .strip_prefix(b.as_str())
                    .is_some_and(|r| r.starts_with('#'))
        })
    };
    let linked = state.linked.load();
    let mut mine: std::collections::HashSet<&str> = Default::default();
    let mut shared: std::collections::HashSet<&str> = Default::default();
    for (name, ids) in &linked.route_names {
        if ids.iter().all(owned) {
            mine.insert(name);
        } else if ids.iter().any(owned) {
            shared.insert(name);
        }
    }
    let targets = |name: &str| -> Result<bool, String> {
        if shared.contains(name) {
            return Err(format!(
                "route name `{name}` is shared with another route, so its `url_for` calls cannot be updated safely"
            ));
        }
        Ok(mine.contains(name))
    };

    let kw = KeywordRename { old, new_name, enc };
    let mut changes = Changes::new();
    for entry in state.file_facts.iter() {
        let facts = entry.value();
        let mut text: Option<String> = None;
        for site in &facts.url_for_sites {
            let Some(name_range) = site.name_range else {
                continue;
            };
            if !targets(&site.name)? {
                continue;
            }
            let text = text.get_or_insert_with(|| source(state, &facts.uri).unwrap_or_default());
            kw.push(&mut changes, &facts.uri, text, name_range.end, true);
        }
    }
    for entry in state.template_facts.iter() {
        let mut text: Option<String> = None;
        for site in entry.value().iter() {
            if !targets(&site.name)? {
                continue;
            }
            if text.is_none() {
                text = Some(template_text(state, entry.key()).ok_or_else(|| {
                    format!("template `{}` could not be read", entry.key().as_str())
                })?);
            }
            if let Some(text) = &text {
                kw.push(
                    &mut changes,
                    entry.key(),
                    text,
                    site.string_range.end,
                    false,
                );
            }
        }
    }
    Ok(changes)
}

#[cfg(test)]
mod tests {
    use super::super::linked_editing::testing::*;
    use super::*;
    use std::sync::Arc;

    async fn relink(state: &Arc<WorkspaceState>) {
        crate::linking::relink(state).await;
    }

    fn edits_for<'a>(edit: &'a WorkspaceEdit, uri: &Uri) -> &'a Vec<TextEdit> {
        edit.changes
            .as_ref()
            .expect("changes")
            .get(uri)
            .expect("uri edits")
    }

    const APP: &str = "@app.get(\"/u\", name=\"users\")\ndef list_users():\n    return request.url_for(\"users\")\n";

    #[tokio::test]
    async fn rename_route_name_updates_decl_and_url_for_sites() {
        let state = new_state();
        let app = uri("file:///app.py");
        index_python(&state, &app, APP, Encoding::Utf16);
        let other = uri("file:///other.py");
        index_python(
            &state,
            &other,
            "def f(app):\n    return app.url_path_for('users')\n",
            Encoding::Utf16,
        );
        let tpl = uri("file:///t/page.html");
        state.template_facts.insert(
            tpl.clone(),
            crate::parsing::templates::scan_url_for_sites(b"<a href=\"{{ url_for('users') }}\">"),
        );
        relink(&state).await;

        let pos = pos_of(APP, "users\")\ndef", 1);
        let prep = prepare_rename(&state, &app, pos, Encoding::Utf16).expect("prepare");
        match prep {
            PrepareRenameResponse::RangeWithPlaceholder { placeholder, range } => {
                assert_eq!(placeholder, "users");
                assert_eq!(range.start, Position::new(0, 21));
                assert_eq!(range.end, Position::new(0, 26));
            }
            other => panic!("unexpected {other:?}"),
        }

        let edit = rename(&state, &app, pos, "all_users", Encoding::Utf16)
            .expect("ok")
            .expect("edit");
        assert_eq!(edits_for(&edit, &app).len(), 2);
        assert_eq!(edits_for(&edit, &other).len(), 1);
        assert_eq!(edits_for(&edit, &tpl).len(), 1);
        assert!(
            edits_for(&edit, &app)
                .iter()
                .all(|e| e.new_text == "all_users")
        );
    }

    #[tokio::test]
    async fn rename_route_name_from_url_for_site() {
        let state = new_state();
        let app = uri("file:///app.py");
        index_python(&state, &app, APP, Encoding::Utf16);
        relink(&state).await;
        let pos = pos_of(APP, "url_for(\"users", 11);
        let edit = rename(&state, &app, pos, "x", Encoding::Utf16)
            .expect("ok")
            .expect("edit");
        assert_eq!(edits_for(&edit, &app).len(), 2);
    }

    #[tokio::test]
    async fn rename_route_name_rejects_quotes_and_existing_names() {
        let state = new_state();
        let app = uri("file:///app.py");
        let src = "@app.get(\"/u\", name=\"users\")\ndef a():\n    pass\n@app.get(\"/v\", name=\"other\")\ndef b():\n    pass\n";
        index_python(&state, &app, src, Encoding::Utf16);
        relink(&state).await;
        let pos = pos_of(src, "users", 1);
        assert!(rename(&state, &app, pos, "a\"b", Encoding::Utf16).is_err());
        assert!(rename(&state, &app, pos, "", Encoding::Utf16).is_err());
        assert!(rename(&state, &app, pos, "other", Encoding::Utf16).is_err());
    }

    const PARAM_SRC: &str =
        "@app.get(\"/items/{item_id}\")\ndef read(item_id: int, other: str):\n    return item_id\n";

    #[tokio::test]
    async fn rename_path_param_edits_decorator_and_signature() {
        let state = new_state();
        let app = uri("file:///app.py");
        index_python(&state, &app, PARAM_SRC, Encoding::Utf16);
        relink(&state).await;
        let pos = pos_of(PARAM_SRC, "{item_id}", 3);
        let edit = rename(&state, &app, pos, "pk", Encoding::Utf16)
            .expect("ok")
            .expect("edit");
        let edits = edits_for(&edit, &app);
        assert!(edits.iter().all(|e| e.new_text == "pk"));
        assert!(edits.iter().any(|e| e.range.start == Position::new(0, 18)));
        assert!(edits.iter().any(|e| e.range.start == Position::new(1, 9)));
    }

    #[tokio::test]
    async fn rename_path_param_rejects_conflicts_and_bad_identifiers() {
        let state = new_state();
        let app = uri("file:///app.py");
        index_python(&state, &app, PARAM_SRC, Encoding::Utf16);
        relink(&state).await;
        let pos = pos_of(PARAM_SRC, "{item_id}", 3);
        assert!(rename(&state, &app, pos, "other", Encoding::Utf16).is_err());
        assert!(rename(&state, &app, pos, "not-valid", Encoding::Utf16).is_err());
        assert!(rename(&state, &app, pos, "def", Encoding::Utf16).is_err());
    }

    #[tokio::test]
    async fn dependency_functions_are_left_to_the_python_server() {
        let state = new_state();
        let deps = uri("file:///app/deps.py");
        let main = uri("file:///app/main.py");
        let deps_src = "def get_db():\n    return 1\n";
        let main_src = "from app.deps import get_db\n\n@app.get(\"/\")\ndef h(db = Depends(get_db)):\n    return get_db()\n\napp.dependency_overrides[get_db] = lambda: 2\n";
        index_python(&state, &deps, deps_src, Encoding::Utf16);
        index_python(&state, &main, main_src, Encoding::Utf16);
        relink(&state).await;
        for (u, src, needle, delta) in [
            (&deps, deps_src, "get_db", 2),
            (&main, main_src, "Depends(get_db", 10),
            (&main, main_src, "[get_db", 2),
            (&main, main_src, "get_db()", 2),
        ] {
            let pos = pos_of(src, needle, delta);
            assert!(prepare_rename(&state, u, pos, Encoding::Utf16).is_none());
            assert!(
                rename(&state, u, pos, "get_session", Encoding::Utf16)
                    .expect("ok")
                    .is_none()
            );
        }
    }

    #[tokio::test]
    async fn rename_path_param_refused_when_dependency_binds_it() {
        let state = new_state();
        let app = uri("file:///app.py");
        let src = "def get_item(item_id: int):\n    return item_id\n\n@app.get(\"/items/{item_id}\")\ndef read(item_id: int, it=Depends(get_item)):\n    return item_id\n";
        index_python(&state, &app, src, Encoding::Utf16);
        relink(&state).await;
        let pos = pos_of(src, "{item_id}", 3);
        let err = rename(&state, &app, pos, "iid", Encoding::Utf16).unwrap_err();
        assert!(err.contains("get_item"), "{err}");
        assert!(prepare_rename(&state, &app, pos, Encoding::Utf16).is_none());
    }

    const URL_FOR_APP: &str = "@app.get(\"/items/{item_id}\", name=\"read\")\ndef read(item_id: int):\n    return item_id\n\ndef link(request):\n    a = request.url_for(\"read\", item_id=1)\n    b = request.url_for('read', other=item_id, item_id = f(item_id=2))\n    return request.url_for(\"read\", **{\"item_id\": 3})\n";

    fn apply(src: &str, edits: &[TextEdit]) -> String {
        let mut out = src.to_owned();
        let mut sorted: Vec<_> = edits.iter().collect();
        sorted.sort_by_key(|e| std::cmp::Reverse((e.range.start.line, e.range.start.character)));
        for e in sorted {
            let off = |p: Position| {
                let line_start: usize = out
                    .split_inclusive('\n')
                    .take(p.line as usize)
                    .map(str::len)
                    .sum();
                line_start + p.character as usize
            };
            let (s, end) = (off(e.range.start), off(e.range.end));
            out.replace_range(s..end, &e.new_text);
        }
        out
    }

    #[tokio::test]
    async fn rename_path_param_updates_url_for_keyword_arguments() {
        let state = new_state();
        let app = uri("file:///app.py");
        index_python(&state, &app, URL_FOR_APP, Encoding::Utf16);
        let other = uri("file:///other.py");
        let other_src = "def g(app):\n    return app.url_path_for('read', item_id=7)\n";
        index_python(&state, &other, other_src, Encoding::Utf16);
        let tpl = uri("file:///t/page.html");
        let tpl_src = "<a href=\"{{ url_for('read', item_id=post.id) }}\">{{ url_for('read',\n  item_id = 2) }}";
        state.template_facts.insert(
            tpl.clone(),
            crate::parsing::templates::scan_url_for_sites(tpl_src.as_bytes()),
        );
        state.file_sources.insert(tpl.clone(), tpl_src.to_owned());
        relink(&state).await;

        let pos = pos_of(URL_FOR_APP, "{item_id}", 3);
        let edit = rename(&state, &app, pos, "pk", Encoding::Utf16)
            .expect("ok")
            .expect("edit");
        let new_app = apply(URL_FOR_APP, edits_for(&edit, &app));
        assert!(new_app.contains("/items/{pk}"), "{new_app}");
        assert!(new_app.contains("def read(pk: int)"), "{new_app}");
        assert!(new_app.contains("url_for(\"read\", pk=1)"), "{new_app}");
        assert!(
            new_app.contains("other=item_id, pk = f(item_id=2)"),
            "only top-level keywords change: {new_app}"
        );
        assert!(new_app.contains("**{\"item_id\": 3}"), "{new_app}");
        assert_eq!(
            apply(other_src, edits_for(&edit, &other)),
            "def g(app):\n    return app.url_path_for('read', pk=7)\n"
        );
        assert_eq!(
            apply(tpl_src, edits_for(&edit, &tpl)),
            "<a href=\"{{ url_for('read', pk=post.id) }}\">{{ url_for('read',\n  pk = 2) }}"
        );
    }

    #[tokio::test]
    async fn rename_path_param_refuses_shadowed_parameter_with_precise_error() {
        let state = new_state();
        let app = uri("file:///app.py");
        let src = "@app.get(\"/items/{item_id}\")\ndef read(item_id: int):\n    return [item_id for item_id in range(3)]\n";
        index_python(&state, &app, src, Encoding::Utf16);
        relink(&state).await;
        let err = rename(
            &state,
            &app,
            pos_of(src, "{item_id}", 3),
            "pk",
            Encoding::Utf16,
        )
        .expect_err("shadowed");
        assert!(err.contains("`item_id`") && err.contains("shadow"), "{err}");
        assert!(!err.contains("could not locate"), "{err}");
    }

    #[test]
    fn dep_name_range_skips_dotted_and_substring_matches() {
        let src = "Depends(mod.get_db)";
        let expr = Range {
            start: Position::new(0, 0),
            end: Position::new(0, src.len() as u32),
        };
        assert!(dep_name_range(src, expr, "get_db", Encoding::Utf8).is_none());
        let src2 = "Depends(get_db_x, get_db)";
        let expr2 = Range {
            start: Position::new(0, 0),
            end: Position::new(0, src2.len() as u32),
        };
        let r = dep_name_range(src2, expr2, "get_db", Encoding::Utf8).expect("range");
        assert_eq!(r.start.character, 18);
    }
}
