use std::collections::HashSet;
use std::path::{Path, PathBuf};

use tower_lsp_server::ls_types::{Position, Range};

use crate::features::code_actions::param_rename_edits;
use crate::features::diagnostics::{edit_distance, handler_param_range, param_segment_range};
use crate::offset::{Encoding, position_to_offset};
use crate::state::{ResolvedPath, RouteRecord, WorkspaceState};
use crate::uri::uri_to_path;

/// A single deterministic fix for one or more diagnostics.
pub struct FileFix {
    /// URI of the file containing the diagnostics.
    pub uri: String,
    /// Ranges of the diagnostics this fix resolves (used to match diag → fix).
    pub diag_ranges: Vec<Range>,
    /// Filesystem path for applying the edits.
    pub path: PathBuf,
    /// `(range, replacement)` edits that together resolve the diagnostics.
    pub edits: Vec<(Range, String)>,
}

const PYTHON_KEYWORDS: &[&str] = &[
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
    "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import",
    "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
    "with", "yield",
];

/// True when `name` can be used as a Python parameter name: a non-keyword identifier.
pub fn is_valid_param_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_alphabetic() || first == '_')
        && chars.all(|c| c.is_alphanumeric() || c == '_')
        && !PYTHON_KEYWORDS.contains(&name)
}

/// Parameters to insert at one insertion point, merged into a single edit.
struct InsertGroup {
    position: Position,
    before: String,
    after: String,
    names: Vec<String>,
    diag_ranges: Vec<Range>,
}

/// Collect all auto-fixable diagnostics from workspace state.
pub fn collect_fixes(state: &WorkspaceState) -> Vec<FileFix> {
    let mut fixes: Vec<FileFix> = Vec::new();
    let linked = state.linked.load_full();

    let mut records: Vec<&RouteRecord> = linked
        .route_index
        .values()
        .flat_map(|v| v.iter())
        .filter(|r| matches!(r.resolved_path, ResolvedPath::Resolved(_)))
        .collect();
    records.sort_by(|a, b| a.ordinal.cmp(&b.ordinal).then_with(|| a.id.0.cmp(&b.id.0)));

    for entry in state.file_facts.iter() {
        let uri = entry.key();
        let facts = entry.value();
        let Some(path) = uri_to_path(uri) else {
            continue;
        };
        let uri_str = uri.as_str().to_owned();

        // di/depends-called: replace callee `fn()` with `fn` inside Depends(...)
        for dep_ref in &facts.dep_refs {
            if !dep_ref.is_called {
                continue;
            }
            if !linked.proven_dep_names.contains(dep_ref.name.as_str()) {
                continue;
            }
            let Some(callee_range) = dep_ref.callee_range else {
                continue;
            };
            fixes.push(FileFix {
                uri: uri_str.clone(),
                diag_ranges: vec![dep_ref.range],
                path: path.clone(),
                edits: vec![(callee_range, dep_ref.name.clone())],
            });
        }

        // Parsed lazily, once per file, for the rename fix (signature + body edits).
        let mut parsed = None;
        let mut inserts: Vec<InsertGroup> = Vec::new();

        // route/arg-missing-param: rename handler param to match path param (is_preferred fix)
        // route/param-missing-arg: add the unbound path param as `name: str`
        for record in records.iter().copied().filter(|r| &r.handler.uri == uri) {
            if !record.handler_params_known || record.path_params.is_empty() {
                continue;
            }
            // Same bound set as the LSP quick fix (REQ-CLI-04); `None` = `*args/**kwargs`.
            let Some(bound) = crate::linking::bound_params(&linked, record) else {
                continue;
            };
            // Stacked routes with different path params: no single signature fits them all.
            if crate::features::code_actions::handler_has_divergent_params(&linked, record) {
                continue;
            }

            let unbound_path_params: Vec<&str> = record
                .path_params
                .iter()
                .filter(|p| !bound.contains(&p.name))
                .map(|p| p.name.as_str())
                .collect();
            if unbound_path_params.is_empty() {
                continue;
            }

            // A handler param that looks like a typo of the single unbound path param: rename it,
            // or (when the rename is not provably safe) leave the finding alone rather than
            // adding a duplicate parameter.
            let mut typo_candidate = false;
            if unbound_path_params.len() == 1 {
                let target_param = unbound_path_params[0];
                let mut no_handler = record.clone();
                no_handler.handler_params.clear();
                let dep_contributed =
                    crate::linking::bound_params(&linked, &no_handler).unwrap_or_default();
                let path_param_names: HashSet<&str> =
                    record.path_params.iter().map(|p| p.name.as_str()).collect();

                for (idx, handler_param) in record.handler_params.iter().enumerate() {
                    if path_param_names.contains(handler_param.as_str())
                        || dep_contributed.contains(handler_param.as_str())
                        || edit_distance(handler_param, target_param) > 2
                    {
                        continue;
                    }
                    typo_candidate = true;
                    if !is_valid_param_name(target_param) {
                        break;
                    }
                    if parsed.is_none() {
                        let Ok(src) = std::fs::read_to_string(&path) else {
                            break;
                        };
                        let tree = crate::parsing::parse_file(src.as_bytes());
                        parsed = Some((src, tree));
                    }
                    let Some((src, tree)) = &parsed else {
                        break;
                    };
                    let hp_range = record
                        .handler_param_ranges
                        .get(idx)
                        .copied()
                        .unwrap_or_else(|| handler_param_range(record, handler_param));
                    // `None` means the rename is not provably safe: skip the fix entirely.
                    if let Some(text_edits) = param_rename_edits(
                        src,
                        tree,
                        record.handler.range,
                        handler_param,
                        target_param,
                        Encoding::Utf8,
                    ) {
                        fixes.push(FileFix {
                            uri: uri_str.clone(),
                            diag_ranges: vec![hp_range],
                            path: path.clone(),
                            edits: text_edits
                                .into_iter()
                                .map(|e| (e.range, e.new_text))
                                .collect(),
                        });
                    }
                    break;
                }
            }
            if typo_candidate {
                continue;
            }

            let Some(insert) = &record.param_insert else {
                continue;
            };
            for name in unbound_path_params {
                if !is_valid_param_name(name) {
                    continue;
                }
                let diag_range = param_segment_range(record, name, Encoding::Utf8);
                match inserts.iter_mut().find(|g| g.position == insert.position) {
                    Some(group) => {
                        if !group.names.iter().any(|n| n == name) {
                            group.names.push(name.to_owned());
                        }
                        if !group.diag_ranges.contains(&diag_range) {
                            group.diag_ranges.push(diag_range);
                        }
                    }
                    None => inserts.push(InsertGroup {
                        position: insert.position,
                        before: insert.before.clone(),
                        after: insert.after.clone(),
                        names: vec![name.to_owned()],
                        diag_ranges: vec![diag_range],
                    }),
                }
            }
        }

        for g in inserts {
            let params = g
                .names
                .iter()
                .map(|n| format!("{n}: str"))
                .collect::<Vec<_>>()
                .join(", ");
            fixes.push(FileFix {
                uri: uri_str.clone(),
                diag_ranges: g.diag_ranges,
                path: path.clone(),
                edits: vec![(
                    Range {
                        start: g.position,
                        end: g.position,
                    },
                    format!("{}{params}{}", g.before, g.after),
                )],
            });
        }
    }

    dedup_fixes(fixes)
}

/// Merge fixes that make the identical edits (e.g. stacked decorators on one handler),
/// combining the diagnostics they resolve.
fn dedup_fixes(fixes: Vec<FileFix>) -> Vec<FileFix> {
    let mut out: Vec<FileFix> = Vec::with_capacity(fixes.len());
    for fix in fixes {
        match out
            .iter_mut()
            .find(|f| f.path == fix.path && f.edits == fix.edits)
        {
            Some(existing) => {
                for r in fix.diag_ranges {
                    if !existing.diag_ranges.contains(&r) {
                        existing.diag_ranges.push(r);
                    }
                }
            }
            None => out.push(fix),
        }
    }
    out
}

/// Apply `(range, new_text)` edits to a file in-place.
///
/// All offsets refer to the original content; identical duplicate edits are collapsed and
/// overlapping edits are rejected. The result is re-parsed and never written when it has
/// syntax errors, so the file is left untouched on any `Err`.
pub fn apply_fixes_to_file(path: &Path, edits: &[(Range, String)]) -> std::io::Result<()> {
    let invalid = |msg: String| std::io::Error::new(std::io::ErrorKind::InvalidData, msg);
    let content = std::fs::read(path)?;

    let mut spans: Vec<(usize, usize, &str)> = Vec::with_capacity(edits.len());
    for (range, text) in edits {
        let start = position_to_offset(&content, range.start, Encoding::Utf8);
        let end = position_to_offset(&content, range.end, Encoding::Utf8);
        if start > end || end > content.len() {
            return Err(invalid("edit range is outside the file".to_owned()));
        }
        spans.push((start, end, text.as_str()));
    }
    spans.sort();
    spans.dedup();
    for pair in spans.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if b.0 < a.1 || (a.0 == b.0 && a.1 == b.1 && a.0 == a.1) {
            return Err(invalid("overlapping fix edits".to_owned()));
        }
    }

    let mut out = Vec::with_capacity(content.len());
    let mut cursor = 0;
    for (start, end, text) in spans {
        out.extend_from_slice(&content[cursor..start]);
        out.extend_from_slice(text.as_bytes());
        cursor = end;
    }
    out.extend_from_slice(&content[cursor..]);

    if crate::parsing::parse_file(&out).root_node().has_error() {
        return Err(invalid("fix would produce invalid Python".to_owned()));
    }
    write_atomic(path, &out)
}

/// Replace `path` with `bytes` via a temp file in the same directory and a rename, keeping
/// the original permissions; an interrupted write never leaves a truncated file.
fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let name = path
        .file_name()
        .ok_or_else(|| std::io::Error::other("path has no file name"))?
        .to_string_lossy();
    let tmp = path.with_file_name(format!(".{name}.fastapi-lsp-{}.tmp", std::process::id()));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.set_permissions(std::fs::metadata(path)?.permissions())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{FileFacts, ParamInsert, PathConverter, PathParam, RouteRecord};
    use tower_lsp_server::ls_types::Position;

    fn state_with_route(
        file: &std::path::Path,
        handler_params: &[&str],
        param_insert: Option<ParamInsert>,
        path_param: &str,
    ) -> std::sync::Arc<WorkspaceState> {
        let uri = crate::uri::path_to_uri(file).unwrap();
        let root = file.parent().unwrap();
        let state = WorkspaceState::new(crate::config::load(root, None));
        state
            .file_facts
            .insert(uri.clone(), FileFacts::new(uri.clone()));
        let record = RouteRecord {
            handler: crate::state::Location {
                uri,
                range: Range::default(),
            },
            resolved_path: ResolvedPath::Resolved("/x".to_owned()),
            path_params: vec![PathParam {
                name: path_param.to_owned(),
                converter: PathConverter::Str,
            }],
            handler_params: handler_params.iter().map(|s| (*s).to_owned()).collect(),
            param_insert,
            handler_params_known: true,
            ..RouteRecord::test_default()
        };
        let mut linked = crate::state::Linked::default();
        linked
            .route_index
            .insert(crate::state::RouteId("k".to_owned()), vec![record]);
        state.linked.store(std::sync::Arc::new(linked));
        state
    }

    #[test]
    fn missing_arg_fix_inserts_parameter() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("m.py");
        std::fs::write(&file, "def h():\n    pass\n").unwrap();
        let state = state_with_route(
            &file,
            &[],
            Some(ParamInsert {
                position: Position::new(0, 6),
                before: String::new(),
                after: String::new(),
            }),
            "item_id",
        );
        let fixes = collect_fixes(&state);
        assert_eq!(fixes.len(), 1);
        apply_fixes_to_file(&fixes[0].path, &fixes[0].edits).unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "def h(item_id: str):\n    pass\n"
        );
    }

    #[test]
    fn missing_arg_fix_skipped_without_insert_point() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("m.py");
        std::fs::write(&file, "def h():\n    pass\n").unwrap();
        let state = state_with_route(&file, &[], None, "item_id");
        assert!(collect_fixes(&state).is_empty());
    }

    #[test]
    fn apply_fixes_replaces_range() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.py");
        std::fs::write(&path, b"def foo(bar):\n    pass\n").unwrap();

        // Replace "bar" (line 0, chars 8-11) with "baz"
        let range = Range {
            start: Position::new(0, 8),
            end: Position::new(0, 11),
        };
        apply_fixes_to_file(&path, &[(range, "baz".to_owned())]).unwrap();
        let result = std::fs::read_to_string(&path).unwrap();
        assert_eq!(result, "def foo(baz):\n    pass\n");
    }

    #[test]
    fn apply_fixes_multiple_edits_bottom_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.py");
        std::fs::write(&path, b"ab\ncd\n").unwrap();

        let r1 = Range {
            start: Position::new(0, 0),
            end: Position::new(0, 2),
        };
        let r2 = Range {
            start: Position::new(1, 0),
            end: Position::new(1, 2),
        };
        // Apply both; order in input is top-down but should be applied bottom-up
        apply_fixes_to_file(&path, &[(r1, "XX".to_owned()), (r2, "YY".to_owned())]).unwrap();
        let result = std::fs::read_to_string(&path).unwrap();
        assert_eq!(result, "XX\nYY\n");
    }

    #[test]
    fn keyword_path_param_gets_no_fix() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("m.py");
        std::fs::write(&file, "def h():\n    pass\n").unwrap();
        let state = state_with_route(
            &file,
            &[],
            Some(ParamInsert {
                position: Position::new(0, 6),
                before: String::new(),
                after: String::new(),
            }),
            "from",
        );
        assert!(collect_fixes(&state).is_empty());
        assert!(!is_valid_param_name("class"));
        assert!(!is_valid_param_name("a-b"));
        assert!(is_valid_param_name("item_id"));
    }

    #[test]
    fn apply_rejects_overlapping_edits_and_leaves_file_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.py");
        std::fs::write(&path, b"def foo(bar):\n    pass\n").unwrap();
        let r = |a, b| Range {
            start: Position::new(0, a),
            end: Position::new(0, b),
        };
        let edits = [(r(8, 11), "baz".to_owned()), (r(9, 11), "qux".to_owned())];
        assert!(apply_fixes_to_file(&path, &edits).is_err());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "def foo(bar):\n    pass\n"
        );
    }

    #[test]
    fn apply_dedups_identical_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.py");
        std::fs::write(&path, b"def foo(bar):\n    pass\n").unwrap();
        let r = Range {
            start: Position::new(0, 8),
            end: Position::new(0, 11),
        };
        apply_fixes_to_file(&path, &[(r, "baz".to_owned()), (r, "baz".to_owned())]).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "def foo(baz):\n    pass\n"
        );
    }

    #[test]
    fn apply_refuses_to_write_invalid_python() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.py");
        std::fs::write(&path, b"def foo(bar):\n    pass\n").unwrap();
        let r = Range {
            start: Position::new(0, 8),
            end: Position::new(0, 11),
        };
        assert!(apply_fixes_to_file(&path, &[(r, "from x".to_owned())]).is_err());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "def foo(bar):\n    pass\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn apply_keeps_permissions_and_leaves_no_temp_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.py");
        std::fs::write(&path, b"def foo(bar):\n    pass\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o750)).unwrap();
        let r = Range {
            start: Position::new(0, 8),
            end: Position::new(0, 11),
        };
        apply_fixes_to_file(&path, &[(r, "baz".to_owned())]).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o750);
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 1, "{names:?}");
    }
}
