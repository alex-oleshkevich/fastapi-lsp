use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use tower_lsp_server::ls_types::Range;

use crate::features::code_actions::param_rename_edits;
use crate::features::diagnostics::{edit_distance, handler_param_range, param_segment_range};
use crate::offset::{Encoding, position_to_offset};
use crate::state::{ResolvedPath, WorkspaceState};
use crate::uri::uri_to_path;

/// A single deterministic fix for a diagnostic.
pub struct FileFix {
    /// URI of the file containing the diagnostic.
    pub uri: String,
    /// Range of the diagnostic this fix resolves (used to match diag → fix).
    pub diag_range: Range,
    /// Filesystem path for applying the edits.
    pub path: PathBuf,
    /// `(range, replacement)` edits that together resolve the diagnostic.
    pub edits: Vec<(Range, String)>,
}

/// Collect all auto-fixable diagnostics from workspace state.
pub fn collect_fixes(state: &WorkspaceState) -> Vec<FileFix> {
    let mut fixes: Vec<FileFix> = Vec::new();
    let linked = state.linked.load();

    // dep_params: dep_name → param_names (needed for route/arg-missing-param bound-set)
    let mut dep_params: HashMap<String, Vec<String>> = HashMap::new();
    for fe in state.file_facts.iter() {
        for d in &fe.dep_defs {
            dep_params
                .entry(d.name.clone())
                .or_insert_with(|| d.param_names.clone());
        }
    }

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
                diag_range: dep_ref.range,
                path: path.clone(),
                edits: vec![(callee_range, dep_ref.name.clone())],
            });
        }

        // Parsed lazily, once per file, for the rename fix (signature + body edits).
        let mut parsed = None;

        // route/arg-missing-param: rename handler param to match path param (is_preferred fix)
        // route/param-missing-arg: add the unbound path param as `name: str`
        for record in linked
            .route_index
            .values()
            .flat_map(|v| v.iter())
            .filter(|r| &r.handler.uri == uri)
            .filter(|r| matches!(r.resolved_path, ResolvedPath::Resolved(_)))
        {
            if !record.handler_params_known || record.handler_has_splat_args {
                continue;
            }
            if record.path_params.is_empty() {
                continue;
            }

            let mut bound: HashSet<String> = record.handler_params.iter().cloned().collect();
            for dep_name in &record.dependencies {
                if let Some(params) = dep_params.get(dep_name) {
                    bound.extend(params.iter().cloned());
                }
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

            let mut renamed = false;
            if unbound_path_params.len() == 1
                && record.handler_param_ranges.len() == record.handler_params.len()
            {
                let target_param = unbound_path_params[0];
                let dep_contributed: HashSet<&str> = record
                    .dependencies
                    .iter()
                    .flat_map(|dep_name| {
                        dep_params
                            .get(dep_name)
                            .into_iter()
                            .flat_map(|v| v.iter().map(|s| s.as_str()))
                    })
                    .collect();
                let path_param_names: HashSet<&str> =
                    record.path_params.iter().map(|p| p.name.as_str()).collect();

                for (idx, handler_param) in record.handler_params.iter().enumerate() {
                    if path_param_names.contains(handler_param.as_str())
                        || dep_contributed.contains(handler_param.as_str())
                    {
                        continue;
                    }
                    if edit_distance(handler_param, target_param) > 2 {
                        continue;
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
                            diag_range: hp_range,
                            path: path.clone(),
                            edits: text_edits
                                .into_iter()
                                .map(|e| (e.range, e.new_text))
                                .collect(),
                        });
                        renamed = true;
                    }
                    break;
                }
            }
            if renamed {
                continue;
            }

            let Some(insert) = &record.param_insert else {
                continue;
            };
            for name in unbound_path_params {
                fixes.push(FileFix {
                    uri: uri_str.clone(),
                    diag_range: param_segment_range(record, name, Encoding::Utf8),
                    path: path.clone(),
                    edits: vec![(
                        Range {
                            start: insert.position,
                            end: insert.position,
                        },
                        format!("{}{name}: str{}", insert.before, insert.after),
                    )],
                });
            }
        }
    }

    fixes
}

/// Apply a list of (range, new_text) edits to a file in-place.
/// Edits are applied bottom-up so earlier byte offsets are not shifted by later ones.
pub fn apply_fixes_to_file(path: &PathBuf, edits: &[(Range, String)]) -> std::io::Result<()> {
    let mut content = std::fs::read(path)?;

    let mut sorted: Vec<&(Range, String)> = edits.iter().collect();
    sorted.sort_by(|a, b| {
        b.0.start
            .line
            .cmp(&a.0.start.line)
            .then_with(|| b.0.start.character.cmp(&a.0.start.character))
    });

    for (range, new_text) in sorted {
        let start = position_to_offset(&content, range.start, Encoding::Utf8);
        let end = position_to_offset(&content, range.end, Encoding::Utf8);
        if start > content.len() || end > content.len() || start > end {
            continue;
        }
        let mut new_content = content[..start].to_vec();
        new_content.extend_from_slice(new_text.as_bytes());
        new_content.extend_from_slice(&content[end..]);
        content = new_content;
    }

    std::fs::write(path, &content)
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
}
