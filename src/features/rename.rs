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
    Dependency {
        def: NodeId,
        index: DepIndex,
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
    if let Kind::Dependency { def, index } = &target.kind
        && dep_use_ranges(state, &target.name, def, index, enc).is_empty()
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
        Kind::Dependency { def, index } => {
            rename_dependency(state, &target.name, new_name, &def, &index, enc)?
        }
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
    let index = DepIndex::from_state(state);
    let (name, def, range) = dep_at(state, uri, &src, pos, enc, &index)?;
    Some(Target {
        kind: Kind::Dependency { def, index },
        name,
        range,
    })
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

/// A dependency under the cursor: the function definition name, the identifier inside a
/// `Depends(...)`, or a `dependency_overrides` key.
fn dep_at(
    state: &WorkspaceState,
    uri: &Uri,
    src: &str,
    pos: Position,
    enc: Encoding,
    index: &DepIndex,
) -> Option<(String, NodeId, Range)> {
    let facts = state.file_facts.get(uri)?;
    if let Some(def) = facts
        .dep_defs
        .iter()
        .find(|d| contains_incl(d.node_id.range, pos))
    {
        return Some((def.name.clone(), def.node_id.clone(), def.node_id.range));
    }
    for dep_ref in &facts.dep_refs {
        if dep_ref.name.is_empty() || dep_ref.name.contains('.') {
            continue;
        }
        if !contains_incl(dep_ref.range, pos) {
            continue;
        }
        let range = dep_name_range(src, dep_ref.range, &dep_ref.name, enc)?;
        if contains_incl(range, pos) {
            let def = index.resolve(&dep_ref.name, uri)?;
            return Some((dep_ref.name.clone(), def, range));
        }
    }
    for site in &facts.override_sites {
        if !site.name.contains('.') && contains_incl(site.range, pos) {
            let def = index.resolve(&site.name, uri)?;
            return Some((site.name.clone(), def, site.range));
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
            .ok_or("could not locate the handler function")?;

    let mut changes = Changes::new();
    for range in path_sites {
        push_edit(&mut changes, uri, range, new_name);
    }
    push_edit(&mut changes, uri, param, new_name);
    for edit in body_edits {
        push_edit(&mut changes, uri, edit.range, &edit.new_text);
    }
    Ok(changes)
}

// ── Dependencies ─────────────────────────────────────────────────────────────

/// Every `Depends(name)` identifier and `dependency_overrides` key that resolves to `def`.
fn dep_use_ranges(
    state: &WorkspaceState,
    name: &str,
    def: &NodeId,
    index: &DepIndex,
    enc: Encoding,
) -> Vec<(Uri, Range)> {
    struct Candidates {
        uri: Uri,
        refs: Vec<Range>,
        overrides: Vec<Range>,
    }
    let files: Vec<Candidates> = state
        .file_facts
        .iter()
        .filter_map(|entry| {
            let facts = entry.value();
            let refs: Vec<Range> = facts
                .dep_refs
                .iter()
                .filter(|r| r.name == name)
                .map(|r| r.range)
                .collect();
            let overrides: Vec<Range> = facts
                .override_sites
                .iter()
                .filter(|s| s.name == name)
                .map(|s| s.range)
                .collect();
            (!refs.is_empty() || !overrides.is_empty()).then(|| Candidates {
                uri: facts.uri.clone(),
                refs,
                overrides,
            })
        })
        .collect();

    let mut out = vec![];
    for file in files {
        if index.resolve(name, &file.uri).as_ref() != Some(def) {
            continue;
        }
        if !file.refs.is_empty() {
            let src = source(state, &file.uri).unwrap_or_default();
            for expr in file.refs {
                if let Some(range) = dep_name_range(&src, expr, name, enc) {
                    out.push((file.uri.clone(), range));
                }
            }
        }
        out.extend(file.overrides.into_iter().map(|r| (file.uri.clone(), r)));
    }
    out
}

fn rename_dependency(
    state: &WorkspaceState,
    old: &str,
    new_name: &str,
    def: &NodeId,
    index: &DepIndex,
    enc: Encoding,
) -> Result<Changes, String> {
    check_identifier(new_name)?;
    if index.0.contains_key(new_name) {
        return Err(format!(
            "a function named `{new_name}` already exists in the workspace"
        ));
    }
    let mut changes = Changes::new();
    push_edit(&mut changes, &def.uri, def.range, new_name);
    for (uri, range) in dep_use_ranges(state, old, def, index, enc) {
        push_edit(&mut changes, &uri, range, new_name);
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

    #[tokio::test]
    async fn rename_dependency_updates_def_depends_and_overrides() {
        let state = new_state();
        let app = uri("file:///app.py");
        let src = "def get_db():\n    return 1\n\n@app.get(\"/\")\ndef h(db = Depends(get_db), d2: Annotated[int, Depends(get_db)] = 0):\n    pass\n\napp.dependency_overrides[get_db] = lambda: 2\n";
        index_python(&state, &app, src, Encoding::Utf16);
        relink(&state).await;

        let pos = pos_of(src, "get_db", 2);
        assert!(prepare_rename(&state, &app, pos, Encoding::Utf16).is_some());
        let edit = rename(&state, &app, pos, "get_session", Encoding::Utf16)
            .expect("ok")
            .expect("edit");
        let edits = edits_for(&edit, &app);
        assert_eq!(edits.len(), 4, "def + 2 Depends + override key: {edits:?}");

        // Same result when started from a Depends(...) identifier.
        let in_ref = pos_of(src, "Depends(get_db", 10);
        let edit2 = rename(&state, &app, in_ref, "get_session", Encoding::Utf16)
            .expect("ok")
            .expect("edit");
        assert_eq!(edits_for(&edit2, &app).len(), 4);

        assert!(rename(&state, &app, pos, "class", Encoding::Utf16).is_err());
        assert!(rename(&state, &app, pos, "h", Encoding::Utf16).is_err());
        assert!(rename(&state, &app, pos, "1bad", Encoding::Utf16).is_err());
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
    async fn unused_function_is_not_renamable_dependency() {
        let state = new_state();
        let app = uri("file:///app.py");
        let src = "def helper():\n    return 1\n";
        index_python(&state, &app, src, Encoding::Utf16);
        relink(&state).await;
        assert!(prepare_rename(&state, &app, pos_of(src, "helper", 1), Encoding::Utf16).is_none());
    }

    #[tokio::test]
    async fn rename_dependency_ignores_refs_to_a_different_same_named_def() {
        let state = new_state();
        let a = uri("file:///a.py");
        let b = uri("file:///b.py");
        index_python(
            &state,
            &a,
            "def dep():\n    pass\nx = Depends(dep)\n",
            Encoding::Utf16,
        );
        index_python(
            &state,
            &b,
            "def dep():\n    pass\ny = Depends(dep)\n",
            Encoding::Utf16,
        );
        relink(&state).await;
        let edit = rename(&state, &a, Position::new(0, 5), "renamed", Encoding::Utf16)
            .expect("ok")
            .expect("edit");
        assert_eq!(edits_for(&edit, &a).len(), 2);
        assert!(edit.changes.as_ref().is_some_and(|c| !c.contains_key(&b)));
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
