use std::path::PathBuf;

use tower_lsp_server::ls_types::{
    CodeAction, CodeActionKind, CodeActionOrCommand, CodeActionParams, Command,
    OptionalVersionedTextDocumentIdentifier, Position, Range, TextDocumentEdit, TextEdit,
    WorkspaceEdit,
};

use crate::features::diagnostics::{
    arg_missing_param_diag, depends_called_diag, edit_distance, handler_param_range,
    is_env_key_ignored, is_param_segment, literal_route_shadowed_by, param_missing_arg_diag,
    param_segment_range, route_shadowed_diag, undefined_key_diag, unknown_response_model_diag,
};
use crate::parsing::env::env_key_eq;
use crate::state::ResolvedPath;
use crate::state::WorkspaceState;
use crate::uri::{path_to_uri, uri_to_path};
use crate::util::position_in_range;

use crate::offset::{Encoding, offset_to_position, position_to_offset};
use crate::parsing::python::parse_file;
use tower_lsp_server::ls_types::{OneOf, Uri};

/// Sentinel line number used for "append to end of file" text edits and
/// the matching showDocument selection. Editors clamp past-end positions.
const APPEND_LINE: u32 = u32::MAX / 2;

pub fn code_actions(
    state: &WorkspaceState,
    params: &CodeActionParams,
    workspace_root: &std::path::Path,
    env_ignore: &[String],
    show_document_supported: bool,
) -> Vec<CodeActionOrCommand> {
    let uri = &params.text_document.uri;
    let range = params.range;
    let facts = match state.file_facts.get(uri) {
        Some(f) => f,
        None => return vec![],
    };
    let linked = state.linked.load();

    let dot_env_uri = path_to_uri(&workspace_root.join(".env"));
    let dot_env_example_uri = path_to_uri(&workspace_root.join(".env.example"));

    let mut actions: Vec<CodeActionOrCommand> = vec![];

    let enc = state.get_encoding();
    let source_text: Option<String> = state.file_sources.get(uri).map(|s| s.clone());
    let tree_cell: std::cell::OnceCell<tree_sitter::Tree> = std::cell::OnceCell::new();
    let get_tree = || {
        source_text
            .as_deref()
            .map(|s| tree_cell.get_or_init(|| parse_file(s.as_bytes())))
    };
    let roots: Vec<PathBuf> = {
        let mut r = state
            .config
            .try_read()
            .map(|c| c.source_roots.clone())
            .unwrap_or_default();
        r.push(workspace_root.to_path_buf());
        r
    };
    let file_ctx: Option<FileCtx> = source_text
        .as_deref()
        .zip(get_tree())
        .map(|(source, tree)| FileCtx {
            state,
            uri,
            source,
            tree,
            roots: &roots,
            enc,
        });

    // di/depends-called: offer "Remove call" when cursor overlaps the Depends() range
    let proven_deps = &linked.proven_dep_names;
    // dep names with actual function definitions anywhere in the workspace
    let defined_deps: std::collections::HashSet<String> = state
        .file_facts
        .iter()
        .flat_map(|entry| {
            entry
                .dep_defs
                .iter()
                .map(|d| d.name.clone())
                .collect::<Vec<_>>()
        })
        .collect();
    for dep_ref in &facts.dep_refs {
        if !dep_ref.is_called {
            continue;
        }
        if !proven_deps.contains(dep_ref.name.as_str()) {
            continue;
        }
        if !position_in_range(range.start, dep_ref.range.start, dep_ref.range.end)
            && !position_in_range(range.end, dep_ref.range.start, dep_ref.range.end)
        {
            continue;
        }
        let callee_range = match dep_ref.callee_range {
            Some(r) => r,
            None => continue,
        };
        let diag = depends_called_diag(dep_ref.range);
        let action = CodeAction {
            title: format!("Remove call — pass `{}` itself", dep_ref.name),
            kind: Some(CodeActionKind::QUICKFIX),
            diagnostics: Some(vec![diag]),
            edit: Some(WorkspaceEdit {
                document_changes: Some(tower_lsp_server::ls_types::DocumentChanges::Edits(vec![
                    TextDocumentEdit {
                        text_document: OptionalVersionedTextDocumentIdentifier {
                            uri: uri.clone(),
                            version: None,
                        },
                        edits: vec![tower_lsp_server::ls_types::OneOf::Left(TextEdit {
                            range: callee_range,
                            new_text: dep_ref.name.clone(),
                        })],
                    },
                ])),
                ..Default::default()
            }),
            is_preferred: Some(true),
            ..Default::default()
        };
        actions.push(CodeActionOrCommand::CodeAction(action));
    }

    // env/undefined-key quick fixes follow the diagnostic's gate: with no env file indexed,
    // absence cannot be proven, so nothing is offered (REQ-ENV-01).
    let env_files_present = !state.env_file_entries.is_empty();
    for site in &facts.env_lookups {
        if !env_files_present || site.has_default {
            continue;
        }
        // Only offer actions when the cursor overlaps the key range.
        if !position_in_range(range.start, site.key_range.start, site.key_range.end)
            && !position_in_range(range.end, site.key_range.start, site.key_range.end)
        {
            continue;
        }

        let key = &site.key;
        let key_upper = key.to_uppercase();
        if linked.env_index.keys().any(|k| env_key_eq(k, key, false)) {
            continue;
        }
        if is_env_key_ignored(key, env_ignore) {
            continue;
        }

        if let Some(env_uri) = &dot_env_uri {
            let env_exists = state.env_file_entries.contains_key(env_uri)
                || uri_to_path(env_uri).is_some_and(|p| p.exists());
            // A missing `.env` is created first; editors reject edits to absent files.
            if !env_exists
                && !state
                    .can_create_files
                    .load(std::sync::atomic::Ordering::Relaxed)
            {
                continue;
            }
            let append_at = if env_exists {
                Range {
                    start: Position::new(APPEND_LINE, 0),
                    end: Position::new(APPEND_LINE, 0),
                }
            } else {
                line_start(0)
            };

            // Action: Add KEY to .env
            {
                let diag = undefined_key_diag(key, site.key_range);
                let open_cmd = show_document_supported.then(|| Command {
                    title: "Open .env at appended line".to_owned(),
                    command: "fastapi-lsp.openFileAt".to_owned(),
                    arguments: Some(vec![
                        serde_json::Value::String(env_uri.to_string()),
                        serde_json::Value::Number(serde_json::Number::from(APPEND_LINE)),
                    ]),
                });
                let action = CodeAction {
                    title: format!("Add '{key}' to .env"),
                    kind: Some(CodeActionKind::QUICKFIX),
                    diagnostics: Some(vec![diag]),
                    edit: Some(env_file_edit(
                        env_uri,
                        env_exists,
                        append_at,
                        format!("{key_upper}=\n"),
                    )),
                    command: open_cmd,
                    is_preferred: Some(true),
                    ..Default::default()
                };
                actions.push(CodeActionOrCommand::CodeAction(action));
            }

            // Action: Copy KEY from .env.example (only when key exists there)
            if let Some(example_uri) = &dot_env_example_uri {
                let example_value = state.env_file_entries.get(example_uri).and_then(|entries| {
                    entries
                        .iter()
                        .find(|e| e.key.to_uppercase() == key_upper)
                        .map(|e| format!("{}={}", e.key, e.value))
                });

                if let Some(raw_line) = example_value {
                    let action = CodeAction {
                        title: format!("Copy '{key}' from .env.example to .env"),
                        kind: Some(CodeActionKind::QUICKFIX),
                        edit: Some(env_file_edit(
                            env_uri,
                            env_exists,
                            append_at,
                            format!("{}\n", raw_line.trim_end()),
                        )),
                        ..Default::default()
                    };
                    actions.push(CodeActionOrCommand::CodeAction(action));
                }
            }
        }
    }

    // model/unknown-response-model: "Import `Name` from `module`" (single-candidate)
    for record in linked
        .route_index
        .values()
        .flat_map(|v| v.iter())
        .filter(|r| &r.handler.uri == uri)
    {
        let Some(ref model_name) = record.response_model else {
            continue;
        };
        let bare_name = model_name.rsplit('.').next().unwrap_or(model_name.as_str());
        // A qualified name (`schemas.Book`) needs its module imported, not the bare class:
        // the import would end up unused.
        if model_name.contains('.') {
            continue;
        }

        // Only offer when there is exactly one candidate in the workspace index
        let candidates = match linked.model_index.get(bare_name) {
            Some(c) if !c.is_empty() => c,
            _ => continue,
        };
        if candidates.len() != 1 {
            continue;
        }

        // The symbol must NOT already be resolvable (else no diagnostic exists)
        let has_wildcard = facts.imported_names.contains(&"*".to_owned());
        let already_imported = facts.imported_names.iter().any(|n| n == bare_name);
        if has_wildcard || already_imported {
            continue;
        }

        let model_uri = &candidates[0].location.uri;
        // The model lives in this very file: importing it would be a circular self-import.
        if model_uri == uri {
            continue;
        }
        let Some(module_path) = python_module_path(model_uri, &roots) else {
            continue;
        };

        // Only offer if the cursor overlaps the response_model range
        let rm_range = record.response_model_range.unwrap_or(record.handler.range);
        if !position_in_range(range.start, rm_range.start, rm_range.end)
            && !position_in_range(range.end, rm_range.start, rm_range.end)
        {
            continue;
        }

        let import_text = format!("from {module_path} import {bare_name}\n");
        let insert_line = state
            .file_sources
            .get(uri)
            .map(|s| import_insert_line(s.as_str()))
            .unwrap_or(0);
        let insert_range = Range {
            start: Position::new(insert_line, 0),
            end: Position::new(insert_line, 0),
        };
        let diag = unknown_response_model_diag(bare_name, rm_range);
        let action = CodeAction {
            title: format!("Import `{bare_name}` from `{module_path}`"),
            kind: Some(CodeActionKind::QUICKFIX),
            diagnostics: Some(vec![diag]),
            edit: Some(WorkspaceEdit {
                document_changes: Some(tower_lsp_server::ls_types::DocumentChanges::Edits(vec![
                    TextDocumentEdit {
                        text_document: OptionalVersionedTextDocumentIdentifier {
                            uri: uri.clone(),
                            version: None,
                        },
                        edits: vec![tower_lsp_server::ls_types::OneOf::Left(TextEdit {
                            range: insert_range,
                            new_text: import_text,
                        })],
                    },
                ])),
                ..Default::default()
            }),
            is_preferred: Some(true),
            ..Default::default()
        };
        actions.push(CodeActionOrCommand::CodeAction(action));
    }

    // route/param-missing-arg: "Add parameter `X: str`"
    // route/arg-missing-param: "Rename parameter to `X`"
    {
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

            let Some(bound) = crate::linking::bound_params(&linked, record) else {
                continue;
            };
            if handler_has_divergent_params(&linked, record) {
                continue;
            }

            // route/param-missing-arg: offer "Add parameter `X: str`"
            if let Some(src) = source_text.as_deref()
                && let Some(tree) = get_tree()
            {
                for path_param in &record.path_params {
                    if bound.contains(&path_param.name) || !is_python_identifier(&path_param.name) {
                        continue;
                    }
                    let seg_range = param_segment_range(record, &path_param.name, enc);
                    if !position_in_range(range.start, seg_range.start, seg_range.end)
                        && !position_in_range(range.end, seg_range.start, seg_range.end)
                    {
                        continue;
                    }
                    let Some(insert_edit) =
                        param_insert_edit(src, tree, record.handler.range, &path_param.name, enc)
                    else {
                        continue;
                    };
                    let diag = param_missing_arg_diag(&path_param.name, seg_range);
                    let action = CodeAction {
                        title: format!("Add parameter `{}: str`", path_param.name),
                        kind: Some(CodeActionKind::QUICKFIX),
                        diagnostics: Some(vec![diag]),
                        edit: Some(edits_workspace(vec![doc_edit(uri, vec![insert_edit])])),
                        is_preferred: Some(true),
                        ..Default::default()
                    };
                    actions.push(CodeActionOrCommand::CodeAction(action));
                }
            }

            // route/arg-missing-param: offer "Rename parameter to `X`" (gate: exactly one unbound path param)
            let unbound_path_params: Vec<&str> = record
                .path_params
                .iter()
                .filter(|p| !bound.contains(&p.name))
                .map(|p| p.name.as_str())
                .collect();
            if unbound_path_params.len() != 1 {
                continue;
            }
            let target_param = unbound_path_params[0];

            // Guard: mismatched ranges would produce a destructive edit to the wrong span.
            if record.handler_param_ranges.len() != record.handler_params.len() {
                continue;
            }

            let dep_contributed: std::collections::HashSet<&str> = record
                .dependencies
                .iter()
                .flat_map(|dep_name| {
                    linked
                        .dep_params
                        .get(dep_name)
                        .into_iter()
                        .flat_map(|v| v.iter().map(|s| s.as_str()))
                })
                .collect();
            let path_param_names: std::collections::HashSet<&str> =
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
                let hp_range = record
                    .handler_param_ranges
                    .get(idx)
                    .copied()
                    .unwrap_or_else(|| handler_param_range(record, handler_param));
                if !position_in_range(range.start, hp_range.start, hp_range.end)
                    && !position_in_range(range.end, hp_range.start, hp_range.end)
                {
                    continue;
                }
                let diag = arg_missing_param_diag(handler_param, target_param, hp_range);
                // Fix 1: rename handler param (signature and body) to match path param
                if let Some(src) = source_text.as_deref()
                    && let Some(tree) = get_tree()
                    && let Some(edits) = param_rename_edits(
                        src,
                        tree,
                        record.handler.range,
                        handler_param,
                        target_param,
                        enc,
                    )
                {
                    let rename_action = CodeAction {
                        title: format!("Rename parameter to `{target_param}`"),
                        kind: Some(CodeActionKind::QUICKFIX),
                        diagnostics: Some(vec![diag.clone()]),
                        edit: Some(edits_workspace(vec![doc_edit(uri, edits)])),
                        is_preferred: Some(true),
                        ..Default::default()
                    };
                    actions.push(CodeActionOrCommand::CodeAction(rename_action));
                }

                // Fix 2: add `/{handler_param}` segment to every literal path of this handler
                // that declares the path parameter (stacked decorators share one fix).
                if record.path_range.is_some()
                    && let Some(src) = source_text.as_deref()
                {
                    let mut paths: Vec<Range> = linked
                        .route_index
                        .values()
                        .flatten()
                        .filter(|r| {
                            &r.handler.uri == uri
                                && r.handler.range == record.handler.range
                                && r.path_params.iter().any(|p| p.name == target_param)
                        })
                        .filter_map(|r| r.path_range)
                        .collect();
                    paths.sort_by_key(|r| (r.start.line, r.start.character));
                    paths.dedup();
                    let seg_edits: Option<Vec<TextEdit>> = paths
                        .iter()
                        .map(|pr| {
                            let end_off = position_to_offset(src.as_bytes(), pr.end, enc);
                            let qlen = closing_quote_len(src, end_off)?;
                            let at = offset_to_position(src.as_bytes(), end_off - qlen, enc);
                            Some(TextEdit {
                                range: Range { start: at, end: at },
                                new_text: format!("/{{{handler_param}}}"),
                            })
                        })
                        .collect();
                    if let Some(seg_edits) = seg_edits {
                        let seg_action = CodeAction {
                            title: format!("Add `/{{{}}}` segment to path", handler_param),
                            kind: Some(CodeActionKind::QUICKFIX),
                            diagnostics: Some(vec![diag]),
                            edit: Some(edits_workspace(vec![doc_edit(uri, seg_edits)])),
                            ..Default::default()
                        };
                        actions.push(CodeActionOrCommand::CodeAction(seg_action));
                    }
                }
                break;
            }
        }
    }

    // route/shadowed: "Move route above `{handler_name}`"
    // Only offered when both handlers are in the same file, registered on the same object, and
    // every module-level name the moved block evaluates at definition time is already bound at
    // the target position (otherwise the result would raise NameError at import).
    if let Some(source) = source_text.as_deref()
        && let Some(tree) = get_tree()
    {
        let all_records: Vec<&crate::state::RouteRecord> =
            linked.route_index.values().flat_map(|v| v.iter()).collect();
        let file_records: Vec<&crate::state::RouteRecord> = all_records
            .iter()
            .copied()
            .filter(|r| &r.handler.uri == uri)
            .filter(|r| matches!(r.resolved_path, ResolvedPath::Resolved(_)))
            .collect();
        let block_start = |r: &crate::state::RouteRecord| {
            (r.block_range.start.line, r.block_range.start.character)
        };
        let object_of = |r: &crate::state::RouteRecord| {
            facts
                .routes
                .iter()
                .find(|f| f.handler_range == r.handler.range && f.path_range == r.path_range)
                .map(|f| f.object_name.as_str())
        };

        for record in &file_records {
            let rec_path = match &record.resolved_path {
                ResolvedPath::Resolved(p) => p.as_str(),
                ResolvedPath::Unresolved => continue,
            };
            // Only fire on literal-path (no param segments) routes
            if rec_path.split('/').any(is_param_segment) {
                continue;
            }
            if !position_in_range(
                range.start,
                record.handler.range.start,
                record.handler.range.end,
            ) && !position_in_range(
                range.end,
                record.handler.range.start,
                record.handler.range.end,
            ) {
                continue;
            }
            let Some(object) = object_of(record) else {
                continue;
            };
            // The earliest shadowing route (same method, same object, lower ordinal, same file,
            // above in source). Order across different objects comes from `include_router`,
            // which moving a block cannot change.
            let shadower = all_records
                .iter()
                .copied()
                .filter(|other| {
                    other.ordinal < record.ordinal
                        && other.method == record.method
                        && other.handler.uri == record.handler.uri
                        && block_start(other) < block_start(record)
                        && object_of(other) == Some(object)
                        && matches!(&other.resolved_path, ResolvedPath::Resolved(p) if
                            literal_route_shadowed_by(rec_path, p.as_str()))
                })
                .min_by_key(|other| block_start(other));
            let Some(shadower) = shadower else { continue };
            if !move_keeps_names_bound(
                tree,
                source,
                record.block_range,
                shadower.block_range.start,
                enc,
            ) {
                continue;
            }
            let Some(edits) =
                move_block_edits(source, record.block_range, shadower.block_range.start, enc)
            else {
                continue;
            };

            let shadower_path = match &shadower.resolved_path {
                ResolvedPath::Resolved(p) => p.as_str(),
                ResolvedPath::Unresolved => continue,
            };
            let diag = route_shadowed_diag(
                record.handler.range,
                rec_path,
                shadower_path,
                tower_lsp_server::ls_types::Location {
                    uri: shadower.handler.uri.clone(),
                    range: shadower.handler.range,
                },
            );
            let action = CodeAction {
                title: format!("Move route above `{}`", shadower.name),
                kind: Some(CodeActionKind::QUICKFIX),
                diagnostics: Some(vec![diag]),
                edit: Some(edits_workspace(vec![doc_edit(uri, edits)])),
                is_preferred: Some(true),
                ..Default::default()
            };
            actions.push(CodeActionOrCommand::CodeAction(action));
        }
    }

    // convert/annotated: "Convert to Annotated style" / "Convert to inline style"
    // Offered for any parameter using Depends(...) in either style, only when the rewritten
    // signature stays valid Python (default-ordering rules).
    for ap in &facts.annotated_params {
        if ap.type_text.is_empty() {
            continue;
        }
        let (action_range_start, action_range_end) = if ap.is_annotated {
            (ap.annotation_range.start, ap.annotation_range.end)
        } else {
            // Inline style: the editable span covers type annotation + `= Depends(...)`
            let default_end = ap
                .default_range
                .map(|r| r.end)
                .unwrap_or(ap.annotation_range.end);
            (ap.annotation_range.start, default_end)
        };
        if !position_in_range(range.start, action_range_start, action_range_end)
            && !position_in_range(range.end, action_range_start, action_range_end)
        {
            continue;
        }
        let Some(ctx) = &file_ctx else { continue };
        let Some(layout) = param_context(
            ctx.tree,
            ctx.source.as_bytes(),
            ap.annotation_range.start,
            enc,
        ) else {
            continue;
        };

        if ap.is_annotated {
            // Annotated → Inline: only safe when Annotated has no extra args beyond [T, Depends(fn)]
            // and no later positional parameter lacks a default.
            if ap.has_extra_args || layout.later_positional_required {
                continue;
            }
            // Replace Annotated[T, Depends(fn)] with T = Depends(fn)
            let action = CodeAction {
                title: format!("Convert `{}` to inline style", ap.param_name),
                kind: Some(CodeActionKind::REFACTOR_REWRITE),
                edit: Some(edits_workspace(vec![doc_edit(
                    uri,
                    vec![TextEdit {
                        range: ap.annotation_range,
                        new_text: format!("{} = {}", ap.type_text, ap.depends_text),
                    }],
                )])),
                ..Default::default()
            };
            actions.push(CodeActionOrCommand::CodeAction(action));
        } else if let Some(default_range) = ap.default_range {
            // Inline → Annotated drops the default: invalid after an earlier defaulted positional.
            if !layout.kw_only && layout.earlier_positional_default {
                continue;
            }
            // Replace `T = Depends(fn)` with `Annotated[T, Depends(fn)]`
            // Also add `from typing import Annotated` if not already imported.
            let combined_range = Range {
                start: ap.annotation_range.start,
                end: default_range.end,
            };
            let needs_annotated_import = !runtime_imported_names(ctx.tree, ctx.source.as_bytes())
                .iter()
                .any(|n| n == "Annotated" || n == "*");
            let mut edits = vec![];
            if needs_annotated_import {
                edits.push(TextEdit {
                    range: line_start(import_insert_line(ctx.source)),
                    new_text: "from typing import Annotated\n".to_owned(),
                });
            }
            edits.push(TextEdit {
                range: combined_range,
                new_text: format!("Annotated[{}, {}]", ap.type_text, ap.depends_text),
            });
            let action = CodeAction {
                title: format!("Convert `{}` to Annotated style", ap.param_name),
                kind: Some(CodeActionKind::REFACTOR_REWRITE),
                edit: Some(edits_workspace(vec![doc_edit(uri, edits)])),
                ..Default::default()
            };
            actions.push(CodeActionOrCommand::CodeAction(action));
        }
    }

    // extract/dependency: "Extract to named dependency `{T}Dep`"
    // Offered for cursor on is_annotated=true params whose type is a (dotted) name.
    if let Some(ctx) = &file_ctx {
        for action in extract_dependency_actions(ctx, &facts, range, &defined_deps) {
            actions.push(CodeActionOrCommand::CodeAction(action));
        }
    }

    // model/create: "Create model `Name`" — response_model is CamelCase, not in model_index,
    // not imported. Imports-first target: a workspace module already imported by this file that
    // already contains Pydantic models. Fallback: schemas.py in the same package directory.
    for record in linked
        .route_index
        .values()
        .flat_map(|v| v.iter())
        .filter(|r| &r.handler.uri == uri)
    {
        let Some(ref model_name) = record.response_model else {
            continue;
        };
        let bare_name = model_name.rsplit('.').next().unwrap_or(model_name.as_str());

        if !is_camel_case(bare_name) {
            continue;
        }
        // Candidates exist → the "import" action above handles it
        if linked.model_index.contains_key(bare_name) {
            continue;
        }
        if facts.imported_names.iter().any(|n| n == bare_name)
            || facts.imported_names.contains(&"*".to_owned())
        {
            continue;
        }

        let rm_range = record.response_model_range.unwrap_or(record.handler.range);
        if !position_in_range(range.start, rm_range.start, rm_range.end)
            && !position_in_range(range.end, rm_range.start, rm_range.end)
        {
            continue;
        }
        let Some(ctx) = &file_ctx else { continue };

        let Some(target_uri) =
            resolve_create_model_target(&facts.imported_from, uri, &roots, state)
        else {
            continue;
        };

        // `schemas.Book`: the qualifier must already name the target module and be imported;
        // a bare `Book` needs an import of the new model.
        let import_in_handler = match model_name.rsplit_once('.') {
            None => true,
            Some((qualifier, _)) => {
                let stem = uri_to_path(&target_uri)
                    .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()));
                let head = qualifier.split('.').next().unwrap_or(qualifier);
                if qualifier.rsplit('.').next() != stem.as_deref()
                    || !facts.imported_names.iter().any(|n| n == head)
                {
                    continue;
                }
                false
            }
        };

        if let Some(action) =
            build_create_model_action(ctx, bare_name, &target_uri, import_in_handler)
        {
            actions.push(CodeActionOrCommand::CodeAction(action));
        }
    }

    // create/missing-dependency: "Create dependency `{name}`"
    // Gate: dep name has no dep_def in the workspace (i.e., no function is defined for it).
    // proven_dependency_names includes dep_refs, so we use dep_defs exclusively here.
    if let Some(ctx) = &file_ctx {
        for dep_ref in &facts.dep_refs {
            if dep_ref.is_called {
                continue;
            }
            if !position_in_range(range.start, dep_ref.range.start, dep_ref.range.end)
                && !position_in_range(range.end, dep_ref.range.start, dep_ref.range.end)
            {
                continue;
            }
            if defined_deps.contains(dep_ref.name.as_str()) {
                continue;
            }
            if let Some(action) =
                build_create_dependency_action(ctx, &dep_ref.name, dep_ref.range.start)
            {
                actions.push(CodeActionOrCommand::CodeAction(action));
            }
        }
    }

    // extract/router: "Extract router with prefix `{prefix}`"
    // Gate: cursor on a handler whose resolved path shares a literal prefix with ≥1 other handler
    // on the same object in the same file; all must be direct (chain.is_empty()) routes.
    // URL-preservation proof: for direct routes, resolved_path == decorator_path, so
    // stripping the prefix and emitting prefix + stripped_path == original is always valid.
    if let Some(source) = source_text.as_deref()
        && let Some(tree) = get_tree()
        && let Some(action) =
            extract_router_action(uri, range, &facts, &linked, state, source, tree)
    {
        actions.push(CodeActionOrCommand::CodeAction(action));
    }

    // tpl/missing-template quick fixes (REQ-TPL-05):
    //   "Change to <near-miss>" and "Create <path>" (gated on can_create_files).
    let can_create = state
        .can_create_files
        .load(std::sync::atomic::Ordering::Relaxed);
    let cfg_guard = state.config.try_read();
    let configured_roots: Vec<std::path::PathBuf> = cfg_guard
        .as_ref()
        .map(|c| c.template_roots.clone())
        .unwrap_or_default();
    let source_for_tpl = state
        .file_sources
        .get(uri)
        .map(|s| s.clone())
        .unwrap_or_default();

    for tpl in &facts.templates {
        if !position_in_range(range.start, tpl.range.start, tpl.range.end)
            && !position_in_range(range.end, tpl.range.start, tpl.range.end)
        {
            continue;
        }
        // The env the call is made on decides which files and roots count.
        let env = tpl
            .env_var
            .as_ref()
            .and_then(|var| linked.template_envs.get(&(uri.clone(), var.clone())));
        if env.is_some_and(|e| !e.resolved) {
            continue;
        }
        let tpl_index = env.map_or(&linked.template_index, |e| &e.index);
        if tpl_index.contains_key(&tpl.path) {
            continue;
        }

        // Gate actions to plain single-quoted/double-quoted literals only.
        // Prefixed (r"", f"") and triple-quoted ("""...""") strings have a quote
        // offset other than 1, so our +1/-1 inner_range calculation would corrupt them.
        let opening_char = source_for_tpl
            .as_bytes()
            .get(position_to_offset(
                source_for_tpl.as_bytes(),
                tpl.range.start,
                enc,
            ))
            .copied();
        let is_simple_quote = matches!(opening_char, Some(b'"') | Some(b'\''));
        if !is_simple_quote {
            continue;
        }

        let inner_range = Range {
            start: Position::new(tpl.range.start.line, tpl.range.start.character + 1),
            end: Position::new(
                tpl.range.end.line,
                tpl.range.end.character.saturating_sub(1),
            ),
        };

        let index_keys: Vec<&str> = tpl_index.keys().map(|k| k.as_str()).collect();

        // "Change to <near-miss>": replace the string content with the suggestion.
        if let Some(suggestion) = index_keys
            .iter()
            .copied()
            .filter(|k| crate::features::diagnostics::edit_distance(k, &tpl.path) <= 2)
            .min_by_key(|k| crate::features::diagnostics::edit_distance(k, &tpl.path))
        {
            let diag = crate::features::diagnostics::missing_template_diag(
                &tpl.path,
                Some(suggestion),
                tpl.range,
            );
            let action = CodeAction {
                title: format!("Change to '{suggestion}'"),
                kind: Some(CodeActionKind::QUICKFIX),
                diagnostics: Some(vec![diag]),
                edit: Some(WorkspaceEdit {
                    document_changes: Some(tower_lsp_server::ls_types::DocumentChanges::Edits(
                        vec![TextDocumentEdit {
                            text_document: OptionalVersionedTextDocumentIdentifier {
                                uri: uri.clone(),
                                version: None,
                            },
                            edits: vec![tower_lsp_server::ls_types::OneOf::Left(TextEdit {
                                range: inner_range,
                                new_text: suggestion.to_owned(),
                            })],
                        }],
                    )),
                    ..Default::default()
                }),
                is_preferred: Some(true),
                ..Default::default()
            };
            actions.push(CodeActionOrCommand::CodeAction(action));
        }

        // "Create <path>": create the file under the env's highest-precedence root
        // (code-derived roots included), else the global effective roots.
        let create_root = env
            .and_then(|e| e.roots.first())
            .or_else(|| linked.template_roots.first())
            .or_else(|| configured_roots.first());
        if can_create && let Some(root) = create_root {
            let Some(target_path) = crate::config::safe_join(root, &tpl.path) else {
                // Reject path traversal attempts embedded in template string literals
                tracing::warn!("code_action: rejecting unsafe template path: {}", tpl.path);
                continue;
            };
            if let Some(target_uri) = path_to_uri(&target_path) {
                use tower_lsp_server::ls_types::{
                    CreateFile, CreateFileOptions, DocumentChangeOperation, ResourceOp,
                };
                let diag =
                    crate::features::diagnostics::missing_template_diag(&tpl.path, None, tpl.range);
                let action = CodeAction {
                    title: format!("Create '{}'", tpl.path),
                    kind: Some(CodeActionKind::QUICKFIX),
                    diagnostics: Some(vec![diag]),
                    edit: Some(WorkspaceEdit {
                        document_changes: Some(
                            tower_lsp_server::ls_types::DocumentChanges::Operations(vec![
                                DocumentChangeOperation::Op(ResourceOp::Create(CreateFile {
                                    uri: target_uri,
                                    options: Some(CreateFileOptions {
                                        overwrite: Some(false),
                                        ignore_if_exists: Some(true),
                                    }),
                                    annotation_id: None,
                                })),
                            ]),
                        ),
                        ..Default::default()
                    }),
                    ..Default::default()
                };
                actions.push(CodeActionOrCommand::CodeAction(action));
            }
        }
    }

    // Stacked decorators produce one record per decorator, hence repeated identical fixes.
    let mut seen = std::collections::HashSet::<(String, String)>::new();
    actions.retain(|a| match a {
        CodeActionOrCommand::CodeAction(ca) => seen.insert((
            ca.title.clone(),
            serde_json::to_string(&ca.edit).unwrap_or_default(),
        )),
        CodeActionOrCommand::Command(_) => true,
    });

    actions
}

/// Return the line number after which a new `import` statement can be safely inserted.
/// Skips the module-level docstring (triple-quoted) and any `from __future__ import` lines.
fn import_insert_line(source: &str) -> u32 {
    let lines: Vec<&str> = source.lines().collect();
    let n = lines.len();
    let mut i = 0usize;

    // Skip leading blank/comment lines before any docstring.
    while i < n && (lines[i].trim().is_empty() || lines[i].trim().starts_with('#')) {
        i += 1;
    }

    // Skip the module docstring if the first real line is a triple-quoted string.
    if i < n {
        let trimmed = lines[i].trim();
        let (is_triple, delim) = if trimmed.starts_with("\"\"\"")
            || trimmed.starts_with("r\"\"\"")
            || trimmed.starts_with("u\"\"\"")
        {
            (true, "\"\"\"")
        } else if trimmed.starts_with("'''")
            || trimmed.starts_with("r'''")
            || trimmed.starts_with("u'''")
        {
            (true, "'''")
        } else {
            (false, "")
        };
        if is_triple {
            // Locate the content after the opening delimiter.
            let open_idx = trimmed.find(delim).unwrap_or(0);
            let rest = &trimmed[open_idx + 3..];
            if rest.contains(delim) {
                i += 1; // closing delimiter on the same line
            } else {
                i += 1;
                while i < n {
                    if lines[i].contains(delim) {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
        }
    }

    // Skip `from __future__ import ...` lines (and blanks/comments between them).
    while i < n {
        let trimmed = lines[i].trim();
        if trimmed.is_empty()
            || trimmed.starts_with('#')
            || trimmed.starts_with("from __future__ import")
        {
            i += 1;
        } else {
            break;
        }
    }

    i as u32
}

/// Find a `deps.py` or `dependencies.py` file in the same directory as the given file.
/// Used to locate the target module for workspace-scoped alias extraction.
fn find_dependency_file(
    handler_uri: &tower_lsp_server::ls_types::Uri,
    state: &WorkspaceState,
) -> Option<tower_lsp_server::ls_types::Uri> {
    let handler_path = uri_to_path(handler_uri)?;
    let handler_dir = handler_path.parent()?;
    for name in &["deps.py", "dependencies.py"] {
        let candidate = path_to_uri(&handler_dir.join(name))?;
        if state.file_sources.contains_key(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Find a `deps.py` file in the same directory as the handler file.
fn find_deps_file(
    handler_uri: &tower_lsp_server::ls_types::Uri,
    state: &WorkspaceState,
) -> Option<tower_lsp_server::ls_types::Uri> {
    let handler_path = uri_to_path(handler_uri)?;
    let handler_dir = handler_path.parent()?;
    let deps_uri = path_to_uri(&handler_dir.join("deps.py"))?;
    if state.file_sources.contains_key(&deps_uri) {
        Some(deps_uri)
    } else {
        None
    }
}

/// Python keywords that can never be a parameter or alias name.
const PY_KEYWORDS: &[&str] = &[
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
    "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import",
    "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
    "with", "yield",
];

/// Builtin type names that resolve without an import.
const PY_BUILTIN_TYPES: &[&str] = &[
    "int", "str", "float", "bool", "bytes", "dict", "list", "set", "tuple", "object",
];

/// Every name Python binds in the builtins module (`dir(builtins)`).
const PY_BUILTINS: &[&str] = &[
    "ArithmeticError",
    "AssertionError",
    "AttributeError",
    "BaseException",
    "BaseExceptionGroup",
    "BlockingIOError",
    "BrokenPipeError",
    "BufferError",
    "BytesWarning",
    "ChildProcessError",
    "ConnectionAbortedError",
    "ConnectionError",
    "ConnectionRefusedError",
    "ConnectionResetError",
    "DeprecationWarning",
    "EOFError",
    "Ellipsis",
    "EncodingWarning",
    "EnvironmentError",
    "Exception",
    "ExceptionGroup",
    "False",
    "FileExistsError",
    "FileNotFoundError",
    "FloatingPointError",
    "FutureWarning",
    "GeneratorExit",
    "IOError",
    "ImportError",
    "ImportWarning",
    "IndentationError",
    "IndexError",
    "InterruptedError",
    "IsADirectoryError",
    "KeyError",
    "KeyboardInterrupt",
    "LookupError",
    "MemoryError",
    "ModuleNotFoundError",
    "NameError",
    "None",
    "NotADirectoryError",
    "NotImplemented",
    "NotImplementedError",
    "OSError",
    "OverflowError",
    "PendingDeprecationWarning",
    "PermissionError",
    "ProcessLookupError",
    "PythonFinalizationError",
    "RecursionError",
    "ReferenceError",
    "ResourceWarning",
    "RuntimeError",
    "RuntimeWarning",
    "StopAsyncIteration",
    "StopIteration",
    "SyntaxError",
    "SyntaxWarning",
    "SystemError",
    "SystemExit",
    "TabError",
    "TimeoutError",
    "True",
    "TypeError",
    "UnboundLocalError",
    "UnicodeDecodeError",
    "UnicodeEncodeError",
    "UnicodeError",
    "UnicodeTranslateError",
    "UnicodeWarning",
    "UserWarning",
    "ValueError",
    "Warning",
    "ZeroDivisionError",
    "abs",
    "aiter",
    "all",
    "anext",
    "any",
    "ascii",
    "bin",
    "bool",
    "breakpoint",
    "bytearray",
    "bytes",
    "callable",
    "chr",
    "classmethod",
    "compile",
    "complex",
    "copyright",
    "credits",
    "delattr",
    "dict",
    "dir",
    "divmod",
    "enumerate",
    "eval",
    "exec",
    "exit",
    "filter",
    "float",
    "format",
    "frozenset",
    "getattr",
    "globals",
    "hasattr",
    "hash",
    "help",
    "hex",
    "id",
    "input",
    "int",
    "isinstance",
    "issubclass",
    "iter",
    "len",
    "license",
    "list",
    "locals",
    "map",
    "max",
    "memoryview",
    "min",
    "next",
    "object",
    "oct",
    "open",
    "ord",
    "pow",
    "print",
    "property",
    "quit",
    "range",
    "repr",
    "reversed",
    "round",
    "set",
    "setattr",
    "slice",
    "sorted",
    "staticmethod",
    "str",
    "sum",
    "super",
    "tuple",
    "type",
    "vars",
    "zip",
];

/// Everything the file-editing actions need about the file under the cursor.
struct FileCtx<'a> {
    state: &'a WorkspaceState,
    uri: &'a Uri,
    source: &'a str,
    tree: &'a tree_sitter::Tree,
    roots: &'a [PathBuf],
    enc: Encoding,
}

fn is_python_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c.is_alphabetic() || c == '_')
        && chars.all(|c| c.is_alphanumeric() || c == '_')
        && !PY_KEYWORDS.contains(&s)
}

fn is_dotted_identifier(s: &str) -> bool {
    s.split('.').all(is_python_identifier)
}

fn dotted_head(s: &str) -> &str {
    s.split('.').next().unwrap_or(s)
}

fn head_available(name: &str, bound: &std::collections::HashSet<String>) -> bool {
    bound.contains(name) || PY_BUILTIN_TYPES.contains(&name)
}

/// Split `Depends(fn)` / `fastapi.Depends(fn)` into `(callee, fn)` when both are dotted names.
fn split_depends(text: &str) -> Option<(&str, &str)> {
    let (callee, rest) = text.split_once('(')?;
    let inner = rest.strip_suffix(')')?;
    (is_dotted_identifier(callee) && is_dotted_identifier(inner)).then_some((callee, inner))
}

fn doc_edit(uri: &Uri, edits: Vec<TextEdit>) -> TextDocumentEdit {
    TextDocumentEdit {
        text_document: OptionalVersionedTextDocumentIdentifier {
            uri: uri.clone(),
            version: None,
        },
        edits: edits.into_iter().map(OneOf::Left).collect(),
    }
}

fn edits_workspace(docs: Vec<TextDocumentEdit>) -> WorkspaceEdit {
    WorkspaceEdit {
        document_changes: Some(tower_lsp_server::ls_types::DocumentChanges::Edits(docs)),
        ..Default::default()
    }
}

fn line_start(line: u32) -> Range {
    Range {
        start: Position::new(line, 0),
        end: Position::new(line, 0),
    }
}

/// Append `body` after the existing content of `src`, separated by two blank lines.
fn append_edit(src: &str, body: &str, enc: Encoding) -> TextEdit {
    let at = offset_to_position(src.as_bytes(), src.len(), enc);
    let lead = if src.trim().is_empty() {
        ""
    } else if src.ends_with('\n') {
        "\n\n"
    } else {
        "\n\n\n"
    };
    TextEdit {
        range: Range { start: at, end: at },
        new_text: format!("{lead}{body}"),
    }
}

/// The module-level statement (direct child of `module`) containing `byte`, when it starts at
/// column 0.
fn top_level_statement(tree: &tree_sitter::Tree, byte: usize) -> Option<tree_sitter::Node<'_>> {
    let mut node = tree.root_node().descendant_for_byte_range(byte, byte)?;
    loop {
        let parent = node.parent()?;
        if parent.kind() == "module" {
            return (node.start_position().column == 0).then_some(node);
        }
        node = parent;
    }
}

fn bind_targets(
    node: tree_sitter::Node<'_>,
    src: &[u8],
    out: &mut std::collections::HashSet<String>,
) {
    match node.kind() {
        "identifier" => {
            if let Ok(t) = node.utf8_text(src) {
                out.insert(t.to_owned());
            }
        }
        "pattern_list" | "tuple_pattern" | "list_pattern" | "list_splat_pattern" => {
            let mut cur = node.walk();
            for c in node.named_children(&mut cur) {
                bind_targets(c, src, out);
            }
        }
        _ => {}
    }
}

fn import_name_node(n: tree_sitter::Node<'_>) -> Option<tree_sitter::Node<'_>> {
    match n.kind() {
        "aliased_import" => n.child_by_field_name("alias"),
        "dotted_name" => n.named_child(0),
        _ => None,
    }
}

fn collect_bound(
    node: tree_sitter::Node<'_>,
    src: &[u8],
    before: usize,
    out: &mut std::collections::HashSet<String>,
) {
    let mut cur = node.walk();
    for child in node.named_children(&mut cur) {
        if child.start_byte() >= before {
            continue;
        }
        match child.kind() {
            "import_statement" => {
                let mut c2 = child.walk();
                for n in child.named_children(&mut c2) {
                    if let Some(t) = import_name_node(n).and_then(|x| x.utf8_text(src).ok()) {
                        out.insert(t.to_owned());
                    }
                }
            }
            "import_from_statement" => {
                let mut c2 = child.walk();
                for n in child.children_by_field_name("name", &mut c2) {
                    if let Some(t) = import_name_node(n).and_then(|x| x.utf8_text(src).ok()) {
                        out.insert(t.to_owned());
                    }
                }
                let mut c3 = child.walk();
                if child
                    .named_children(&mut c3)
                    .any(|n| n.kind() == "wildcard_import")
                {
                    out.insert("*".to_owned());
                }
            }
            "function_definition" | "class_definition" => {
                if let Some(t) = child
                    .child_by_field_name("name")
                    .and_then(|n| n.utf8_text(src).ok())
                {
                    out.insert(t.to_owned());
                }
            }
            "expression_statement" => {
                let mut c2 = child.walk();
                for n in child.named_children(&mut c2) {
                    let mut assign = n;
                    while assign.kind() == "assignment" {
                        if let Some(left) = assign.child_by_field_name("left") {
                            bind_targets(left, src, out);
                        }
                        match assign.child_by_field_name("right") {
                            Some(r) => assign = r,
                            None => break,
                        }
                    }
                }
            }
            "for_statement" => {
                if let Some(left) = child.child_by_field_name("left") {
                    bind_targets(left, src, out);
                }
                collect_bound(child, src, before, out);
            }
            "if_statement" => {
                // Names imported under `if TYPE_CHECKING:` do not exist at runtime.
                let type_checking = child
                    .child_by_field_name("condition")
                    .and_then(|c| c.utf8_text(src).ok())
                    .is_some_and(|t| t.contains("TYPE_CHECKING"));
                if !type_checking {
                    collect_bound(child, src, before, out);
                }
            }
            "decorated_definition"
            | "try_statement"
            | "with_statement"
            | "while_statement"
            | "block"
            | "else_clause"
            | "elif_clause"
            | "except_clause"
            | "finally_clause" => {
                collect_bound(child, src, before, out);
            }
            _ => {}
        }
    }
}

/// Names bound at module level (imports, assignments, `def`, `class`, `for` targets) by
/// statements starting before byte `before`. A wildcard import adds `"*"`.
fn module_bound_names(
    root: tree_sitter::Node<'_>,
    src: &[u8],
    before: usize,
) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    collect_bound(root, src, before, &mut out);
    out
}

/// Positional/keyword layout around one typed parameter.
struct ParamContext {
    /// The parameter sits after `*` / `*args` (keyword-only).
    kw_only: bool,
    /// An earlier positional parameter has a default.
    earlier_positional_default: bool,
    /// A later positional parameter has no default.
    later_positional_required: bool,
}

fn is_splat_param(p: tree_sitter::Node<'_>) -> bool {
    match p.kind() {
        "keyword_separator" | "list_splat_pattern" | "dictionary_splat_pattern" => true,
        "typed_parameter" => p
            .named_child(0)
            .is_some_and(|c| matches!(c.kind(), "list_splat_pattern" | "dictionary_splat_pattern")),
        _ => false,
    }
}

fn param_context(
    tree: &tree_sitter::Tree,
    src: &[u8],
    start: Position,
    enc: Encoding,
) -> Option<ParamContext> {
    let byte = position_to_offset(src, start, enc);
    let mut node = tree.root_node().descendant_for_byte_range(byte, byte)?;
    while !matches!(node.kind(), "typed_parameter" | "typed_default_parameter") {
        node = node.parent()?;
    }
    let params = node.parent()?;
    if params.kind() != "parameters" {
        return None;
    }
    let mut ctx = ParamContext {
        kw_only: false,
        earlier_positional_default: false,
        later_positional_required: false,
    };
    let (mut star, mut found) = (false, false);
    let mut cur = params.walk();
    for p in params.named_children(&mut cur) {
        if is_splat_param(p) {
            star = true;
            continue;
        }
        if p.id() == node.id() {
            found = true;
            ctx.kw_only = star;
            continue;
        }
        if star {
            continue;
        }
        let has_default = matches!(p.kind(), "default_parameter" | "typed_default_parameter");
        let required = matches!(p.kind(), "identifier" | "typed_parameter");
        if found {
            ctx.later_positional_required |= required;
        } else {
            ctx.earlier_positional_default |= has_default;
        }
    }
    found.then_some(ctx)
}

/// Move the block `block` (whole decorated definition, starting at column 0) so it sits right
/// before `before` (a column-0 position above it). Emits one delete and one insert; the blank
/// lines above the moved block travel with it so spacing is preserved.
fn move_block_edits(
    src: &str,
    block: Range,
    before: Position,
    enc: Encoding,
) -> Option<Vec<TextEdit>> {
    let b = src.as_bytes();
    let start = position_to_offset(b, block.start, enc);
    let mut end = position_to_offset(b, block.end, enc);
    let target = position_to_offset(b, before, enc);
    let at_line_start = |o: usize| o == 0 || b.get(o - 1) == Some(&b'\n');
    if start >= end
        || end > b.len()
        || target >= start
        || !at_line_start(start)
        || !at_line_start(target)
    {
        return None;
    }
    // Extend to the end of the line holding the last statement (trailing comment included).
    while end < b.len() && b[end - 1] != b'\n' {
        end += 1;
    }
    // Blank lines directly above the block.
    let mut gap_start = start;
    while gap_start > 0 {
        let prev = b[..gap_start - 1]
            .iter()
            .rposition(|&c| c == b'\n')
            .map_or(0, |i| i + 1);
        if src[prev..gap_start].trim().is_empty() {
            gap_start = prev;
        } else {
            break;
        }
    }
    if gap_start <= target {
        return None;
    }
    let eol = if src.contains("\r\n") { "\r\n" } else { "\n" };
    let mut moved = src[start..end].to_owned();
    if !moved.ends_with('\n') {
        moved.push_str(eol);
    }
    let gap = &src[gap_start..start];
    if gap.is_empty() {
        moved.push_str(eol);
        moved.push_str(eol);
    } else {
        moved.push_str(gap);
    }
    let range_of = |s: usize, e: usize| Range {
        start: offset_to_position(b, s, enc),
        end: offset_to_position(b, e, enc),
    };
    Some(vec![
        TextEdit {
            range: range_of(gap_start, end),
            new_text: String::new(),
        },
        TextEdit {
            range: range_of(target, target),
            new_text: moved,
        },
    ])
}

/// Length of the closing quote run of a string literal ending at byte `end`.
fn closing_quote_len(src: &str, end: usize) -> Option<usize> {
    let b = src.as_bytes();
    let last = *b.get(end.checked_sub(1)?)?;
    if last != b'"' && last != b'\'' {
        return None;
    }
    if end >= 6 && b[end - 3..end].iter().all(|&c| c == last) {
        Some(3)
    } else {
        Some(1)
    }
}

fn param_name_node(p: tree_sitter::Node<'_>) -> Option<tree_sitter::Node<'_>> {
    match p.kind() {
        "identifier" => Some(p),
        "typed_parameter" | "list_splat_pattern" | "dictionary_splat_pattern" => {
            param_name_node(p.named_child(0)?)
        }
        "default_parameter" | "typed_default_parameter" => p
            .child_by_field_name("name")
            .filter(|n| n.kind() == "identifier"),
        _ => None,
    }
}

/// `identifier` is a use/definition of a plain name (not `.attr` or `kwarg=`).
fn is_name_use(node: tree_sitter::Node<'_>) -> bool {
    let Some(parent) = node.parent() else {
        return true;
    };
    let field = match parent.kind() {
        "attribute" => "attribute",
        "keyword_argument" => "name",
        _ => return true,
    };
    parent
        .child_by_field_name(field)
        .is_none_or(|n| n.id() != node.id())
}

/// `identifier` is a binding occurrence (assignment target, loop var, import, `global`, ...).
fn is_binding(node: tree_sitter::Node<'_>) -> bool {
    let mut child = node;
    let mut cur = node.parent();
    while let Some(p) = cur {
        let field_is = |f: &str| {
            p.child_by_field_name(f)
                .is_some_and(|n| n.id() == child.id())
        };
        match p.kind() {
            "pattern_list"
            | "tuple_pattern"
            | "list_pattern"
            | "list_splat_pattern"
            | "tuple"
            | "list"
            | "parenthesized_expression"
            | "expression_list" => {}
            "as_pattern_target"
            | "delete_statement"
            | "global_statement"
            | "nonlocal_statement"
            | "import_statement"
            | "import_from_statement"
            | "case_pattern" => return true,
            "dotted_name" | "aliased_import" => {}
            "assignment" | "augmented_assignment" | "for_statement" | "for_in_clause" => {
                return field_is("left");
            }
            "named_expression" => return field_is("name"),
            "function_definition" | "class_definition" => return field_is("name"),
            _ => return false,
        }
        child = p;
        cur = p.parent();
    }
    false
}

fn node_text<'s>(node: tree_sitter::Node<'_>, src: &'s [u8]) -> Option<&'s str> {
    node.utf8_text(src).ok()
}

/// True when `name` appears as a plain name anywhere under `node`.
fn mentions_name(node: tree_sitter::Node<'_>, src: &[u8], name: &str) -> bool {
    if node.kind() == "identifier" && is_name_use(node) && node_text(node, src) == Some(name) {
        return true;
    }
    let mut cur = node.walk();
    node.children(&mut cur).any(|c| mentions_name(c, src, name))
}

/// Collect references to `old` under `node`; `false` aborts (rebinding or clash with `new`).
fn rename_walk(
    node: tree_sitter::Node<'_>,
    src: &[u8],
    old: &str,
    new: &str,
    out: &mut Vec<(usize, usize)>,
) -> bool {
    match node.kind() {
        "identifier" => {
            let Some(text) = node_text(node, src) else {
                return false;
            };
            if !is_name_use(node) {
                return true;
            }
            if text == new {
                return false;
            }
            if text == old {
                if is_binding(node) {
                    return false;
                }
                out.push((node.start_byte(), node.end_byte()));
            }
            return true;
        }
        "function_definition" | "lambda" => {
            // The nested function's own name is a binding in this scope.
            if node.kind() == "function_definition"
                && node
                    .child_by_field_name("name")
                    .and_then(|n| node_text(n, src))
                    .is_some_and(|n| n == new || n == old)
            {
                return false;
            }
            if let Some(params) = node.child_by_field_name("parameters") {
                let mut cur = params.walk();
                let shadows = params
                    .named_children(&mut cur)
                    .any(|p| param_name_node(p).and_then(|n| node_text(n, src)) == Some(old));
                if shadows {
                    // The nested scope owns `old`: only defaults and annotations are evaluated
                    // in the enclosing scope.
                    let mut cur = params.walk();
                    for p in params.named_children(&mut cur) {
                        for field in ["value", "type"] {
                            if let Some(c) = p.child_by_field_name(field)
                                && !rename_walk(c, src, old, new, out)
                            {
                                return false;
                            }
                        }
                    }
                    return node
                        .child_by_field_name("return_type")
                        .is_none_or(|r| rename_walk(r, src, old, new, out));
                }
            }
        }
        _ => {}
    }
    let mut cur = node.walk();
    node.children(&mut cur)
        .all(|c| rename_walk(c, src, old, new, out))
}

/// The `function_definition` whose decorated block or name starts at `handler_range.start`.
fn find_handler_func<'t>(
    src: &str,
    tree: &'t tree_sitter::Tree,
    handler_range: Range,
    enc: Encoding,
) -> Option<tree_sitter::Node<'t>> {
    let start = position_to_offset(src.as_bytes(), handler_range.start, enc);
    let mut node = tree.root_node().descendant_for_byte_range(start, start)?;
    loop {
        if node.kind() == "function_definition"
            && (node.start_byte() == start
                || node
                    .child_by_field_name("name")
                    .is_some_and(|n| n.start_byte() == start))
        {
            return Some(node);
        }
        node = node.parent()?;
    }
}

/// Whitespace before `off` on its line, when nothing else precedes it.
fn leading_blank(src: &str, off: usize) -> Option<&str> {
    let ls = src[..off].rfind('\n').map_or(0, |i| i + 1);
    let pre = &src[ls..off];
    pre.chars().all(|c| c == ' ' || c == '\t').then_some(pre)
}

/// Edit that adds the parameter `name: str` (no default) to the handler signature, keeping the
/// result valid Python and matching the layout of the existing parameters. `None` when the
/// signature has errors, the new name would capture a free name used in the body, or a
/// default-less parameter cannot legally be added (defaults before `/`).
fn param_insert_edit(
    src: &str,
    tree: &tree_sitter::Tree,
    handler_range: Range,
    name: &str,
    enc: Encoding,
) -> Option<TextEdit> {
    let sb = src.as_bytes();
    let func = find_handler_func(src, tree, handler_range, enc)?;
    if func.has_error() || !is_python_identifier(name) {
        return None;
    }
    let params = func.child_by_field_name("parameters")?;
    let body = func.child_by_field_name("body")?;
    if mentions_name(body, sb, name) {
        return None;
    }

    let mut items: Vec<tree_sitter::Node<'_>> = vec![];
    let mut close = None;
    let mut trailing_comma = false;
    let mut cur = params.walk();
    for c in params.children(&mut cur) {
        match c.kind() {
            "(" | "comment" => {}
            ")" => close = Some(c),
            "," => trailing_comma = true,
            _ => {
                items.push(c);
                trailing_comma = false;
            }
        }
    }
    let close = close?;

    // A new parameter has no default: it goes before the first defaulted parameter, splat or
    // bare `*`, and never before `/` (it would become positional-only).
    let mut seen_default = false;
    let mut anchor: Option<tree_sitter::Node<'_>> = None;
    for it in &items {
        let has_default = matches!(it.kind(), "default_parameter" | "typed_default_parameter");
        if it.kind() == "positional_separator" && seen_default {
            return None;
        }
        if (has_default || is_splat_param(*it)) && anchor.is_none() {
            anchor = Some(*it);
        }
        seen_default |= has_default;
    }

    let pos = |off: usize| offset_to_position(sb, off, enc);
    let eol = if src.contains("\r\n") { "\r\n" } else { "\n" };
    let decl = format!("{name}: str");
    let insert = |off: usize, text: String| TextEdit {
        range: Range {
            start: pos(off),
            end: pos(off),
        },
        new_text: text,
    };

    if let Some(node) = anchor {
        return Some(match leading_blank(src, node.start_byte()) {
            Some(indent) => insert(
                node.start_byte() - indent.len(),
                format!("{indent}{decl},{eol}"),
            ),
            None => insert(node.start_byte(), format!("{decl}, ")),
        });
    }
    let Some(last) = items.last() else {
        return Some(insert(close.start_byte(), decl));
    };
    if let Some(close_indent) = leading_blank(src, close.start_byte())
        && let Some(indent) = leading_blank(src, last.start_byte())
    {
        return Some(if trailing_comma {
            insert(
                close.start_byte() - close_indent.len(),
                format!("{indent}{decl},{eol}"),
            )
        } else {
            insert(last.end_byte(), format!(",{eol}{indent}{decl}"))
        });
    }
    let lead = if !trailing_comma {
        ", "
    } else if src[..close.start_byte()].ends_with(char::is_whitespace) {
        ""
    } else {
        " "
    };
    Some(insert(close.start_byte(), format!("{lead}{decl}")))
}

/// Edits that rename parameter `old` to `new` in the signature of the function starting at
/// `handler_range` and in every reference inside its body, in descending offset order.
/// `None` when the rename is not provably safe: the function is not found or has syntax
/// errors, `old` is not a parameter or is rebound, or `new` is already used in the function.
pub fn param_rename_edits(
    src: &str,
    tree: &tree_sitter::Tree,
    handler_range: Range,
    old: &str,
    new: &str,
    enc: Encoding,
) -> Option<Vec<TextEdit>> {
    if old == new || !is_python_identifier(new) {
        return None;
    }
    let sb = src.as_bytes();
    let func = find_handler_func(src, tree, handler_range, enc)?;
    if func.has_error() {
        return None;
    }
    let params = func.child_by_field_name("parameters")?;
    let body = func.child_by_field_name("body")?;
    if mentions_name(params, sb, new)
        || func
            .child_by_field_name("return_type")
            .is_some_and(|r| mentions_name(r, sb, new))
    {
        return None;
    }
    let mut sites: Vec<(usize, usize)> = Vec::new();
    let mut cur = params.walk();
    for p in params.named_children(&mut cur) {
        if let Some(name) = param_name_node(p)
            && node_text(name, sb) == Some(old)
        {
            if !sites.is_empty() {
                return None;
            }
            sites.push((name.start_byte(), name.end_byte()));
        }
    }
    if sites.is_empty() || !rename_walk(body, sb, old, new, &mut sites) {
        return None;
    }
    sites.sort_unstable_by(|a, b| b.cmp(a));
    sites.dedup();
    Some(
        sites
            .into_iter()
            .map(|(s, e)| TextEdit {
                range: Range {
                    start: offset_to_position(sb, s, enc),
                    end: offset_to_position(sb, e, enc),
                },
                new_text: new.to_owned(),
            })
            .collect(),
    )
}

/// "Extract to named dependency" actions (same-file, plus a workspace variant when a sibling
/// `deps.py` exists). Offered only when the alias is provably valid at module level.
fn extract_dependency_actions(
    ctx: &FileCtx,
    facts: &crate::state::FileFacts,
    cursor: Range,
    defined_deps: &std::collections::HashSet<String>,
) -> Vec<CodeAction> {
    let sb = ctx.source.as_bytes();
    let mut out = vec![];
    for ap in &facts.annotated_params {
        if !ap.is_annotated || ap.has_extra_args || ap.type_text.is_empty() {
            continue;
        }
        let r = ap.annotation_range;
        if !position_in_range(cursor.start, r.start, r.end)
            && !position_in_range(cursor.end, r.start, r.end)
        {
            continue;
        }
        let Some((callee, dep_fn)) = split_depends(&ap.depends_text) else {
            continue;
        };
        if !defined_deps.contains(dep_fn) || !is_dotted_identifier(&ap.type_text) {
            continue;
        }
        let alias = format!(
            "{}Dep",
            ap.type_text.rsplit('.').next().unwrap_or(&ap.type_text)
        );
        let canonical = format!("Annotated[{}, {}]", ap.type_text, ap.depends_text);
        let all_bound = module_bound_names(ctx.tree.root_node(), sb, usize::MAX);
        if all_bound.contains(&alias) || all_bound.contains("*") {
            continue;
        }
        let matches: Vec<&crate::state::AnnotatedParam> = facts
            .annotated_params
            .iter()
            .filter(|p| {
                p.is_annotated
                    && !p.has_extra_args
                    && p.type_text == ap.type_text
                    && p.depends_text == ap.depends_text
            })
            .collect();
        // The alias goes before the first module-level statement that uses it.
        let mut insert_byte = usize::MAX;
        let mut placeable = true;
        for p in &matches {
            let off = position_to_offset(sb, p.annotation_range.start, ctx.enc);
            match top_level_statement(ctx.tree, off) {
                Some(n) => insert_byte = insert_byte.min(n.start_byte()),
                None => placeable = false,
            }
        }
        if !placeable || insert_byte == usize::MAX {
            continue;
        }
        let bound_before = module_bound_names(ctx.tree.root_node(), sb, insert_byte);
        let heads = [
            dotted_head(&ap.type_text),
            dotted_head(callee),
            dotted_head(dep_fn),
        ];
        if !heads.iter().all(|h| head_available(h, &bound_before)) {
            continue;
        }
        let mut edits: Vec<TextEdit> = matches
            .iter()
            .map(|p| TextEdit {
                range: p.annotation_range,
                new_text: alias.clone(),
            })
            .collect();
        edits.sort_by(|a, b| {
            (b.range.start.line, b.range.start.character)
                .cmp(&(a.range.start.line, a.range.start.character))
        });
        if !bound_before.contains("Annotated") {
            edits.push(TextEdit {
                range: line_start(import_insert_line(ctx.source)),
                new_text: "from typing import Annotated\n".to_owned(),
            });
        }
        edits.push(TextEdit {
            range: Range {
                start: offset_to_position(sb, insert_byte, ctx.enc),
                end: offset_to_position(sb, insert_byte, ctx.enc),
            },
            new_text: format!("{alias} = {canonical}\n\n\n"),
        });
        out.push(CodeAction {
            title: format!("Extract to named dependency `{alias}`"),
            kind: Some(CodeActionKind::REFACTOR_EXTRACT),
            edit: Some(edits_workspace(vec![doc_edit(ctx.uri, edits)])),
            ..Default::default()
        });
        if let Some(ws) = workspace_extract_action(ctx, facts, ap, &alias, &canonical) {
            out.push(ws);
        }
    }
    out
}

/// Workspace variant: define the alias in the sibling `deps.py`/`dependencies.py` (adding any
/// missing imports there) and import it into every file that spells the same annotation.
fn workspace_extract_action(
    ctx: &FileCtx,
    facts: &crate::state::FileFacts,
    ap: &crate::state::AnnotatedParam,
    alias: &str,
    canonical: &str,
) -> Option<CodeAction> {
    let target_uri = find_dependency_file(ctx.uri, ctx.state)?;
    if &target_uri == ctx.uri {
        return None;
    }
    let target_src = ctx.state.file_sources.get(&target_uri)?.clone();
    let target_tree = parse_file(target_src.as_bytes());
    let tbound = module_bound_names(target_tree.root_node(), target_src.as_bytes(), usize::MAX);
    if tbound.contains(alias) || tbound.contains("*") {
        return None;
    }
    let module = python_module_path(&target_uri, ctx.roots)?;
    let (callee, dep_fn) = split_depends(&ap.depends_text)?;

    // What each head name denotes in the originating file; `None` when unknown, which limits
    // the rewrite to this file.
    let origin_bound = module_bound_names(ctx.tree.root_node(), ctx.source.as_bytes(), usize::MAX);
    let heads = [
        dotted_head(&ap.type_text),
        dotted_head(callee),
        dotted_head(dep_fn),
    ];
    let origin_res: Option<Vec<HeadRes>> = heads
        .iter()
        .map(|h| resolve_head(ctx.uri, facts, &origin_bound, h, ctx.roots))
        .collect();

    let mut imports = String::new();
    for name in [heads[0], "Annotated", heads[1], heads[2]] {
        if tbound.contains(name) && name != "Annotated" {
            // The target already binds the name: it must denote what the annotation means.
            let target_facts = ctx.state.file_facts.get(&target_uri)?;
            let here = resolve_head(&target_uri, &target_facts, &tbound, name, ctx.roots)?;
            let idx = heads.iter().position(|h| *h == name)?;
            if origin_res.as_ref()?.get(idx) != Some(&here) {
                return None;
            }
            continue;
        }
        if head_available(name, &tbound) {
            continue;
        }
        let line = if name == "Annotated" {
            "from typing import Annotated\n".to_owned()
        } else {
            if facts.import_alias_originals.contains_key(name) {
                return None;
            }
            let m = facts.imported_from.get(name)?;
            if m.starts_with('.') {
                return None;
            }
            format!("from {m} import {name}\n")
        };
        if !imports.contains(&line) {
            imports.push_str(&line);
        }
    }

    let mut keys: Vec<Uri> = ctx
        .state
        .file_facts
        .iter()
        .map(|e| e.key().clone())
        .collect();
    keys.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    let mut docs: Vec<TextDocumentEdit> = vec![];
    for file_uri in &keys {
        // The alias lives at the end of the target file, after its own annotations.
        if file_uri == &target_uri {
            continue;
        }
        let Some(file_src) = ctx.state.file_sources.get(file_uri).map(|s| s.clone()) else {
            continue;
        };
        let Some(file_facts) = ctx.state.file_facts.get(file_uri) else {
            continue;
        };
        let mut edits: Vec<TextEdit> = file_facts
            .annotated_params
            .iter()
            .filter(|p| {
                p.is_annotated
                    && !p.has_extra_args
                    && p.type_text == ap.type_text
                    && p.depends_text == ap.depends_text
            })
            .map(|p| TextEdit {
                range: p.annotation_range,
                new_text: alias.to_owned(),
            })
            .collect();
        if edits.is_empty() {
            continue;
        }
        let tree = parse_file(file_src.as_bytes());
        let bound = module_bound_names(tree.root_node(), file_src.as_bytes(), usize::MAX);
        if bound.contains(alias) || bound.contains("*") {
            continue;
        }
        // Same spelling is not enough: every name must resolve to the same definition.
        if file_uri != ctx.uri {
            let Some(origin) = &origin_res else {
                continue;
            };
            let same = heads.iter().zip(origin).all(|(h, o)| {
                resolve_head(file_uri, &file_facts, &bound, h, ctx.roots).as_ref() == Some(o)
            });
            if !same {
                continue;
            }
        }
        edits.sort_by(|a, b| {
            (b.range.start.line, b.range.start.character)
                .cmp(&(a.range.start.line, a.range.start.character))
        });
        edits.push(TextEdit {
            range: line_start(import_insert_line(&file_src)),
            new_text: format!("from {module} import {alias}\n"),
        });
        docs.push(doc_edit(file_uri, edits));
    }
    if docs.is_empty() {
        return None;
    }
    let mut target_edits = vec![];
    if !imports.is_empty() {
        target_edits.push(TextEdit {
            range: line_start(import_insert_line(&target_src)),
            new_text: imports,
        });
    }
    target_edits.push(append_edit(
        &target_src,
        &format!("{alias} = {canonical}\n"),
        ctx.enc,
    ));
    docs.push(doc_edit(&target_uri, target_edits));
    Some(CodeAction {
        title: format!("Extract to named dependency `{alias}` (workspace)"),
        kind: Some(CodeActionKind::REFACTOR_EXTRACT),
        edit: Some(edits_workspace(docs)),
        ..Default::default()
    })
}

/// What a head name of an annotation denotes in one file.
#[derive(Debug, PartialEq, Eq)]
enum HeadRes {
    Builtin,
    /// Definition `name` in absolute module `module`.
    Def {
        module: String,
        name: String,
    },
}

/// Resolve `head` through the file's imports (relative ones made absolute), its own module
/// level definitions, or the builtin types. `None` when it cannot be established.
fn resolve_head(
    uri: &Uri,
    facts: &crate::state::FileFacts,
    bound: &std::collections::HashSet<String>,
    head: &str,
    roots: &[PathBuf],
) -> Option<HeadRes> {
    if let Some(m) = facts.imported_from.get(head) {
        let name = facts
            .import_alias_originals
            .get(head)
            .map_or(head, String::as_str);
        return Some(HeadRes::Def {
            module: absolute_module(uri, m, roots)?,
            name: name.to_owned(),
        });
    }
    if bound.contains(head) {
        return Some(HeadRes::Def {
            module: python_module_path(uri, roots)?,
            name: head.to_owned(),
        });
    }
    PY_BUILTIN_TYPES.contains(&head).then_some(HeadRes::Builtin)
}

/// Make `module` (possibly relative, as written in `from .x import y`) absolute for `uri`.
fn absolute_module(uri: &Uri, module: &str, roots: &[PathBuf]) -> Option<String> {
    let dots = module.chars().take_while(|c| *c == '.').count();
    if dots == 0 {
        return Some(module.to_owned());
    }
    let own = python_module_path(uri, roots)?;
    let mut parts: Vec<&str> = own.split('.').collect();
    let is_init = uri_to_path(uri)?
        .file_stem()
        .is_some_and(|s| s == "__init__");
    if !is_init {
        parts.pop();
    }
    for _ in 1..dots {
        parts.pop()?;
    }
    let rest = &module[dots..];
    if !rest.is_empty() {
        parts.extend(rest.split('.'));
    }
    (!parts.is_empty()).then(|| parts.join("."))
}

/// Build the "Create dependency `{name}`" code action.
/// Appends a stub to `deps.py` (with an import) when one exists next to the handler file,
/// or inserts the stub above the module-level statement that references it. Offered only for a
/// bare identifier that is not bound anywhere at module level.
fn build_create_dependency_action(
    ctx: &FileCtx,
    dep_name: &str,
    dep_start: Position,
) -> Option<CodeAction> {
    if !is_python_identifier(dep_name) {
        return None;
    }
    let sb = ctx.source.as_bytes();
    let bound = module_bound_names(ctx.tree.root_node(), sb, usize::MAX);
    if bound.contains(dep_name) || bound.contains("*") {
        return None;
    }
    // Builtins (`dict`) resolve already, and a name bound in an enclosing function (a factory
    // parameter, a local) is not a module-level dependency.
    if PY_BUILTINS.contains(&dep_name)
        || binds_in_enclosing_function(
            ctx.tree,
            sb,
            position_to_offset(sb, dep_start, ctx.enc),
            dep_name,
        )
    {
        return None;
    }
    let stmt = top_level_statement(ctx.tree, position_to_offset(sb, dep_start, ctx.enc))?;

    if let Some(deps_uri) = find_deps_file(ctx.uri, ctx.state)
        && &deps_uri != ctx.uri
    {
        let deps_src = ctx.state.file_sources.get(&deps_uri)?.clone();
        let deps_tree = parse_file(deps_src.as_bytes());
        let deps_bound = module_bound_names(deps_tree.root_node(), deps_src.as_bytes(), usize::MAX);
        if deps_bound.contains(dep_name) {
            return None;
        }
        let module = python_module_path(&deps_uri, ctx.roots)?;
        let stub = append_edit(&deps_src, &format!("def {dep_name}():\n    ...\n"), ctx.enc);
        let import = TextEdit {
            range: line_start(import_insert_line(ctx.source)),
            new_text: format!("from {module} import {dep_name}\n"),
        };
        return Some(CodeAction {
            title: format!("Create dependency `{dep_name}` in {module}"),
            kind: Some(CodeActionKind::QUICKFIX),
            edit: Some(edits_workspace(vec![
                doc_edit(&deps_uri, vec![stub]),
                doc_edit(ctx.uri, vec![import]),
            ])),
            is_preferred: Some(true),
            ..Default::default()
        });
    }

    let at = offset_to_position(sb, stmt.start_byte(), ctx.enc);
    Some(CodeAction {
        title: format!("Create dependency `{dep_name}` above handler"),
        kind: Some(CodeActionKind::QUICKFIX),
        edit: Some(edits_workspace(vec![doc_edit(
            ctx.uri,
            vec![TextEdit {
                range: Range { start: at, end: at },
                new_text: format!("def {dep_name}():\n    ...\n\n\n"),
            }],
        )])),
        is_preferred: Some(true),
        ..Default::default()
    })
}

/// `name` is a parameter or a local binding of a function or lambda enclosing `byte`.
fn binds_in_enclosing_function(
    tree: &tree_sitter::Tree,
    src: &[u8],
    byte: usize,
    name: &str,
) -> bool {
    fn binds_locally(node: tree_sitter::Node<'_>, src: &[u8], name: &str) -> bool {
        if node.kind() == "identifier"
            && is_name_use(node)
            && is_binding(node)
            && node_text(node, src) == Some(name)
        {
            return true;
        }
        let mut cur = node.walk();
        node.children(&mut cur).any(|c| binds_locally(c, src, name))
    }
    let mut node = tree.root_node().descendant_for_byte_range(byte, byte);
    while let Some(n) = node {
        if matches!(n.kind(), "function_definition" | "lambda") {
            let is_param = n.child_by_field_name("parameters").is_some_and(|ps| {
                let mut cur = ps.walk();
                ps.named_children(&mut cur)
                    .any(|p| param_name_node(p).and_then(|x| node_text(x, src)) == Some(name))
            });
            if is_param
                || n.child_by_field_name("body")
                    .is_some_and(|b| binds_locally(b, src, name))
            {
                return true;
            }
        }
        node = n.parent();
    }
    false
}

/// Names a route block evaluates when it is defined: decorators, parameter defaults and
/// annotations, and the return annotation (the body runs later).
fn eager_uses(node: tree_sitter::Node<'_>, src: &[u8], out: &mut Vec<String>) {
    fn uses(node: tree_sitter::Node<'_>, src: &[u8], out: &mut Vec<String>) {
        if node.kind() == "identifier"
            && is_name_use(node)
            && !is_binding(node)
            && let Some(t) = node_text(node, src)
        {
            out.push(t.to_owned());
        }
        let mut cur = node.walk();
        for c in node.children(&mut cur) {
            uses(c, src, out);
        }
    }
    match node.kind() {
        "decorated_definition" => {
            let mut cur = node.walk();
            for c in node.named_children(&mut cur) {
                if c.kind() == "decorator" {
                    uses(c, src, out);
                } else {
                    eager_uses(c, src, out);
                }
            }
        }
        "function_definition" => {
            if let Some(params) = node.child_by_field_name("parameters") {
                let mut cur = params.walk();
                for p in params.named_children(&mut cur) {
                    for field in ["type", "value"] {
                        if let Some(c) = p.child_by_field_name(field) {
                            uses(c, src, out);
                        }
                    }
                }
            }
            if let Some(r) = node.child_by_field_name("return_type") {
                uses(r, src, out);
            }
        }
        _ => {}
    }
}

/// Moving the module-level block `block` to `before` keeps every name it evaluates at
/// definition time bound (a wildcard import proves nothing about a specific name).
fn move_keeps_names_bound(
    tree: &tree_sitter::Tree,
    src: &str,
    block: Range,
    before: Position,
    enc: Encoding,
) -> bool {
    let sb = src.as_bytes();
    let start = position_to_offset(sb, block.start, enc);
    let target = position_to_offset(sb, before, enc);
    let root = tree.root_node();
    let mut cur = root.walk();
    let Some(moved) = root
        .named_children(&mut cur)
        .find(|n| n.start_byte() == start)
    else {
        return false;
    };

    let bound = module_bound_names(root, sb, target);
    let mut used = vec![];
    eager_uses(moved, sb, &mut used);
    used.iter()
        .all(|n| bound.contains(n) || PY_BUILTINS.contains(&n.as_str()))
}

/// Edit for the env file `env_uri`: a plain edit when it exists, else create it first.
fn env_file_edit(env_uri: &Uri, exists: bool, at: Range, text: String) -> WorkspaceEdit {
    use tower_lsp_server::ls_types::{
        CreateFile, CreateFileOptions, DocumentChangeOperation, ResourceOp,
    };
    let doc = doc_edit(
        env_uri,
        vec![TextEdit {
            range: at,
            new_text: text,
        }],
    );
    if exists {
        return edits_workspace(vec![doc]);
    }
    WorkspaceEdit {
        document_changes: Some(tower_lsp_server::ls_types::DocumentChanges::Operations(
            vec![
                DocumentChangeOperation::Op(ResourceOp::Create(CreateFile {
                    uri: env_uri.clone(),
                    options: Some(CreateFileOptions {
                        overwrite: Some(false),
                        ignore_if_exists: Some(true),
                    }),
                    annotation_id: None,
                })),
                DocumentChangeOperation::Edit(doc),
            ],
        )),
        ..Default::default()
    }
}

/// Convert a workspace file URI to a dotted Python module path relative to the deepest
/// enclosing root (source roots first, so `src/app/models.py` is `app.models`).
fn python_module_path(uri: &Uri, roots: &[PathBuf]) -> Option<String> {
    let file_path = uri_to_path(uri)?;
    let rel = roots
        .iter()
        .filter_map(|r| file_path.strip_prefix(r).ok())
        .min_by_key(|p| p.components().count())?;
    let without_ext = rel.with_extension("");
    let parts: Vec<&str> = without_ext
        .components()
        .filter_map(|c| c.as_os_str().to_str())
        .filter(|s| *s != "__init__")
        .collect();
    if parts.is_empty() || !parts.iter().all(|s| is_python_identifier(s)) {
        return None;
    }
    Some(parts.join("."))
}

/// Resolve an absolute dotted module path to an indexed workspace file under any root.
fn module_path_to_uri(module_path: &str, roots: &[PathBuf], state: &WorkspaceState) -> Option<Uri> {
    // Relative imports (starting with '.') can't be resolved to an absolute path
    if module_path.starts_with('.') {
        return None;
    }
    let rel: PathBuf = module_path.split('.').collect();
    roots.iter().find_map(|root| {
        let uri = path_to_uri(&root.join(&rel).with_extension("py"))?;
        state.file_facts.contains_key(&uri).then_some(uri)
    })
}

fn is_camel_case(s: &str) -> bool {
    // Reject generic types (Optional[X], List[X], etc.) — they contain brackets/commas
    if s.contains(['[', ']', ',', ' ']) {
        return false;
    }
    s.chars().next().map(|c| c.is_uppercase()).unwrap_or(false)
}

/// Resolve the target file for "Create model": imports-first, then schemas.py fallback.
/// Imports-first: if the current file already imports from a workspace module that has Pydantic
/// models, use that module as the target. Sorted for determinism when multiple candidates match.
/// Otherwise use `schemas.py` in the same directory.
fn resolve_create_model_target(
    imported_from: &std::collections::HashMap<String, String>,
    current_uri: &Uri,
    roots: &[PathBuf],
    state: &WorkspaceState,
) -> Option<Uri> {
    let mut candidates: Vec<_> = imported_from
        .values()
        .filter_map(|module_path| {
            let candidate_uri = module_path_to_uri(module_path, roots, state)?;
            let facts = state.file_facts.get(&candidate_uri)?;
            if facts.models.is_empty() {
                return None;
            }
            Some((module_path.clone(), candidate_uri))
        })
        .collect();
    candidates.sort_by(|a, b| a.0.cmp(&b.0));
    if let Some((_, uri)) = candidates.into_iter().next() {
        return Some(uri);
    }
    let current_path = uri_to_path(current_uri)?;
    path_to_uri(&current_path.parent()?.join("schemas.py"))
}

/// "Create model": append `class Name(BaseModel)` to the target (creating it when missing on
/// disk), importing `BaseModel` there as needed, and import the model into the referencing
/// file when `import_in_handler`.
fn build_create_model_action(
    ctx: &FileCtx,
    model_name: &str,
    target_uri: &Uri,
    import_in_handler: bool,
) -> Option<CodeAction> {
    use tower_lsp_server::ls_types::{
        CreateFile, CreateFileOptions, DocumentChangeOperation, ResourceOp,
    };

    if target_uri == ctx.uri {
        return None;
    }
    let target_module = python_module_path(target_uri, ctx.roots)?;
    let target_path = uri_to_path(target_uri)?;
    let existing: Option<String> = if let Some(s) = ctx.state.file_sources.get(target_uri) {
        Some(s.clone())
    } else if std::fs::metadata(&target_path).is_ok() {
        Some(std::fs::read_to_string(&target_path).ok()?)
    } else {
        None
    };
    let handler_doc = import_in_handler.then(|| {
        doc_edit(
            ctx.uri,
            vec![TextEdit {
                range: line_start(import_insert_line(ctx.source)),
                new_text: format!("from {target_module} import {model_name}\n"),
            }],
        )
    });
    let class_body = format!("class {model_name}(BaseModel):\n    pass\n");

    let document_changes = if let Some(target_src) = existing {
        let tree = parse_file(target_src.as_bytes());
        let bound = module_bound_names(tree.root_node(), target_src.as_bytes(), usize::MAX);
        if bound.contains(model_name) {
            return None;
        }
        let mut edits = vec![];
        if !bound.contains("BaseModel") && !bound.contains("*") {
            edits.push(TextEdit {
                range: line_start(import_insert_line(&target_src)),
                new_text: "from pydantic import BaseModel\n".to_owned(),
            });
        }
        edits.push(append_edit(&target_src, &class_body, ctx.enc));
        let mut docs = vec![doc_edit(target_uri, edits)];
        docs.extend(handler_doc);
        tower_lsp_server::ls_types::DocumentChanges::Edits(docs)
    } else {
        if !ctx
            .state
            .can_create_files
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return None;
        }
        let mut ops = vec![
            DocumentChangeOperation::Op(ResourceOp::Create(CreateFile {
                uri: target_uri.clone(),
                options: Some(CreateFileOptions {
                    overwrite: Some(false),
                    ignore_if_exists: Some(true),
                }),
                annotation_id: None,
            })),
            DocumentChangeOperation::Edit(doc_edit(
                target_uri,
                vec![TextEdit {
                    range: line_start(0),
                    new_text: format!("from pydantic import BaseModel\n\n\n{class_body}"),
                }],
            )),
        ];
        ops.extend(handler_doc.map(DocumentChangeOperation::Edit));
        tower_lsp_server::ls_types::DocumentChanges::Operations(ops)
    };

    Some(CodeAction {
        title: format!("Create model `{model_name}` in {target_module}"),
        kind: Some(CodeActionKind::QUICKFIX),
        edit: Some(WorkspaceEdit {
            document_changes: Some(document_changes),
            ..Default::default()
        }),
        ..Default::default()
    })
}

/// Extract the longest common path prefix (at segment boundaries, literal segments only).
/// Stops at the first parameterized segment `{...}`. Returns "" when no common prefix exists.
fn longest_common_literal_path_prefix(paths: &[&str]) -> String {
    if paths.is_empty() {
        return String::new();
    }
    let segments_per_path: Vec<Vec<&str>> = paths
        .iter()
        .map(|p| p.split('/').filter(|s| !s.is_empty()).collect())
        .collect();
    let min_len = segments_per_path.iter().map(|s| s.len()).min().unwrap_or(0);
    let mut common: Vec<&str> = Vec::new();
    for i in 0..min_len {
        let seg = segments_per_path[0][i];
        if seg.contains('{') {
            break;
        }
        if segments_per_path.iter().all(|s| s.get(i) == Some(&seg)) {
            common.push(seg);
        } else {
            break;
        }
    }
    if common.is_empty() {
        return String::new();
    }
    format!("/{}", common.join("/"))
}

/// Find the decorator line that contains the path string at `path_range`.
/// For single-line decorators the path line IS the decorator line; for multi-line, scan backward.
fn find_decorator_line_for_path(lines: &[&str], path_range: Range) -> Option<usize> {
    let path_line = path_range.start.line as usize;
    if lines
        .get(path_line)
        .is_some_and(|l| l.trim_start().starts_with('@'))
    {
        return Some(path_line);
    }
    (0..path_line).rev().find(|&i| {
        lines
            .get(i)
            .is_some_and(|l| l.trim_start().starts_with('@'))
    })
}

/// Return the range of `object_name` in a decorator line `@{object_name}.method(...)`.
fn find_object_range_in_decorator(line: &str, object_name: &str, line_num: u32) -> Option<Range> {
    let at_pos = line.find('@')?;
    let after_at = &line[at_pos + 1..];
    if !after_at.starts_with(object_name) {
        return None;
    }
    let next_idx = at_pos + 1 + object_name.len();
    if !line
        .get(next_idx..)
        .is_some_and(|rest| rest.starts_with('.'))
    {
        return None;
    }
    Some(Range {
        start: Position::new(line_num, (at_pos + 1) as u32),
        end: Position::new(line_num, next_idx as u32),
    })
}

/// A router variable name derived from `prefix` that nothing in the module mentions.
fn fresh_router_name(root: tree_sitter::Node<'_>, src: &[u8], prefix: &str) -> String {
    let seg = prefix
        .rsplit('/')
        .find(|s| !s.is_empty() && !s.contains('{'))
        .unwrap_or("sub");
    let ident: String = seg
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut base = format!("{ident}_router");
    if !is_python_identifier(&base) {
        base = format!("_{base}");
    }
    if !is_python_identifier(&base) {
        base = "sub_router".to_owned();
    }
    let mut name = base.clone();
    let mut n = 2;
    while mentions_name(root, src, &name) {
        name = format!("{base}{n}");
        n += 1;
    }
    name
}

/// True when `record`'s handler is bound to several routes whose path-parameter sets differ
/// (stacked `@get("/a/{x}") @get("/b/{y}")`): one signature cannot satisfy them all, so adding
/// parameters would turn every route into a 422.
pub fn handler_has_divergent_params(
    linked: &crate::state::Linked,
    record: &crate::state::RouteRecord,
) -> bool {
    let names = |r: &crate::state::RouteRecord| {
        r.path_params
            .iter()
            .map(|p| p.name.clone())
            .collect::<std::collections::BTreeSet<_>>()
    };
    let mine = names(record);
    linked.route_index.values().flat_map(|v| v.iter()).any(|r| {
        r.handler.uri == record.handler.uri
            && r.handler.range == record.handler.range
            && names(r) != mine
    })
}

/// Names bound by imports that run at import time: module-level statements, including those
/// inside `try`/`else`/`if` blocks, but not under `if TYPE_CHECKING:` nor inside a function or
/// class. `*` stands for a wildcard import.
fn runtime_imported_names(
    tree: &tree_sitter::Tree,
    src: &[u8],
) -> std::collections::HashSet<String> {
    fn text(n: tree_sitter::Node, src: &[u8]) -> String {
        n.utf8_text(src).unwrap_or_default().to_owned()
    }
    fn is_type_checking(cond: tree_sitter::Node, src: &[u8]) -> bool {
        let t = text(cond, src);
        t == "TYPE_CHECKING" || t.ends_with(".TYPE_CHECKING")
    }
    fn walk(node: tree_sitter::Node, src: &[u8], out: &mut std::collections::HashSet<String>) {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            match child.kind() {
                "import_from_statement" => {
                    let mut c = child.walk();
                    for name in child.children_by_field_name("name", &mut c) {
                        match name.kind() {
                            "aliased_import" => {
                                if let Some(a) = name.child_by_field_name("alias") {
                                    out.insert(text(a, src));
                                }
                            }
                            _ => {
                                out.insert(text(name, src));
                            }
                        }
                    }
                    let mut c = child.walk();
                    if child
                        .children(&mut c)
                        .any(|n| n.kind() == "wildcard_import")
                    {
                        out.insert("*".to_owned());
                    }
                }
                "import_statement" => {
                    let mut c = child.walk();
                    for name in child.children_by_field_name("name", &mut c) {
                        let bound = match name.kind() {
                            "aliased_import" => name.child_by_field_name("alias"),
                            _ => name.child(0),
                        };
                        if let Some(b) = bound {
                            out.insert(text(b, src));
                        }
                    }
                }
                "if_statement" => {
                    let guarded = child
                        .child_by_field_name("condition")
                        .is_some_and(|c| is_type_checking(c, src));
                    if let Some(body) = child.child_by_field_name("consequence")
                        && !guarded
                    {
                        walk(body, src, out);
                    }
                    let mut c = child.walk();
                    for alt in child.children_by_field_name("alternative", &mut c) {
                        walk(alt, src, out);
                    }
                }
                "try_statement" | "elif_clause" | "else_clause" | "except_clause"
                | "finally_clause" | "block" | "with_statement" => walk(child, src, out),
                _ => {}
            }
        }
    }
    let mut out = std::collections::HashSet::new();
    walk(tree.root_node(), src, &mut out);
    out
}

/// Line at which module-level code that must run after the routers are built begins: the
/// first top-level `if __name__ == ...:` block, or the trailing run of `*.run(...)` calls.
/// The insertion goes on the line after the statement preceding it; `None` when the module
/// has no such tail (or nothing precedes it).
fn include_insert_line_before_tail(root: tree_sitter::Node, src: &[u8]) -> Option<u32> {
    let mut cursor = root.walk();
    let top: Vec<tree_sitter::Node> = root.named_children(&mut cursor).collect();
    let is_run_call = |n: &tree_sitter::Node| {
        n.kind() == "expression_statement"
            && n.named_child(0).is_some_and(|e| {
                e.kind() == "call"
                    && e.child_by_field_name("function").is_some_and(|f| {
                        f.utf8_text(src)
                            .is_ok_and(|t| t.ends_with(".run") || t == "run")
                    })
            })
    };
    let is_main_guard = |n: &tree_sitter::Node| {
        n.kind() == "if_statement"
            && n.child_by_field_name("condition")
                .and_then(|c| c.utf8_text(src).ok())
                .is_some_and(|t| t.contains("__name__"))
    };
    let mut tail = top.iter().position(is_main_guard);
    if tail.is_none() {
        let mut i = top.len();
        while i > 0 && is_run_call(&top[i - 1]) {
            i -= 1;
        }
        if i < top.len() {
            tail = Some(i);
        }
    }
    let prev = top.get(tail?.checked_sub(1)?)?;
    Some(prev.end_position().row as u32 + 1)
}

/// Build the "Extract router with prefix" code action, or None when the gate conditions are not met.
///
/// Every route of the object in this file must share the prefix, so the route set is unchanged:
/// the routes move onto a fresh router that is included on the same object.
fn extract_router_action(
    uri: &tower_lsp_server::ls_types::Uri,
    cursor_range: Range,
    facts: &crate::state::FileFacts,
    linked: &crate::state::Linked,
    state: &WorkspaceState,
    source: &str,
    tree: &tree_sitter::Tree,
) -> Option<CodeAction> {
    let lines: Vec<&str> = source.lines().collect();
    let fact_of = |r: &crate::state::RouteRecord| {
        facts
            .routes
            .iter()
            .find(|f| f.handler_range == r.handler.range && f.path_range == r.path_range)
    };

    // Collect all include_router targets across the workspace so we can gate out routes
    // that are already included (replacing the always-empty `chain` check from the old design)
    let included_targets: std::collections::HashSet<String> = state
        .file_facts
        .iter()
        .flat_map(|e| {
            e.value()
                .includes
                .iter()
                .flat_map(|inc| {
                    let mut keys = vec![inc.target.clone()];
                    // Also index the last dotted component (e.g. "books.router" → "router")
                    if let Some(suffix) = inc.target.rsplit('.').next()
                        && suffix != inc.target
                    {
                        keys.push(suffix.to_owned());
                    }
                    keys
                })
                .collect::<Vec<_>>()
        })
        .collect();

    // Candidate routes: same file, NOT already included elsewhere, resolved, with a path_range
    let candidates: Vec<(&crate::state::RouteRecord, &crate::state::RouteFact)> = linked
        .route_index
        .values()
        .flat_map(|v| v.iter())
        .filter(|r| &r.handler.uri == uri)
        .filter(|r| matches!(r.resolved_path, ResolvedPath::Resolved(_)))
        .filter(|r| r.path_range.is_some())
        .filter_map(|r| fact_of(r).map(|f| (r, f)))
        .filter(|(_, f)| !included_targets.contains(f.object_name.as_str()))
        .collect();

    if candidates.len() < 2 {
        return None;
    }

    // Find the handler the cursor is on
    let (_, cursor_fact) = candidates.iter().copied().find(|(r, _)| {
        position_in_range(
            cursor_range.start,
            r.handler.range.start,
            r.handler.range.end,
        ) || position_in_range(cursor_range.end, r.handler.range.start, r.handler.range.end)
    })?;
    let cursor_obj = cursor_fact.object_name.as_str();

    // Restrict to routes on the same object
    let same_obj: Vec<(&crate::state::RouteRecord, &crate::state::RouteFact)> = candidates
        .iter()
        .copied()
        .filter(|(_, f)| f.object_name == cursor_obj)
        .collect();

    // Every route registered on the object must be part of the rewrite (a route with an
    // unresolved path or in another scope would silently stay behind).
    let route_key = |f: &crate::state::RouteFact| (f.handler_range, f.path_range);
    let object_routes: std::collections::HashSet<_> = facts
        .routes
        .iter()
        .filter(|f| f.object_name == cursor_obj)
        .map(route_key)
        .collect();
    let same_obj_routes: std::collections::HashSet<_> =
        same_obj.iter().map(|(_, f)| route_key(f)).collect();
    if same_obj_routes.len() < 2 || same_obj_routes != object_routes {
        return None;
    }

    // Compute LCP of all paths on this object
    let all_paths: Vec<&str> = same_obj
        .iter()
        .filter_map(|(r, _)| match &r.resolved_path {
            ResolvedPath::Resolved(p) => Some(p.as_str()),
            _ => None,
        })
        .collect();

    let prefix = longest_common_literal_path_prefix(&all_paths);
    if prefix.is_empty() {
        return None;
    }

    // Group: routes whose resolved_path starts with prefix at a segment boundary.
    // Use p.get() to avoid a panic when prefix.len() is not a valid char boundary.
    let group: Vec<&crate::state::RouteRecord> = same_obj
        .iter()
        .map(|(r, _)| *r)
        .filter(|r| match &r.resolved_path {
            ResolvedPath::Resolved(p) => {
                p == &prefix
                    || p.get(prefix.len()..)
                        .is_some_and(|rest| rest.starts_with('/'))
            }
            _ => false,
        })
        .collect();

    if group.len() < 2 {
        return None;
    }
    // The router declaration goes above the first decorator, which must start a module-level
    // statement.
    if group.iter().any(|r| r.block_range.start.character != 0) {
        return None;
    }
    let first_record = group
        .iter()
        .min_by_key(|r| (r.block_range.start.line, r.block_range.start.character))?;

    let router_name = fresh_router_name(tree.root_node(), source.as_bytes(), &prefix);
    let needs_apirouter_import = !runtime_imported_names(tree, source.as_bytes())
        .iter()
        .any(|n| n == "APIRouter" || n == "*");

    // Build edits, highest line first (defensive ordering for non-compliant LSP clients)
    let mut edits: Vec<
        tower_lsp_server::ls_types::OneOf<TextEdit, tower_lsp_server::ls_types::AnnotatedTextEdit>,
    > = Vec::new();

    // Include right after the module-level construction code, ahead of an
    // `if __name__ == "__main__":` block or a trailing `uvicorn.run(app)`; else append.
    let include_at = match include_insert_line_before_tail(tree.root_node(), source.as_bytes()) {
        Some(line) => Position::new(line, 0),
        None => Position::new(APPEND_LINE, 0),
    };
    edits.push(tower_lsp_server::ls_types::OneOf::Left(TextEdit {
        range: Range {
            start: include_at,
            end: include_at,
        },
        new_text: format!("\n{cursor_obj}.include_router({router_name})\n"),
    }));

    // Per-handler edits in reverse line order; deduplicate on path_range
    let mut sorted_group = group.clone();
    sorted_group.sort_by_key(|r| std::cmp::Reverse(r.handler.range.start.line));
    let mut seen_path_ranges = std::collections::HashSet::<Range>::new();

    for record in &sorted_group {
        let path_range = record.path_range?;
        if !seen_path_ranges.insert(path_range) {
            continue;
        }

        let resolved = match &record.resolved_path {
            ResolvedPath::Resolved(p) => p.as_str(),
            _ => continue,
        };
        let stripped = resolved.get(prefix.len()..).unwrap_or("");
        let new_path = format!("\"{stripped}\"");

        // Edit: replace path string
        edits.push(tower_lsp_server::ls_types::OneOf::Left(TextEdit {
            range: path_range,
            new_text: new_path,
        }));

        // Edit: replace object_name with router_name in decorator line.
        // If the decorator line can't be found, the action would produce broken Python
        // (path stripped but object not renamed) — abort the whole action.
        let deco_line = find_decorator_line_for_path(&lines, path_range)?;
        let deco_str = lines.get(deco_line)?;
        let obj_range = find_object_range_in_decorator(deco_str, cursor_obj, deco_line as u32)?;
        edits.push(tower_lsp_server::ls_types::OneOf::Left(TextEdit {
            range: obj_range,
            new_text: router_name.clone(),
        }));
    }

    // Router declaration before the FIRST decorator of the first moved handler (stacked
    // decorators included); the `APIRouter` import joins the module imports.
    if needs_apirouter_import {
        edits.push(tower_lsp_server::ls_types::OneOf::Left(TextEdit {
            range: line_start(import_insert_line(source)),
            new_text: "from fastapi import APIRouter\n".to_owned(),
        }));
    }
    edits.push(tower_lsp_server::ls_types::OneOf::Left(TextEdit {
        range: line_start(first_record.block_range.start.line),
        new_text: format!("{router_name} = APIRouter(prefix=\"{prefix}\")\n\n\n"),
    }));

    Some(CodeAction {
        title: format!("Extract router with prefix `{prefix}`"),
        kind: Some(CodeActionKind::REFACTOR_EXTRACT),
        edit: Some(WorkspaceEdit {
            document_changes: Some(tower_lsp_server::ls_types::DocumentChanges::Edits(vec![
                TextDocumentEdit {
                    text_document: OptionalVersionedTextDocumentIdentifier {
                        uri: uri.clone(),
                        version: None,
                    },
                    edits,
                },
            ])),
            ..Default::default()
        }),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ResolvedConfig;
    use crate::state::{
        FileFacts, Linked, Location as StateLocation, Method, PathConverter, PathParam,
        PrefixValue, ResolvedPath, RouteFact, RouteId, RouteRecord,
    };
    use std::sync::Arc;
    use tower_lsp_server::ls_types::{
        CodeActionContext, PartialResultParams, TextDocumentIdentifier, Uri, WorkDoneProgressParams,
    };

    fn make_params(uri: &Uri, cursor: Position) -> CodeActionParams {
        CodeActionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            range: Range {
                start: cursor,
                end: cursor,
            },
            context: CodeActionContext {
                diagnostics: vec![],
                only: None,
                trigger_kind: None,
            },
            work_done_progress_params: WorkDoneProgressParams {
                work_done_token: None,
            },
            partial_result_params: PartialResultParams {
                partial_result_token: None,
            },
        }
    }

    fn make_route(
        uri: &Uri,
        path: &str,
        path_params: Vec<PathParam>,
        handler_params: Vec<String>,
        handler_param_ranges: Vec<Range>,
        insert_pos: Option<Position>,
        has_splat: bool,
    ) -> (RouteId, RouteRecord) {
        let id = RouteId(format!("app.handler:{}:GET", path));
        let no_params = handler_params.is_empty();
        let record = RouteRecord {
            id: id.clone(),
            ordinal: 0,
            name: "handler".to_owned(),
            method: Method::Get,
            resolved_path: ResolvedPath::Resolved(path.to_owned()),
            decorator_path: path.to_owned(),
            chain: vec![],
            handler: StateLocation {
                uri: uri.clone(),
                range: Range::default(),
            },
            path_params,
            response_model: None,
            response_model_range: None,
            return_annotation: None,
            dependencies: vec![],
            middleware: vec![],
            path_range: Some(Range {
                start: Position::new(2, 0),
                end: Position::new(2, (path.len() + 2) as u32),
            }),
            path_quote_width: None,
            handler_params,
            handler_param_ranges,
            param_insert: insert_pos.map(|position| crate::state::ParamInsert {
                position,
                before: if no_params {
                    String::new()
                } else {
                    ", ".to_owned()
                },
                after: String::new(),
            }),
            block_range: Range::default(),
            operation_id: None,
            operation_id_range: None,
            tags: vec![],
            param_markers: vec![],
            root_app: None,
            handler_has_splat_args: has_splat,
            handler_params_known: true,
        };
        (id, record)
    }

    fn make_state(uri: &Uri, record: RouteRecord) -> Arc<WorkspaceState> {
        let state = WorkspaceState::new(ResolvedConfig::default_for_root(PathBuf::from("/tmp")));
        state
            .file_facts
            .insert(uri.clone(), FileFacts::new(uri.clone()));
        let mut linked = Linked::default();
        let id = record.id.clone();
        linked.route_index.insert(id, vec![record]);
        state.linked.store(Arc::new(linked));
        state
    }

    #[test]
    fn param_missing_arg_action_not_offered_when_cursor_misses_segment() {
        let uri: Uri = "file:///app.py".parse().unwrap();
        let path_param = PathParam {
            name: "book_id".to_owned(),
            converter: PathConverter::Str,
        };
        let (_, record) = make_route(
            &uri,
            "/items/{book_id}",
            vec![path_param],
            vec![],
            vec![],
            Some(Position::new(5, 15)),
            false,
        );
        let state = make_state(&uri, record);
        let cursor = Position::new(10, 0); // far from the path
        let params = make_params(&uri, cursor);
        let actions = code_actions(&state, &params, &PathBuf::from("/tmp"), &[], false);

        let param_actions: Vec<_> = actions
            .iter()
            .filter(|a| {
                if let CodeActionOrCommand::CodeAction(ca) = a {
                    ca.title.contains("book_id")
                } else {
                    false
                }
            })
            .collect();
        assert!(
            param_actions.is_empty(),
            "action should not appear when cursor misses segment"
        );
    }

    #[test]
    fn param_missing_arg_not_offered_when_splat_args() {
        let uri: Uri = "file:///app.py".parse().unwrap();
        let path_param = PathParam {
            name: "book_id".to_owned(),
            converter: PathConverter::Str,
        };
        let (_, record) = make_route(
            &uri,
            "/items/{book_id}",
            vec![path_param],
            vec![],
            vec![],
            Some(Position::new(5, 15)),
            true, // has_splat = true
        );
        let state = make_state(&uri, record);
        let params = make_params(&uri, Position::new(2, 8));
        let actions = code_actions(&state, &params, &PathBuf::from("/tmp"), &[], false);

        let param_actions: Vec<_> = actions
            .iter()
            .filter(|a| {
                if let CodeActionOrCommand::CodeAction(ca) = a {
                    ca.title.contains("book_id")
                } else {
                    false
                }
            })
            .collect();
        assert!(
            param_actions.is_empty(),
            "splat args should suppress add-param action"
        );
    }

    // ── apply-and-reparse helpers ────────────────────────────────────────────

    fn assert_parses_clean(src: &str) {
        let tree = parse_file(src.as_bytes());
        assert!(
            !tree.root_node().has_error(),
            "result must parse cleanly:\n{src}"
        );
    }

    /// Apply LSP text edits (all relative to `src`); inserts at one position keep array order.
    fn apply_edits(src: &str, edits: &[TextEdit]) -> String {
        let sb = src.as_bytes();
        let mut spans: Vec<(usize, usize, usize)> = edits
            .iter()
            .enumerate()
            .map(|(i, e)| {
                (
                    position_to_offset(sb, e.range.start, Encoding::Utf16),
                    position_to_offset(sb, e.range.end, Encoding::Utf16),
                    i,
                )
            })
            .collect();
        spans.sort();
        let mut out = String::new();
        let mut cursor = 0;
        for (s, e, i) in spans {
            assert!(s >= cursor, "overlapping edits");
            out.push_str(&src[cursor..s]);
            out.push_str(&edits[i].new_text);
            cursor = e;
        }
        out.push_str(&src[cursor..]);
        out
    }

    fn doc_edits_for(action: &CodeAction, uri: &Uri) -> Vec<TextEdit> {
        let Some(WorkspaceEdit {
            document_changes: Some(tower_lsp_server::ls_types::DocumentChanges::Edits(docs)),
            ..
        }) = &action.edit
        else {
            panic!("expected document edits");
        };
        docs.iter()
            .filter(|d| &d.text_document.uri == uri)
            .flat_map(|d| d.edits.iter())
            .map(|e| match e {
                OneOf::Left(t) => t.clone(),
                OneOf::Right(a) => a.text_edit.clone(),
            })
            .collect()
    }

    /// Apply `action` to the file `uri` whose current text is `src`, asserting valid Python.
    fn apply_action(action: &CodeAction, uri: &Uri, src: &str) -> String {
        let out = apply_edits(src, &doc_edits_for(action, uri));
        assert_parses_clean(&out);
        out
    }

    fn action_titled<'a>(actions: &'a [CodeActionOrCommand], part: &str) -> Option<&'a CodeAction> {
        actions.iter().find_map(|a| match a {
            CodeActionOrCommand::CodeAction(ca) if ca.title.contains(part) => Some(ca),
            _ => None,
        })
    }

    fn range_of(src: &str, needle: &str) -> Range {
        let s = src.find(needle).expect("needle in source");
        Range {
            start: offset_to_position(src.as_bytes(), s, Encoding::Utf16),
            end: offset_to_position(src.as_bytes(), s + needle.len(), Encoding::Utf16),
        }
    }

    fn state_with_source(uri: &Uri, src: &str, facts: FileFacts) -> Arc<WorkspaceState> {
        let state =
            WorkspaceState::new(ResolvedConfig::default_for_root(PathBuf::from("/project")));
        state.file_facts.insert(uri.clone(), facts);
        state.file_sources.insert(uri.clone(), src.to_owned());
        state.linked.store(Arc::new(Linked::default()));
        state
    }

    fn run(state: &WorkspaceState, uri: &Uri, at: Position) -> Vec<CodeActionOrCommand> {
        code_actions(
            state,
            &make_params(uri, at),
            &PathBuf::from("/project"),
            &[],
            false,
        )
    }

    const RENAME_SRC: &str = "@app.get(\"/items/{book_id}\")\ndef get_book(boook_id: int):\n    return {\"id\": boook_id}\n";

    fn rename_fixture() -> (Uri, Arc<WorkspaceState>, Range) {
        let uri: Uri = "file:///app.py".parse().unwrap();
        let hp_range = range_of(RENAME_SRC, "boook_id");
        let (_, mut record) = make_route(
            &uri,
            "/items/{book_id}",
            vec![PathParam {
                name: "book_id".to_owned(),
                converter: PathConverter::Str,
            }],
            vec!["boook_id".to_owned()],
            vec![hp_range],
            None,
            false,
        );
        record.handler.range = Range {
            start: range_of(RENAME_SRC, "def get_book").start,
            end: Position::new(2, 26),
        };
        record.path_range = Some(range_of(RENAME_SRC, "\"/items/{book_id}\""));
        record.path_quote_width = Some(1);
        let state = make_state(&uri, record);
        state
            .file_sources
            .insert(uri.clone(), RENAME_SRC.to_owned());
        (uri, state, hp_range)
    }

    #[test]
    fn arg_missing_param_rename_updates_signature_and_body() {
        let (uri, state, hp_range) = rename_fixture();
        let actions = run(&state, &uri, hp_range.start);
        let action = action_titled(&actions, "Rename parameter to `book_id`")
            .expect("rename action should be offered for near-miss");
        assert_eq!(
            apply_action(action, &uri, RENAME_SRC),
            "@app.get(\"/items/{book_id}\")\ndef get_book(book_id: int):\n    return {\"id\": book_id}\n"
        );
    }

    #[test]
    fn arg_missing_param_rename_not_offered_when_new_name_is_used() {
        let src = "@app.get(\"/items/{book_id}\")\ndef get_book(boook_id: int):\n    book_id = 1\n    return boook_id\n";
        let (uri, state, hp_range) = rename_fixture();
        state.file_sources.insert(uri.clone(), src.to_owned());
        let actions = run(&state, &uri, hp_range.start);
        assert!(action_titled(&actions, "Rename parameter").is_none());
    }

    #[test]
    fn arg_missing_param_rename_not_offered_when_multiple_unbound_params() {
        let uri: Uri = "file:///app.py".parse().unwrap();
        // Two unbound path params — gate should prevent action
        let p1 = PathParam {
            name: "a".to_owned(),
            converter: PathConverter::Str,
        };
        let p2 = PathParam {
            name: "b".to_owned(),
            converter: PathConverter::Str,
        };
        let hp_range = Range {
            start: Position::new(6, 8),
            end: Position::new(6, 11),
        };
        let (_, record) = make_route(
            &uri,
            "/{a}/{b}",
            vec![p1, p2],
            vec!["aa".to_owned()], // near-miss for "a", but "b" also unbound → two unbound
            vec![hp_range],
            Some(Position::new(6, 12)),
            false,
        );
        let state = make_state(&uri, record);
        let params = make_params(&uri, Position::new(6, 8));
        let actions = code_actions(&state, &params, &PathBuf::from("/tmp"), &[], false);

        let rename_actions: Vec<_> = actions
            .iter()
            .filter(|a| {
                if let CodeActionOrCommand::CodeAction(ca) = a {
                    ca.title.contains("Rename")
                } else {
                    false
                }
            })
            .collect();
        assert!(
            rename_actions.is_empty(),
            "rename should not appear when multiple params unbound"
        );
    }

    #[test]
    fn arg_missing_param_rename_not_offered_when_ranges_mismatch_handler_params() {
        let uri: Uri = "file:///app.py".parse().unwrap();
        let path_param = PathParam {
            name: "book_id".to_owned(),
            converter: PathConverter::Str,
        };
        let hp_range = Range {
            start: Position::new(6, 8),
            end: Position::new(6, 16),
        };
        // Deliberately pass empty handler_param_ranges (len=0) with a non-empty handler_params (len=1)
        let id = RouteId("app.handler:/items/{book_id}:GET".to_owned());
        let record = RouteRecord {
            id: id.clone(),
            ordinal: 0,
            name: "handler".to_owned(),
            method: Method::Get,
            resolved_path: ResolvedPath::Resolved("/items/{book_id}".to_owned()),
            decorator_path: "/items/{book_id}".to_owned(),
            chain: vec![],
            handler: StateLocation {
                uri: uri.clone(),
                range: hp_range,
            },
            path_params: vec![path_param],
            response_model: None,
            response_model_range: None,
            return_annotation: None,
            dependencies: vec![],
            middleware: vec![],
            path_range: Some(Range {
                start: Position::new(2, 0),
                end: Position::new(2, 18),
            }),
            path_quote_width: None,
            handler_params: vec!["boook_id".to_owned()],
            handler_param_ranges: vec![], // intentionally mismatched
            param_insert: None,
            block_range: Range::default(),
            operation_id: None,
            operation_id_range: None,
            tags: vec![],
            param_markers: vec![],
            root_app: None,
            handler_has_splat_args: false,
            handler_params_known: true,
        };
        let state = make_state(&uri, record);
        let params = make_params(&uri, Position::new(6, 8));
        let actions = code_actions(&state, &params, &PathBuf::from("/tmp"), &[], false);

        let rename_actions: Vec<_> = actions
            .iter()
            .filter(|a| {
                if let CodeActionOrCommand::CodeAction(ca) = a {
                    ca.title.contains("Rename")
                } else {
                    false
                }
            })
            .collect();
        assert!(
            rename_actions.is_empty(),
            "mismatched ranges must suppress rename to prevent destructive edit"
        );
    }

    #[test]
    fn arg_missing_param_add_segment_offered_with_rename() {
        let (uri, state, hp_range) = rename_fixture();
        let actions = run(&state, &uri, hp_range.start);
        let action = action_titled(&actions, "segment").expect("add-segment action");
        assert!(
            action.title.contains("boook_id"),
            "title uses handler param name"
        );
        assert_eq!(
            apply_action(action, &uri, RENAME_SRC),
            "@app.get(\"/items/{book_id}/{boook_id}\")\ndef get_book(boook_id: int):\n    return {\"id\": boook_id}\n"
        );
    }

    #[test]
    fn add_segment_respects_triple_quoted_path() {
        let src = "@app.get(\"\"\"/items/{book_id}\"\"\")\ndef get_book(boook_id: int): ...\n";
        let (uri, state, _) = rename_fixture();
        {
            let mut linked = Linked::default();
            let (id, mut record) = make_route(
                &uri,
                "/items/{book_id}",
                vec![PathParam {
                    name: "book_id".to_owned(),
                    converter: PathConverter::Str,
                }],
                vec!["boook_id".to_owned()],
                vec![range_of(src, "boook_id")],
                None,
                false,
            );
            record.path_range = Some(range_of(src, "\"\"\"/items/{book_id}\"\"\""));
            record.handler.range = range_of(src, "def get_book(boook_id: int): ...");
            linked.route_index.insert(id, vec![record]);
            state.linked.store(Arc::new(linked));
            state.file_sources.insert(uri.clone(), src.to_owned());
        }
        let actions = run(&state, &uri, range_of(src, "boook_id").start);
        let action = action_titled(&actions, "segment").expect("add-segment action");
        assert_eq!(
            apply_action(action, &uri, src),
            "@app.get(\"\"\"/items/{book_id}/{boook_id}\"\"\")\ndef get_book(boook_id: int): ...\n"
        );
    }

    // ── add parameter ────────────────────────────────────────────────────────

    fn add_param_fixture(
        src: &str,
        insert: crate::state::ParamInsert,
        handler_params: Vec<String>,
    ) -> (Uri, Arc<WorkspaceState>, Position) {
        let uri: Uri = "file:///app.py".parse().unwrap();
        let path_range = range_of(src, "\"/items/{book_id}\"");
        let (_, mut record) = make_route(
            &uri,
            "/items/{book_id}",
            vec![PathParam {
                name: "book_id".to_owned(),
                converter: PathConverter::Str,
            }],
            handler_params,
            vec![],
            None,
            false,
        );
        record.path_range = Some(path_range);
        record.path_quote_width = Some(1);
        record.param_insert = Some(insert);
        let state = make_state(&uri, record);
        state.file_sources.insert(uri.clone(), src.to_owned());
        let cursor = Position::new(path_range.start.line, path_range.start.character + 8);
        (uri, state, cursor)
    }

    #[test]
    fn add_parameter_not_offered_when_bound_by_dependency() {
        let src = "@app.get(\"/items/{book_id}\")\ndef get_item(q: int):\n    ...\n";
        let insert = crate::state::ParamInsert {
            position: range_of(src, "q: int").start,
            before: String::new(),
            after: ", ".to_owned(),
        };
        let (uri, state, cursor) = add_param_fixture(src, insert, vec!["q".into()]);
        let mut linked = Linked::default();
        let (id, mut record) = make_route(
            &uri,
            "/items/{book_id}",
            vec![PathParam {
                name: "book_id".to_owned(),
                converter: PathConverter::Str,
            }],
            vec!["q".into()],
            vec![],
            None,
            false,
        );
        record.path_range = Some(range_of(src, "\"/items/{book_id}\""));
        record.param_insert = Some(crate::state::ParamInsert::default());
        // Bound only through a nested dependency of the signature `Depends`.
        record.id = RouteId(format!("{}:get_item:GET", uri.as_str()));
        linked
            .sig_deps_map
            .insert("get_item".to_owned(), vec!["outer".to_owned()]);
        linked
            .sig_deps_map
            .insert("outer".to_owned(), vec!["inner".to_owned()]);
        linked
            .dep_params
            .insert("inner".to_owned(), vec!["book_id".to_owned()]);
        linked.route_index.insert(id, vec![record]);
        state.linked.store(Arc::new(linked));
        let actions = run(&state, &uri, cursor);
        assert!(action_titled(&actions, "Add parameter").is_none());
    }

    // ── convert Annotated <-> inline ─────────────────────────────────────────

    fn convert_state(src: &str, is_annotated: bool) -> (Uri, Arc<WorkspaceState>, Position) {
        let uri: Uri = "file:///app.py".parse().unwrap();
        let ap = if is_annotated {
            crate::state::AnnotatedParam {
                param_name: "db".to_owned(),
                containing_func: "get_book".to_owned(),
                is_annotated: true,
                annotation_range: range_of(src, "Annotated[Session, Depends(get_db)]"),
                default_range: None,
                type_text: "Session".to_owned(),
                depends_text: "Depends(get_db)".to_owned(),
                has_extra_args: false,
            }
        } else {
            crate::state::AnnotatedParam {
                param_name: "db".to_owned(),
                containing_func: "get_book".to_owned(),
                is_annotated: false,
                annotation_range: range_of(src, "Session"),
                default_range: Some(range_of(src, "Depends(get_db)")),
                type_text: "Session".to_owned(),
                depends_text: "Depends(get_db)".to_owned(),
                has_extra_args: false,
            }
        };
        let cursor = ap.annotation_range.start;
        let mut facts = FileFacts::new(uri.clone());
        facts.annotated_params.push(ap);
        (uri.clone(), state_with_source(&uri, src, facts), cursor)
    }

    #[test]
    fn convert_inline_to_annotated_adds_import_when_missing() {
        let src = "from __future__ import annotations\n\n\ndef get_book(db: Session = Depends(get_db)):\n    ...\n";
        let (uri, state, cursor) = convert_state(src, false);
        let actions = run(&state, &uri, cursor);
        let action = action_titled(&actions, "Annotated style").expect("convert action");
        assert_eq!(
            apply_action(action, &uri, src),
            "from __future__ import annotations\n\n\nfrom typing import Annotated\ndef get_book(db: Annotated[Session, Depends(get_db)]):\n    ...\n"
        );
    }

    #[test]
    fn convert_inline_to_annotated_no_import_when_already_imported() {
        let src = "from typing import Annotated\n\n\ndef get_book(db: Session = Depends(get_db)):\n    ...\n";
        let (uri, state, cursor) = convert_state(src, false);
        let actions = run(&state, &uri, cursor);
        let action = action_titled(&actions, "Annotated style").expect("convert action");
        assert_eq!(
            apply_action(action, &uri, src),
            "from typing import Annotated\n\n\ndef get_book(db: Annotated[Session, Depends(get_db)]):\n    ...\n"
        );
    }

    #[test]
    fn convert_inline_to_annotated_adds_import_when_only_type_checking_or_local() {
        for head in [
            "from typing import TYPE_CHECKING\nif TYPE_CHECKING:\n    from typing import Annotated\n",
            "def helper():\n    from typing import Annotated\n",
        ] {
            let src = format!("{head}\n\ndef get_book(db: Session = Depends(get_db)):\n    ...\n");
            let (uri, state, cursor) = convert_state(&src, false);
            state
                .file_facts
                .get_mut(&uri)
                .unwrap()
                .imported_names
                .push("Annotated".to_owned());
            let actions = run(&state, &uri, cursor);
            let action = action_titled(&actions, "Annotated style").expect("convert action");
            let out = apply_action(action, &uri, &src);
            assert!(out.starts_with("from typing import Annotated\n"), "{out}");
        }
    }

    #[test]
    fn convert_inline_to_annotated_offered_with_cursor_on_depends() {
        let src = "def get_book(db: Session = Depends(get_db), n: int = 1):\n    ...\n";
        let (uri, state, _) = convert_state(src, false);
        let on_depends = range_of(src, "Depends(get_db)").start;
        let actions = run(&state, &uri, on_depends);
        assert!(action_titled(&actions, "Annotated style").is_some());
    }

    #[test]
    fn convert_inline_to_annotated_not_offered_after_defaulted_positional() {
        // Dropping the default after `a: int = 1` would be "non-default argument follows default".
        let src = "def get_book(a: int = 1, db: Session = Depends(get_db)):\n    ...\n";
        let (uri, state, cursor) = convert_state(src, false);
        assert!(action_titled(&run(&state, &uri, cursor), "Annotated style").is_none());
    }

    #[test]
    fn convert_inline_to_annotated_offered_for_keyword_only_param() {
        let src = "def get_book(a: int = 1, *, db: Session = Depends(get_db)):\n    ...\n";
        let (uri, state, cursor) = convert_state(src, false);
        let actions = run(&state, &uri, cursor);
        let action = action_titled(&actions, "Annotated style").expect("convert action");
        assert!(
            apply_action(action, &uri, src).contains("*, db: Annotated[Session, Depends(get_db)]")
        );
    }

    #[test]
    fn convert_annotated_to_inline_when_later_params_have_defaults() {
        let src = "def get_book(db: Annotated[Session, Depends(get_db)], n: int = 1):\n    ...\n";
        let (uri, state, cursor) = convert_state(src, true);
        let actions = run(&state, &uri, cursor);
        let action = action_titled(&actions, "inline style").expect("convert action");
        assert_eq!(
            apply_action(action, &uri, src),
            "def get_book(db: Session = Depends(get_db), n: int = 1):\n    ...\n"
        );
    }

    #[test]
    fn convert_annotated_to_inline_not_offered_before_required_positional() {
        let src = "def get_book(db: Annotated[Session, Depends(get_db)], item: int):\n    ...\n";
        let (uri, state, cursor) = convert_state(src, true);
        assert!(action_titled(&run(&state, &uri, cursor), "inline style").is_none());
    }

    #[test]
    fn convert_annotated_to_inline_offered_before_keyword_only_param() {
        let src = "def get_book(db: Annotated[Session, Depends(get_db)], *, item: int):\n    ...\n";
        let (uri, state, cursor) = convert_state(src, true);
        let actions = run(&state, &uri, cursor);
        let action = action_titled(&actions, "inline style").expect("convert action");
        assert_eq!(
            apply_action(action, &uri, src),
            "def get_book(db: Session = Depends(get_db), *, item: int):\n    ...\n"
        );
    }

    #[test]
    fn convert_annotated_to_inline_not_offered_when_extra_args() {
        let src = "def get_book(db: Annotated[Session, Depends(get_db)]):\n    ...\n";
        let (uri, state, cursor) = convert_state(src, true);
        state.file_facts.get_mut(&uri).unwrap().annotated_params[0].has_extra_args = true;
        assert!(action_titled(&run(&state, &uri, cursor), "inline style").is_none());
    }

    #[test]
    fn convert_not_offered_for_untyped_default_dep() {
        let src = "def get_book(db=Depends(get_db)):\n    ...\n";
        let (uri, state, _) = convert_state(
            "def get_book(db: Session = Depends(get_db)):\n    ...\n",
            false,
        );
        state.file_sources.insert(uri.clone(), src.to_owned());
        {
            let mut facts = state.file_facts.get_mut(&uri).unwrap();
            let ap = &mut facts.annotated_params[0];
            ap.type_text = String::new();
            ap.annotation_range = range_of(src, "db");
            ap.default_range = Some(range_of(src, "Depends(get_db)"));
        }
        let actions = run(&state, &uri, range_of(src, "db").start);
        assert!(action_titled(&actions, "Annotated style").is_none());
    }

    #[test]
    fn convert_not_offered_when_cursor_misses_param() {
        let src = "def get_book(db: Session = Depends(get_db)):\n    ...\n";
        let (uri, state, _) = convert_state(src, false);
        let actions = run(&state, &uri, Position::new(1, 4));
        assert!(action_titled(&actions, "Annotated style").is_none());
    }

    fn make_route_with_response_model(
        uri: &Uri,
        response_model: &str,
        rm_range: Range,
    ) -> (crate::state::RouteId, RouteRecord) {
        let id = crate::state::RouteId("app.handler:GET".to_string());
        let record = RouteRecord {
            id: id.clone(),
            ordinal: 0,
            name: "handler".to_owned(),
            method: Method::Get,
            resolved_path: ResolvedPath::Resolved("/items".to_owned()),
            decorator_path: "/items".to_owned(),
            chain: vec![],
            handler: StateLocation {
                uri: uri.clone(),
                range: Range {
                    start: Position::new(1, 0),
                    end: Position::new(1, 20),
                },
            },
            path_params: vec![],
            response_model: Some(response_model.to_owned()),
            response_model_range: Some(rm_range),
            return_annotation: None,
            dependencies: vec![],
            middleware: vec![],
            path_range: None,
            path_quote_width: None,
            handler_params: vec![],
            handler_param_ranges: vec![],
            param_insert: None,
            block_range: Range::default(),
            operation_id: None,
            operation_id_range: None,
            tags: vec![],
            param_markers: vec![],
            root_app: None,
            handler_has_splat_args: false,
            handler_params_known: true,
        };
        (id, record)
    }

    #[test]
    fn create_model_offered_for_camel_case_not_in_index() {
        let uri: Uri = "file:///project/app.py".parse().unwrap();
        let rm_range = Range {
            start: Position::new(0, 20),
            end: Position::new(0, 30),
        };
        let (id, record) = make_route_with_response_model(&uri, "BookCreate", rm_range);

        // schemas.py exists in the same package (so no file creation needed — target_exists=true)
        let schemas_uri: Uri = "file:///project/schemas.py".parse().unwrap();

        let state =
            WorkspaceState::new(ResolvedConfig::default_for_root(PathBuf::from("/project")));
        state
            .file_facts
            .insert(uri.clone(), FileFacts::new(uri.clone()));
        state
            .file_facts
            .insert(schemas_uri.clone(), FileFacts::new(schemas_uri.clone()));
        // file_sources must also have schemas.py so target_exists=true (desync safety)
        state
            .file_sources
            .insert(schemas_uri.clone(), String::new());
        let mut linked = Linked::default();
        linked.route_index.insert(id, vec![record]);
        state.linked.store(Arc::new(linked));

        state.file_sources.insert(uri.clone(), "x = 1\n".to_owned());
        let params = make_params(&uri, Position::new(0, 25));
        let actions = code_actions(&state, &params, &PathBuf::from("/project"), &[], false);

        let create_action = actions.iter().find_map(|a| {
            if let CodeActionOrCommand::CodeAction(ca) = a {
                if ca.title.contains("Create model") {
                    Some(ca)
                } else {
                    None
                }
            } else {
                None
            }
        });
        assert!(
            create_action.is_some(),
            "create model action should be offered"
        );
        let action = create_action.unwrap();
        assert!(
            action.title.contains("BookCreate"),
            "title must name the model"
        );
        assert!(
            action.title.contains("schemas"),
            "title must name target module"
        );
    }

    #[test]
    fn create_model_not_offered_when_model_in_index() {
        let uri: Uri = "file:///project/app.py".parse().unwrap();
        let rm_range = Range {
            start: Position::new(0, 20),
            end: Position::new(0, 30),
        };
        let (id, record) = make_route_with_response_model(&uri, "BookCreate", rm_range);

        let schemas_uri: Uri = "file:///project/schemas.py".parse().unwrap();
        let state =
            WorkspaceState::new(ResolvedConfig::default_for_root(PathBuf::from("/project")));
        state
            .file_facts
            .insert(uri.clone(), FileFacts::new(uri.clone()));
        state
            .file_facts
            .insert(schemas_uri.clone(), FileFacts::new(schemas_uri.clone()));
        let mut linked = Linked::default();
        // BookCreate IS in the model_index — "import" action handles it, not "create"
        linked.model_index.insert(
            "BookCreate".to_owned(),
            vec![crate::state::ModelRecord {
                name: "BookCreate".to_owned(),
                location: StateLocation {
                    uri: schemas_uri.clone(),
                    range: Range::default(),
                },
                is_settings: false,
            }],
        );
        linked.route_index.insert(id, vec![record]);
        state.linked.store(Arc::new(linked));

        state.file_sources.insert(uri.clone(), "x = 1\n".to_owned());
        let params = make_params(&uri, Position::new(0, 25));
        let actions = code_actions(&state, &params, &PathBuf::from("/project"), &[], false);

        let create_actions: Vec<_> = actions
            .iter()
            .filter(|a| {
                if let CodeActionOrCommand::CodeAction(ca) = a {
                    ca.title.contains("Create model")
                } else {
                    false
                }
            })
            .collect();
        assert!(
            create_actions.is_empty(),
            "create action must not appear when model is already in the index"
        );
    }

    #[test]
    fn create_model_not_offered_when_already_imported() {
        let uri: Uri = "file:///project/app.py".parse().unwrap();
        let rm_range = Range {
            start: Position::new(0, 20),
            end: Position::new(0, 30),
        };
        let (id, record) = make_route_with_response_model(&uri, "BookCreate", rm_range);

        let schemas_uri: Uri = "file:///project/schemas.py".parse().unwrap();
        let state =
            WorkspaceState::new(ResolvedConfig::default_for_root(PathBuf::from("/project")));
        let mut facts = FileFacts::new(uri.clone());
        facts.imported_names.push("BookCreate".to_owned());
        state.file_facts.insert(uri.clone(), facts);
        state
            .file_facts
            .insert(schemas_uri.clone(), FileFacts::new(schemas_uri.clone()));
        let mut linked = Linked::default();
        linked.route_index.insert(id, vec![record]);
        state.linked.store(Arc::new(linked));

        state.file_sources.insert(uri.clone(), "x = 1\n".to_owned());
        let params = make_params(&uri, Position::new(0, 25));
        let actions = code_actions(&state, &params, &PathBuf::from("/project"), &[], false);

        let create_actions: Vec<_> = actions
            .iter()
            .filter(|a| {
                if let CodeActionOrCommand::CodeAction(ca) = a {
                    ca.title.contains("Create model")
                } else {
                    false
                }
            })
            .collect();
        assert!(
            create_actions.is_empty(),
            "create action must not appear when name is already imported"
        );
    }

    #[test]
    fn create_model_uses_imports_first_when_imported_module_has_models() {
        let uri: Uri = "file:///project/app.py".parse().unwrap();
        let rm_range = Range {
            start: Position::new(0, 20),
            end: Position::new(0, 30),
        };
        let (id, record) = make_route_with_response_model(&uri, "BookCreate", rm_range);

        // The current file imports from "app.models", which has Pydantic models
        let models_uri: Uri = "file:///project/app/models.py".parse().unwrap();
        let schemas_uri: Uri = "file:///project/schemas.py".parse().unwrap();

        let state =
            WorkspaceState::new(ResolvedConfig::default_for_root(PathBuf::from("/project")));
        let mut facts = FileFacts::new(uri.clone());
        facts
            .imported_from
            .insert("Book".to_owned(), "app.models".to_owned());
        state.file_facts.insert(uri.clone(), facts);

        // app/models.py tracked and has models
        let mut models_facts = FileFacts::new(models_uri.clone());
        models_facts.models.push(crate::state::ModelFact {
            name: "Book".to_owned(),
            range: Range::default(),
            is_settings: false,
        });
        state.file_facts.insert(models_uri.clone(), models_facts);
        state.file_sources.insert(
            models_uri.clone(),
            "from pydantic import BaseModel\nclass Book(BaseModel): pass\n".to_owned(),
        );

        // schemas.py also tracked (would be fallback)
        state
            .file_facts
            .insert(schemas_uri.clone(), FileFacts::new(schemas_uri.clone()));
        state
            .file_sources
            .insert(schemas_uri.clone(), "".to_owned());

        let mut linked = Linked::default();
        linked.route_index.insert(id, vec![record]);
        state.linked.store(Arc::new(linked));

        state.file_sources.insert(uri.clone(), "x = 1\n".to_owned());
        let params = make_params(&uri, Position::new(0, 25));
        let actions = code_actions(&state, &params, &PathBuf::from("/project"), &[], false);

        let create_action = actions.iter().find_map(|a| {
            if let CodeActionOrCommand::CodeAction(ca) = a {
                if ca.title.contains("Create model") {
                    Some(ca)
                } else {
                    None
                }
            } else {
                None
            }
        });
        assert!(
            create_action.is_some(),
            "create model action should be offered"
        );
        let action = create_action.unwrap();
        assert!(
            action.title.contains("app.models"),
            "imports-first: action should target app.models, got: {}",
            action.title
        );
        assert!(
            !action.title.contains("schemas"),
            "schemas.py fallback must NOT be used when an imported module with models exists"
        );
    }

    #[test]
    fn create_model_new_file_requires_create_capability() {
        let uri: Uri = "file:///project/app.py".parse().unwrap();
        let rm_range = Range {
            start: Position::new(0, 20),
            end: Position::new(0, 30),
        };
        let (id, record) = make_route_with_response_model(&uri, "BookCreate", rm_range);

        // schemas.py is NOT in file_facts — it would need to be created
        let state =
            WorkspaceState::new(ResolvedConfig::default_for_root(PathBuf::from("/project")));
        state
            .file_facts
            .insert(uri.clone(), FileFacts::new(uri.clone()));
        let mut linked = Linked::default();
        linked.route_index.insert(id, vec![record]);
        state.linked.store(Arc::new(linked));

        // can_create_files is false by default
        state.file_sources.insert(uri.clone(), "x = 1\n".to_owned());
        let params = make_params(&uri, Position::new(0, 25));
        let actions = code_actions(&state, &params, &PathBuf::from("/project"), &[], false);
        let create_actions: Vec<_> = actions
            .iter()
            .filter(|a| {
                if let CodeActionOrCommand::CodeAction(ca) = a {
                    ca.title.contains("Create model")
                } else {
                    false
                }
            })
            .collect();
        assert!(
            create_actions.is_empty(),
            "must not offer create action when can_create_files=false"
        );

        // Now enable the capability
        state
            .can_create_files
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let actions = code_actions(&state, &params, &PathBuf::from("/project"), &[], false);
        let create_actions: Vec<_> = actions
            .iter()
            .filter(|a| {
                if let CodeActionOrCommand::CodeAction(ca) = a {
                    ca.title.contains("Create model")
                } else {
                    false
                }
            })
            .collect();
        assert!(
            !create_actions.is_empty(),
            "must offer create action when can_create_files=true"
        );
    }

    // ── extract/router tests ─────────────────────────────────────────────────

    /// Build a RouteFact for the extract-router tests.
    fn make_route_fact(
        handler_name: &str,
        object_name: &str,
        path: &str,
        path_range: Range,
        handler_range: Range,
    ) -> RouteFact {
        RouteFact {
            handler_name: handler_name.to_owned(),
            handler_range,
            object_name: object_name.to_owned(),
            methods: vec![Method::Get],
            path: PrefixValue::Literal(path.to_owned()),
            path_range: Some(path_range),
            path_quote_width: None,
            response_model: None,
            response_model_range: None,
            return_annotation: None,
            status_code: None,
            dependencies: vec![],
            route_name: None,
            route_name_range: None,
            handler_params: vec![],
            handler_param_ranges: vec![],
            param_insert: None,
            block_range: Range::default(),
            operation_id: None,
            operation_id_range: None,
            tags: vec![],
            param_markers: vec![],
            scope: None,
            handler_has_splat_args: false,
            handler_params_known: true,
            ..Default::default()
        }
    }

    /// Build a RouteRecord for the extract-router tests (chain.is_empty()).
    fn make_direct_route(
        uri: &Uri,
        handler_name: &str,
        path: &str,
        path_range: Range,
        handler_range: Range,
    ) -> RouteRecord {
        RouteRecord {
            id: RouteId::new(uri, handler_name, &Method::Get),
            ordinal: 0,
            name: handler_name.to_owned(),
            method: Method::Get,
            resolved_path: ResolvedPath::Resolved(path.to_owned()),
            decorator_path: path.to_owned(),
            chain: vec![],
            handler: StateLocation {
                uri: uri.clone(),
                range: handler_range,
            },
            path_params: vec![],
            response_model: None,
            response_model_range: None,
            return_annotation: None,
            dependencies: vec![],
            middleware: vec![],
            path_range: Some(path_range),
            path_quote_width: None,
            handler_params: vec![],
            handler_param_ranges: vec![],
            param_insert: None,
            block_range: Range::default(),
            operation_id: None,
            operation_id_range: None,
            tags: vec![],
            param_markers: vec![],
            root_app: None,
            handler_has_splat_args: false,
            handler_params_known: true,
        }
    }

    #[test]
    fn extract_router_offered_for_routes_sharing_common_prefix() {
        // Source:
        // Line 0: @app.get("/books")
        // Line 1: def list_books(): ...
        // Line 2: @app.get("/books/{book_id}")
        // Line 3: def get_book(book_id: int): ...
        let source = "@app.get(\"/books\")\ndef list_books(): ...\n@app.get(\"/books/{book_id}\")\ndef get_book(book_id: int): ...\n";
        let uri: Uri = "file:///project/app.py".parse().unwrap();

        let pr1 = Range {
            start: Position::new(0, 9),
            end: Position::new(0, 17),
        }; // "/books"
        let hr1 = Range {
            start: Position::new(1, 0),
            end: Position::new(1, 20),
        };
        let pr2 = Range {
            start: Position::new(2, 9),
            end: Position::new(2, 27),
        }; // "/books/{book_id}"
        let hr2 = Range {
            start: Position::new(3, 0),
            end: Position::new(3, 30),
        };

        let rf1 = make_route_fact("list_books", "app", "/books", pr1, hr1);
        let rf2 = make_route_fact("get_book", "app", "/books/{book_id}", pr2, hr2);
        let rr1 = make_direct_route(&uri, "list_books", "/books", pr1, hr1);
        let rr2 = make_direct_route(&uri, "get_book", "/books/{book_id}", pr2, hr2);

        let state =
            WorkspaceState::new(ResolvedConfig::default_for_root(PathBuf::from("/project")));
        let mut facts = FileFacts::new(uri.clone());
        facts.routes.push(rf1);
        facts.routes.push(rf2);
        state.file_facts.insert(uri.clone(), facts);
        state.file_sources.insert(uri.clone(), source.to_owned());
        let mut linked = Linked::default();
        linked.route_index.insert(rr1.id.clone(), vec![rr1]);
        linked.route_index.insert(rr2.id.clone(), vec![rr2]);
        state.linked.store(Arc::new(linked));

        let params = make_params(&uri, Position::new(1, 0)); // cursor on list_books def
        let actions = code_actions(&state, &params, &PathBuf::from("/project"), &[], false);

        let extract = actions.iter().find_map(|a| {
            if let CodeActionOrCommand::CodeAction(ca) = a {
                if ca.title.contains("Extract router") {
                    Some(ca)
                } else {
                    None
                }
            } else {
                None
            }
        });
        assert!(extract.is_some(), "extract router action should be offered");
        let action = extract.unwrap();
        assert!(
            action.title.contains("/books"),
            "title must include the prefix"
        );
    }

    #[test]
    fn extract_router_not_offered_with_single_route() {
        let source = "@app.get(\"/books/{book_id}\")\ndef get_book(book_id: int): ...\n";
        let uri: Uri = "file:///project/app.py".parse().unwrap();

        let pr = Range {
            start: Position::new(0, 9),
            end: Position::new(0, 27),
        };
        let hr = Range {
            start: Position::new(1, 0),
            end: Position::new(1, 30),
        };

        let rf = make_route_fact("get_book", "app", "/books/{book_id}", pr, hr);
        let rr = make_direct_route(&uri, "get_book", "/books/{book_id}", pr, hr);

        let state =
            WorkspaceState::new(ResolvedConfig::default_for_root(PathBuf::from("/project")));
        let mut facts = FileFacts::new(uri.clone());
        facts.routes.push(rf);
        state.file_facts.insert(uri.clone(), facts);
        state.file_sources.insert(uri.clone(), source.to_owned());
        let mut linked = Linked::default();
        linked.route_index.insert(rr.id.clone(), vec![rr]);
        state.linked.store(Arc::new(linked));

        let params = make_params(&uri, Position::new(1, 0));
        let actions = code_actions(&state, &params, &PathBuf::from("/project"), &[], false);

        let extract_actions: Vec<_> = actions
            .iter()
            .filter(|a| {
                if let CodeActionOrCommand::CodeAction(ca) = a {
                    ca.title.contains("Extract router")
                } else {
                    false
                }
            })
            .collect();
        assert!(
            extract_actions.is_empty(),
            "must not offer extract router with only one candidate"
        );
    }

    // ── extract-dependency tests ─────────────────────────────────────────────

    const EXTRACT_HEAD: &str = "from typing import Annotated\nfrom fastapi import Depends\nfrom app.db import Session, get_db\n\n\n";

    /// A state where `src` declares one handler param `db: Annotated[<ty>, Depends(get_db)]`.
    fn extract_state(src: &str, type_text: &str) -> (Uri, Arc<WorkspaceState>, Position) {
        let uri: Uri = "file:///project/app/routes.py".parse().unwrap();
        let canonical = format!("Annotated[{type_text}, Depends(get_db)]");
        let range = range_of(src, &canonical);
        let mut facts = FileFacts::new(uri.clone());
        facts.dep_defs.push(crate::state::DepDef {
            is_class: false,
            name: "get_db".to_owned(),
            node_id: crate::state::NodeId {
                uri: uri.clone(),
                range: Range::default(),
            },
            has_yield: false,
            param_names: vec![],
        });
        facts.annotated_params.push(crate::state::AnnotatedParam {
            param_name: "db".to_owned(),
            containing_func: "a".to_owned(),
            is_annotated: true,
            annotation_range: range,
            default_range: None,
            type_text: type_text.to_owned(),
            depends_text: "Depends(get_db)".to_owned(),
            has_extra_args: false,
        });
        (
            uri.clone(),
            state_with_source(&uri, src, facts),
            range.start,
        )
    }

    #[test]
    fn extract_dependency_same_file_inserts_alias_before_decorated_def() {
        let src = format!(
            "{EXTRACT_HEAD}@app.get(\"/a\")\ndef a(db: Annotated[Session, Depends(get_db)]): ...\n"
        );
        let (uri, state, cursor) = extract_state(&src, "Session");
        let actions = run(&state, &uri, cursor);
        let action =
            action_titled(&actions, "Extract to named dependency `SessionDep`").expect("extract");
        assert_eq!(
            apply_action(action, &uri, &src),
            format!(
                "{EXTRACT_HEAD}SessionDep = Annotated[Session, Depends(get_db)]\n\n\n@app.get(\"/a\")\ndef a(db: SessionDep): ...\n"
            )
        );
    }

    #[test]
    fn extract_dependency_alias_goes_above_first_of_stacked_decorators() {
        let src = "from fastapi import Depends\nfrom typing import Annotated\nimport models\nfrom app.db import get_db\n\n\n@app.get(\"/a\")\n@require_auth\ndef a(db: Annotated[models.User, Depends(get_db)]): ...\n".to_string();
        let (uri, state, cursor) = extract_state(&src, "models.User");
        let actions = run(&state, &uri, cursor);
        let action = action_titled(&actions, "`UserDep`").expect("alias from last dotted segment");
        assert_eq!(
            apply_action(action, &uri, &src),
            "from fastapi import Depends\nfrom typing import Annotated\nimport models\nfrom app.db import get_db\n\n\nUserDep = Annotated[models.User, Depends(get_db)]\n\n\n@app.get(\"/a\")\n@require_auth\ndef a(db: UserDep): ...\n"
        );
    }

    #[test]
    fn extract_dependency_imports_annotated_after_future_imports() {
        let src = "from __future__ import annotations\nfrom fastapi import Depends\nfrom app.db import Session, get_db\n\n\n@app.get(\"/a\")\ndef a(db: Annotated[Session, Depends(get_db)]): ...\n";
        let (uri, state, cursor) = extract_state(src, "Session");
        let actions = run(&state, &uri, cursor);
        let action = action_titled(&actions, "`SessionDep`").expect("extract");
        assert_eq!(
            apply_action(action, &uri, src),
            "from __future__ import annotations\nfrom typing import Annotated\nfrom fastapi import Depends\nfrom app.db import Session, get_db\n\n\nSessionDep = Annotated[Session, Depends(get_db)]\n\n\n@app.get(\"/a\")\ndef a(db: SessionDep): ...\n"
        );
    }

    #[test]
    fn extract_dependency_not_offered_for_non_identifier_types() {
        for ty in ["list[int]", "Session | None"] {
            let src = format!(
                "{EXTRACT_HEAD}@app.get(\"/a\")\ndef a(db: Annotated[{ty}, Depends(get_db)]): ...\n"
            );
            let (uri, state, cursor) = extract_state(&src, ty);
            assert!(
                action_titled(&run(&state, &uri, cursor), "Extract").is_none(),
                "{ty} must not produce an alias"
            );
        }
    }

    #[test]
    fn extract_dependency_not_offered_when_type_defined_after_use() {
        let src = format!(
            "{EXTRACT_HEAD}@app.get(\"/a\")\ndef a(db: Annotated[Later, Depends(get_db)]): ...\n\n\nclass Later: ...\n"
        );
        let (uri, state, cursor) = extract_state(&src, "Later");
        assert!(action_titled(&run(&state, &uri, cursor), "Extract").is_none());
    }

    #[test]
    fn extract_dependency_not_offered_when_dep_undefined() {
        let src = format!(
            "{EXTRACT_HEAD}@app.get(\"/a\")\ndef a(db: Annotated[Session, Depends(get_db)]): ...\n"
        );
        let (uri, state, cursor) = extract_state(&src, "Session");
        state.file_facts.get_mut(&uri).unwrap().dep_defs.clear();
        assert!(action_titled(&run(&state, &uri, cursor), "Extract").is_none());
    }

    #[test]
    fn extract_dependency_not_offered_when_alias_already_bound() {
        let src = format!(
            "{EXTRACT_HEAD}SessionDep = 1\n\n\n@app.get(\"/a\")\ndef a(db: Annotated[Session, Depends(get_db)]): ...\n"
        );
        let (uri, state, cursor) = extract_state(&src, "Session");
        assert!(action_titled(&run(&state, &uri, cursor), "Extract").is_none());
    }

    #[test]
    fn extract_dependency_replaces_all_occurrences_in_file() {
        let src = format!(
            "{EXTRACT_HEAD}@app.get(\"/a\")\ndef a(db: Annotated[Session, Depends(get_db)]): ...\n\n\n@app.get(\"/b\")\ndef b(db: Annotated[Session, Depends(get_db)]): ...\n"
        );
        let (uri, state, cursor) = extract_state(&src, "Session");
        let second_start = src.rfind("Annotated[Session, Depends(get_db)]").unwrap();
        let second = Range {
            start: offset_to_position(src.as_bytes(), second_start, Encoding::Utf16),
            end: offset_to_position(
                src.as_bytes(),
                second_start + "Annotated[Session, Depends(get_db)]".len(),
                Encoding::Utf16,
            ),
        };
        {
            let mut facts = state.file_facts.get_mut(&uri).unwrap();
            let mut ap = facts.annotated_params[0].clone();
            ap.annotation_range = second;
            ap.containing_func = "b".to_owned();
            facts.annotated_params.push(ap);
        }
        let actions = run(&state, &uri, cursor);
        let action = action_titled(&actions, "`SessionDep`").expect("extract");
        assert_eq!(
            apply_action(action, &uri, &src),
            format!(
                "{EXTRACT_HEAD}SessionDep = Annotated[Session, Depends(get_db)]\n\n\n@app.get(\"/a\")\ndef a(db: SessionDep): ...\n\n\n@app.get(\"/b\")\ndef b(db: SessionDep): ...\n"
            )
        );
    }

    #[test]
    fn extract_dependency_workspace_skipped_when_type_cannot_be_imported_in_deps() {
        let handler_src = "from sqlalchemy.orm import Session\nfrom typing import Annotated\nfrom fastapi import Depends\nfrom app.deps import get_db\n\n\n@app.get(\"/a\")\ndef a(db: Annotated[Session, Depends(get_db)]): ...\n";
        let (uri, state, cursor) = extract_state(handler_src, "Session");
        let deps_uri: Uri = "file:///project/app/deps.py".parse().unwrap();
        state
            .file_sources
            .insert(deps_uri.clone(), "from fastapi import Depends\n".to_owned());
        state
            .file_facts
            .insert(deps_uri.clone(), FileFacts::new(deps_uri));
        // `imported_from` has no entry for `Session`, so deps.py cannot import it.
        let actions = run(&state, &uri, cursor);
        assert!(action_titled(&actions, "(workspace)").is_none());
        assert!(action_titled(&actions, "`SessionDep`").is_some());
    }

    // ── create-dependency tests ──────────────────────────────────────────────

    fn dep_state(src: &str, name: &str, called: bool) -> (Uri, Arc<WorkspaceState>, Position) {
        let uri: Uri = "file:///project/app/routes.py".parse().unwrap();
        let needle = if called {
            format!("Depends({name}())")
        } else {
            format!("Depends({name})")
        };
        let range = range_of(src, &needle);
        let mut facts = FileFacts::new(uri.clone());
        facts.dep_refs.push(crate::state::DepRef {
            name: name.to_owned(),
            range,
            is_called: called,
            callee_range: None,
            containing_func: Some("x".to_owned()),
            caller_node_id: None,
        });
        (
            uri.clone(),
            state_with_source(&uri, src, facts),
            range.start,
        )
    }

    #[test]
    fn create_dependency_inserts_stub_above_first_stacked_decorator() {
        let src = "from fastapi import Depends\n\n\n@app.get(\"/x\")\n@require\ndef x(u=Depends(current_user)): ...\n";
        let (uri, state, cursor) = dep_state(src, "current_user", false);
        let actions = run(&state, &uri, cursor);
        let action = action_titled(&actions, "Create dependency `current_user`").expect("create");
        assert_eq!(
            apply_action(action, &uri, src),
            "from fastapi import Depends\n\n\ndef current_user():\n    ...\n\n\n@app.get(\"/x\")\n@require\ndef x(u=Depends(current_user)): ...\n"
        );
    }

    #[test]
    fn create_dependency_not_offered_for_bound_dotted_or_empty_names() {
        let imported = "from fastapi import Depends\nfrom auth import current_user\n\n\n@app.get(\"/x\")\ndef x(u=Depends(current_user)): ...\n";
        let (uri, state, cursor) = dep_state(imported, "current_user", false);
        assert!(action_titled(&run(&state, &uri, cursor), "Create dependency").is_none());

        let assigned = "from fastapi import Depends\noauth2_scheme = make()\n\n\n@app.get(\"/x\")\ndef x(u=Depends(oauth2_scheme)): ...\n";
        let (uri, state, cursor) = dep_state(assigned, "oauth2_scheme", false);
        assert!(action_titled(&run(&state, &uri, cursor), "Create dependency").is_none());

        let defined = "from fastapi import Depends\n\n\ndef helper(): ...\n\n\n@app.get(\"/x\")\ndef x(u=Depends(helper)): ...\n";
        let (uri, state, cursor) = dep_state(defined, "helper", false);
        assert!(action_titled(&run(&state, &uri, cursor), "Create dependency").is_none());

        let dotted = "from fastapi import Depends\nimport deps\n\n\n@app.get(\"/x\")\ndef x(u=Depends(deps.get_db)): ...\n";
        let (uri, state, cursor) = dep_state(dotted, "deps.get_db", false);
        assert!(action_titled(&run(&state, &uri, cursor), "Create dependency").is_none());

        let empty = "from fastapi import Depends\n\n\n@app.get(\"/x\")\ndef x(u=Depends()): ...\n";
        let (uri, state, _) = dep_state(empty, "", false);
        let on_call = range_of(empty, "Depends()").start;
        assert!(action_titled(&run(&state, &uri, on_call), "Create dependency").is_none());
    }

    #[test]
    fn create_dependency_not_offered_for_called_dependency() {
        let src = "from fastapi import Depends\n\n\n@app.get(\"/x\")\ndef x(u=Depends(make_dep())): ...\n";
        let (uri, state, cursor) = dep_state(src, "make_dep", true);
        assert!(action_titled(&run(&state, &uri, cursor), "Create dependency").is_none());
    }

    #[test]
    fn create_dependency_targets_deps_py_when_present() {
        let src = "from __future__ import annotations\n\n@app.get(\"/x\")\ndef x(u=Depends(current_user)): ...\n";
        let (uri, state, cursor) = dep_state(src, "current_user", false);
        let deps_uri: Uri = "file:///project/app/deps.py".parse().unwrap();
        let deps_src = "from fastapi import Depends\n";
        state
            .file_sources
            .insert(deps_uri.clone(), deps_src.to_owned());
        let actions = run(&state, &uri, cursor);
        let action = action_titled(&actions, "Create dependency `current_user` in app.deps")
            .expect("create");
        assert_eq!(
            apply_action(action, &deps_uri, deps_src),
            "from fastapi import Depends\n\n\ndef current_user():\n    ...\n"
        );
        assert_eq!(
            apply_action(action, &uri, src),
            "from __future__ import annotations\n\nfrom app.deps import current_user\n@app.get(\"/x\")\ndef x(u=Depends(current_user)): ...\n"
        );
    }

    #[test]
    fn create_dependency_not_offered_when_cursor_misses_range() {
        let src = "from fastapi import Depends\n\n\n@app.get(\"/x\")\ndef x(u=Depends(current_user)): ...\n";
        let (uri, state, _) = dep_state(src, "current_user", false);
        assert!(
            action_titled(&run(&state, &uri, Position::new(0, 0)), "Create dependency").is_none()
        );
    }

    #[test]
    fn extract_router_not_offered_when_router_already_included() {
        // Routes are on `router` which is already included via include_router in main.py.
        // The action should NOT be offered.
        let source = "@router.get(\"/books\")\ndef list_books(): ...\n@router.get(\"/books/{book_id}\")\ndef get_book(book_id: int): ...\n";
        let uri: Uri = "file:///project/books.py".parse().unwrap();
        let main_uri: Uri = "file:///project/main.py".parse().unwrap();

        let pr1 = Range {
            start: Position::new(0, 12),
            end: Position::new(0, 20),
        };
        let hr1 = Range {
            start: Position::new(1, 0),
            end: Position::new(1, 20),
        };
        let pr2 = Range {
            start: Position::new(2, 12),
            end: Position::new(2, 30),
        };
        let hr2 = Range {
            start: Position::new(3, 0),
            end: Position::new(3, 30),
        };

        let rr1 = RouteRecord {
            id: RouteId::new(&uri, "list_books", &Method::Get),
            ordinal: 0,
            name: "list_books".to_owned(),
            method: Method::Get,
            resolved_path: ResolvedPath::Resolved("/api/books".to_owned()),
            decorator_path: "/books".to_owned(),
            chain: vec![], // chain is always empty in production
            handler: StateLocation {
                uri: uri.clone(),
                range: hr1,
            },
            path_params: vec![],
            response_model: None,
            response_model_range: None,
            return_annotation: None,
            dependencies: vec![],
            middleware: vec![],
            path_range: Some(pr1),
            path_quote_width: None,
            handler_params: vec![],
            handler_param_ranges: vec![],
            param_insert: None,
            block_range: Range::default(),
            operation_id: None,
            operation_id_range: None,
            tags: vec![],
            param_markers: vec![],
            root_app: None,
            handler_has_splat_args: false,
            handler_params_known: true,
        };
        let rr2 = RouteRecord {
            id: RouteId::new(&uri, "get_book", &Method::Get),
            ordinal: 1,
            name: "get_book".to_owned(),
            method: Method::Get,
            resolved_path: ResolvedPath::Resolved("/api/books/{book_id}".to_owned()),
            decorator_path: "/books/{book_id}".to_owned(),
            chain: vec![],
            handler: StateLocation {
                uri: uri.clone(),
                range: hr2,
            },
            path_params: vec![],
            response_model: None,
            response_model_range: None,
            return_annotation: None,
            dependencies: vec![],
            middleware: vec![],
            path_range: Some(pr2),
            path_quote_width: None,
            handler_params: vec![],
            handler_param_ranges: vec![],
            param_insert: None,
            block_range: Range::default(),
            operation_id: None,
            operation_id_range: None,
            tags: vec![],
            param_markers: vec![],
            root_app: None,
            handler_has_splat_args: false,
            handler_params_known: true,
        };

        let state =
            WorkspaceState::new(ResolvedConfig::default_for_root(PathBuf::from("/project")));
        let mut books_facts = FileFacts::new(uri.clone());
        books_facts
            .routes
            .push(make_route_fact("list_books", "router", "/books", pr1, hr1));
        books_facts.routes.push(make_route_fact(
            "get_book",
            "router",
            "/books/{book_id}",
            pr2,
            hr2,
        ));
        state.file_facts.insert(uri.clone(), books_facts);
        state.file_sources.insert(uri.clone(), source.to_owned());

        // main.py includes the router — this is what gates the action
        let mut main_facts = FileFacts::new(main_uri.clone());
        main_facts.includes.push(crate::state::IncludeCall {
            target: "router".to_owned(),
            prefix: crate::state::PrefixValue::Literal("/api".to_owned()),
            app_name: "app".to_owned(),
            dependencies: vec![],
            range: Range::default(),
            ..Default::default()
        });
        state.file_facts.insert(main_uri, main_facts);

        let mut linked = Linked::default();
        linked.route_index.insert(rr1.id.clone(), vec![rr1]);
        linked.route_index.insert(rr2.id.clone(), vec![rr2]);
        state.linked.store(Arc::new(linked));

        let params = make_params(&uri, Position::new(1, 0));
        let actions = code_actions(&state, &params, &PathBuf::from("/project"), &[], false);

        let extract_actions: Vec<_> = actions
            .iter()
            .filter(|a| {
                if let CodeActionOrCommand::CodeAction(ca) = a {
                    ca.title.contains("Extract router")
                } else {
                    false
                }
            })
            .collect();
        assert!(
            extract_actions.is_empty(),
            "must not offer extract router when router is already included"
        );
    }

    // ── tpl/missing-template quick fixes ─────────────────────────────────────

    fn tpl_ref_range() -> Range {
        Range {
            start: Position::new(2, 40),
            end: Position::new(2, 55),
        }
    }

    /// Source that puts a `"` at column 40 of line 2, matching tpl_ref_range.
    fn tpl_ref_source() -> String {
        "# line 0\n# line 1\n".to_owned() + &" ".repeat(40) + "\"some_template.html\"\n"
    }

    #[test]
    fn change_to_near_miss_offered_when_suggestion_exists() {
        use crate::state::TemplateRef;
        let uri: Uri = "file:///project/app/main.py".parse().unwrap();
        let state =
            WorkspaceState::new(ResolvedConfig::default_for_root(PathBuf::from("/project")));
        let mut facts = FileFacts::new(uri.clone());
        // typo: "book_lst.html" instead of "book_list.html"
        facts.templates.push(TemplateRef {
            path: "book_lst.html".to_owned(),
            range: tpl_ref_range(),
            env_var: None,
        });
        state.file_facts.insert(uri.clone(), facts);
        state.file_sources.insert(uri.clone(), tpl_ref_source());

        let mut linked = Linked::default();
        linked.template_index.insert(
            "book_list.html".to_owned(),
            "file:///project/tpl/book_list.html".parse().unwrap(),
        );
        state.linked.store(Arc::new(linked));

        let cursor = Position::new(2, 45);
        let actions = code_actions(
            &state,
            &make_params(&uri, cursor),
            &PathBuf::from("/project"),
            &[],
            false,
        );
        let titles: Vec<&str> = actions
            .iter()
            .filter_map(|a| {
                if let CodeActionOrCommand::CodeAction(ca) = a {
                    Some(ca.title.as_str())
                } else {
                    None
                }
            })
            .collect();
        assert!(
            titles.iter().any(|t| t.contains("book_list.html")),
            "change-to action should be offered"
        );
    }

    #[test]
    fn create_template_not_offered_without_can_create_files() {
        use crate::state::TemplateRef;
        let uri: Uri = "file:///project/app/main.py".parse().unwrap();
        let state =
            WorkspaceState::new(ResolvedConfig::default_for_root(PathBuf::from("/project")));
        let mut facts = FileFacts::new(uri.clone());
        facts.templates.push(TemplateRef {
            path: "new.html".to_owned(),
            range: tpl_ref_range(),
            env_var: None,
        });
        state.file_facts.insert(uri.clone(), facts);
        state
            .can_create_files
            .store(false, std::sync::atomic::Ordering::Relaxed);

        let mut linked = Linked::default();
        linked.template_index.insert(
            "other.html".to_owned(),
            "file:///project/tpl/other.html".parse().unwrap(),
        );
        state.linked.store(Arc::new(linked));

        let cursor = Position::new(2, 45);
        let actions = code_actions(
            &state,
            &make_params(&uri, cursor),
            &PathBuf::from("/project"),
            &[],
            false,
        );
        let create_actions: Vec<_> = actions
            .iter()
            .filter(|a| {
                if let CodeActionOrCommand::CodeAction(ca) = a {
                    ca.title.contains("Create") && ca.title.contains("new.html")
                } else {
                    false
                }
            })
            .collect();
        assert!(
            create_actions.is_empty(),
            "create action must not appear without can_create_files"
        );
    }

    #[test]
    fn create_template_offered_when_can_create_files_and_root_exists() {
        use crate::state::TemplateRef;
        let uri: Uri = "file:///project/app/main.py".parse().unwrap();
        let mut cfg = ResolvedConfig::default_for_root(PathBuf::from("/project"));
        cfg.template_roots = vec![PathBuf::from("/project/templates")];
        let state = WorkspaceState::new(cfg);
        let mut facts = FileFacts::new(uri.clone());
        facts.templates.push(TemplateRef {
            path: "new.html".to_owned(),
            range: tpl_ref_range(),
            env_var: None,
        });
        state.file_facts.insert(uri.clone(), facts);
        state.file_sources.insert(uri.clone(), tpl_ref_source());
        state
            .can_create_files
            .store(true, std::sync::atomic::Ordering::Relaxed);

        let mut linked = Linked::default();
        linked.template_index.insert(
            "other.html".to_owned(),
            "file:///project/templates/other.html".parse().unwrap(),
        );
        state.linked.store(Arc::new(linked));

        let cursor = Position::new(2, 45);
        let actions = code_actions(
            &state,
            &make_params(&uri, cursor),
            &PathBuf::from("/project"),
            &[],
            false,
        );
        let create_actions: Vec<_> = actions
            .iter()
            .filter(|a| {
                if let CodeActionOrCommand::CodeAction(ca) = a {
                    ca.title.contains("Create") && ca.title.contains("new.html")
                } else {
                    false
                }
            })
            .collect();
        assert!(
            !create_actions.is_empty(),
            "create action must appear when can_create_files=true and root exists"
        );
    }

    #[test]
    fn no_template_actions_when_template_found_in_index() {
        use crate::state::TemplateRef;
        let uri: Uri = "file:///project/app/main.py".parse().unwrap();
        let state =
            WorkspaceState::new(ResolvedConfig::default_for_root(PathBuf::from("/project")));
        let mut facts = FileFacts::new(uri.clone());
        facts.templates.push(TemplateRef {
            path: "index.html".to_owned(),
            range: tpl_ref_range(),
            env_var: None,
        });
        state.file_facts.insert(uri.clone(), facts);
        state
            .can_create_files
            .store(true, std::sync::atomic::Ordering::Relaxed);

        let mut linked = Linked::default();
        linked.template_index.insert(
            "index.html".to_owned(),
            "file:///project/tpl/index.html".parse().unwrap(),
        );
        state.linked.store(Arc::new(linked));

        let cursor = Position::new(2, 45);
        let actions = code_actions(
            &state,
            &make_params(&uri, cursor),
            &PathBuf::from("/project"),
            &[],
            false,
        );
        let tpl_actions: Vec<_> = actions
            .iter()
            .filter(|a| {
                if let CodeActionOrCommand::CodeAction(ca) = a {
                    ca.title.contains("index.html")
                } else {
                    false
                }
            })
            .collect();
        assert!(
            tpl_actions.is_empty(),
            "no template actions when template is found"
        );
    }

    #[test]
    fn create_template_path_traversal_is_rejected() {
        use crate::state::TemplateRef;
        let uri: Uri = "file:///project/app/main.py".parse().unwrap();
        let mut cfg = ResolvedConfig::default_for_root(PathBuf::from("/project"));
        cfg.template_roots = vec![PathBuf::from("/project/templates")];
        let state = WorkspaceState::new(cfg);
        state
            .can_create_files
            .store(true, std::sync::atomic::Ordering::Relaxed);

        // Simulate a template string containing path traversal: "../../etc/passwd"
        let evil_path = "../../etc/passwd".to_owned();
        let mut facts = FileFacts::new(uri.clone());
        facts.templates.push(TemplateRef {
            path: evil_path.clone(),
            range: tpl_ref_range(),
            env_var: None,
        });
        state.file_facts.insert(uri.clone(), facts);

        let mut linked = Linked::default();
        linked.template_index.insert(
            "other.html".to_owned(),
            "file:///project/templates/other.html".parse().unwrap(),
        );
        state.linked.store(Arc::new(linked));

        let cursor = Position::new(2, 45);
        let actions = code_actions(
            &state,
            &make_params(&uri, cursor),
            &PathBuf::from("/project"),
            &[],
            false,
        );
        // Must NOT offer a "Create" action that would write outside the template root
        let create_actions: Vec<_> = actions
            .iter()
            .filter(|a| {
                if let CodeActionOrCommand::CodeAction(ca) = a {
                    ca.title.starts_with("Create") && ca.title.contains(&evil_path)
                } else {
                    false
                }
            })
            .collect();
        assert!(
            create_actions.is_empty(),
            "path traversal in template name must not produce Create action"
        );
    }

    #[test]
    fn no_template_actions_when_cursor_outside_string_range() {
        use crate::state::TemplateRef;
        let uri: Uri = "file:///project/app/main.py".parse().unwrap();
        let state =
            WorkspaceState::new(ResolvedConfig::default_for_root(PathBuf::from("/project")));
        let mut facts = FileFacts::new(uri.clone());
        facts.templates.push(TemplateRef {
            path: "missing.html".to_owned(),
            range: tpl_ref_range(),
            env_var: None,
        });
        state.file_facts.insert(uri.clone(), facts);

        let mut linked = Linked::default();
        linked.template_index.insert(
            "other.html".to_owned(),
            "file:///project/tpl/other.html".parse().unwrap(),
        );
        state.linked.store(Arc::new(linked));

        // Cursor is on a completely different line/column — outside tpl_ref_range().
        let cursor = Position::new(10, 0);
        let actions = code_actions(
            &state,
            &make_params(&uri, cursor),
            &PathBuf::from("/project"),
            &[],
            false,
        );
        let tpl_actions: Vec<_> = actions
            .iter()
            .filter(|a| {
                if let CodeActionOrCommand::CodeAction(ca) = a {
                    ca.title.contains("missing.html")
                } else {
                    false
                }
            })
            .collect();
        assert!(
            tpl_actions.is_empty(),
            "no template actions when cursor outside string range"
        );
    }

    #[test]
    fn import_insert_line_empty_file() {
        assert_eq!(import_insert_line(""), 0);
    }

    #[test]
    fn import_insert_line_no_header() {
        assert_eq!(import_insert_line("import fastapi\n"), 0);
    }

    #[test]
    fn import_insert_line_after_future() {
        let src = "from __future__ import annotations\nimport fastapi\n";
        assert_eq!(import_insert_line(src), 1);
    }

    #[test]
    fn import_insert_line_after_docstring_and_future() {
        let src =
            "\"\"\"Module docstring.\"\"\"\nfrom __future__ import annotations\nimport fastapi\n";
        assert_eq!(import_insert_line(src), 2);
    }

    #[test]
    fn import_insert_line_after_multiline_docstring() {
        let src = "\"\"\"\nMulti-line docstring.\n\"\"\"\nfrom __future__ import annotations\n";
        assert_eq!(import_insert_line(src), 4);
    }

    // ── param_rename_edits ───────────────────────────────────────────────────

    fn rename(src: &str, def_needle: &str, old: &str, new: &str) -> Option<String> {
        let tree = parse_file(src.as_bytes());
        let handler = range_of(src, def_needle);
        let edits = param_rename_edits(src, &tree, handler, old, new, Encoding::Utf16)?;
        let out = apply_edits(src, &edits);
        assert_parses_clean(&out);
        Some(out)
    }

    #[test]
    fn rename_updates_signature_and_every_body_reference() {
        let src = "def get_user(user_idd: int, q: str = None):\n    x = {\"id\": user_idd, 'q': q}\n    print(f\"{user_idd}\")\n    return obj.user_idd, call(user_idd=user_idd)\n";
        assert_eq!(
            rename(src, "def get_user", "user_idd", "user_id").unwrap(),
            "def get_user(user_id: int, q: str = None):\n    x = {\"id\": user_id, 'q': q}\n    print(f\"{user_id}\")\n    return obj.user_idd, call(user_idd=user_id)\n"
        );
    }

    #[test]
    fn rename_edits_are_descending_and_use_negotiated_columns() {
        let src = "def f(naïve):\n    return 'é', naïve\n";
        let tree = parse_file(src.as_bytes());
        let handler = range_of(src, "def f");
        let edits =
            param_rename_edits(src, &tree, handler, "naïve", "plain", Encoding::Utf16).unwrap();
        assert_eq!(edits.len(), 2);
        assert!(
            edits[0].range.start > edits[1].range.start,
            "descending order"
        );
        assert_eq!(edits[0].range.start, Position::new(1, 16), "UTF-16 column");
        let edits8 =
            param_rename_edits(src, &tree, handler, "naïve", "plain", Encoding::Utf8).unwrap();
        assert_eq!(edits8[0].range.start, Position::new(1, 17), "UTF-8 column");
    }

    #[test]
    fn rename_refuses_when_new_name_already_used() {
        let src = "def f(a):\n    b = 1\n    return a\n";
        assert!(rename(src, "def f", "a", "b").is_none());
        let in_default = "def f(a, b=1):\n    return a\n";
        assert!(rename(in_default, "def f", "a", "b").is_none());
    }

    #[test]
    fn rename_refuses_when_old_name_is_rebound() {
        for body in [
            "    a = 5\n    return a\n",
            "    for a in range(3):\n        pass\n    return 1\n",
            "    import a\n    return 1\n",
            "    with open('x') as a:\n        pass\n    return 1\n",
            "    return [a for a in range(3)]\n",
            "    global a\n    return 1\n",
        ] {
            let src = format!("def f(a):\n{body}");
            assert!(rename(&src, "def f", "a", "b").is_none(), "{body}");
        }
    }

    #[test]
    fn rename_skips_nested_scopes_that_shadow_the_name() {
        let src =
            "def f(a):\n    g = lambda a: a + 1\n    def h(a=a):\n        return a\n    return a\n";
        assert_eq!(
            rename(src, "def f", "a", "b").unwrap(),
            "def f(b):\n    g = lambda a: a + 1\n    def h(a=b):\n        return a\n    return b\n"
        );
    }

    #[test]
    fn rename_refuses_unknown_param_or_invalid_name() {
        let src = "def f(a):\n    return a\n";
        assert!(rename(src, "def f", "zzz", "b").is_none());
        assert!(rename(src, "def f", "a", "class").is_none());
        assert!(rename(src, "def f", "a", "not valid").is_none());
    }

    #[test]
    fn rename_handles_keyword_only_and_nested_closure_references() {
        let src = "def f(x, *, flag: bool = False):\n    def inner():\n        return flag\n    return inner, x\n";
        assert_eq!(
            rename(src, "def f", "flag", "enabled").unwrap(),
            "def f(x, *, enabled: bool = False):\n    def inner():\n        return enabled\n    return inner, x\n"
        );
    }

    // ── move route above ─────────────────────────────────────────────────────

    // ── create model (disk-backed) ───────────────────────────────────────────

    struct TempProject(PathBuf);

    impl TempProject {
        fn new(tag: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("fastapi-lsp-ca-{}-{tag}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn write(&self, rel: &str, content: &str) -> Uri {
            let path = self.0.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, content).unwrap();
            path_to_uri(&path).unwrap()
        }
    }

    impl Drop for TempProject {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// State for a handler file whose route has `response_model=<model>`.
    fn model_state(
        project: &TempProject,
        handler_rel: &str,
        handler_src: &str,
        model: &str,
        source_roots: Vec<PathBuf>,
    ) -> (Uri, Arc<WorkspaceState>, Position) {
        let uri = project.write(handler_rel, handler_src);
        let rm_range = range_of(handler_src, model);
        let (id, mut record) = make_route_with_response_model(&uri, model, rm_range);
        record.response_model = Some(model.to_owned());
        let mut cfg = ResolvedConfig::default_for_root(project.0.clone());
        cfg.source_roots = source_roots;
        let state = WorkspaceState::new(cfg);
        state
            .file_facts
            .insert(uri.clone(), FileFacts::new(uri.clone()));
        state
            .file_sources
            .insert(uri.clone(), handler_src.to_owned());
        let mut linked = Linked::default();
        linked.route_index.insert(id, vec![record]);
        state.linked.store(Arc::new(linked));
        (uri, state, rm_range.start)
    }

    fn run_in(
        project: &TempProject,
        state: &WorkspaceState,
        uri: &Uri,
        at: Position,
    ) -> Vec<CodeActionOrCommand> {
        code_actions(state, &make_params(uri, at), &project.0, &[], false)
    }

    #[test]
    fn create_model_appends_to_unindexed_existing_file_and_imports_it() {
        let project = TempProject::new("append");
        let schemas_src = "from __future__ import annotations\n\nimport pydantic\n\n\nclass Other(pydantic.BaseModel):\n    x: int\n";
        let schemas_uri = project.write("schemas.py", schemas_src);
        let handler_src = "from __future__ import annotations\n\n@app.get(\"/b\", response_model=Book)\ndef b(): ...\n";
        let (uri, state, cursor) = model_state(&project, "app.py", handler_src, "Book", vec![]);
        // schemas.py exists only on disk: it is neither indexed nor in file_sources.
        assert!(!state.file_sources.contains_key(&schemas_uri));
        let actions = run_in(&project, &state, &uri, cursor);
        let action =
            action_titled(&actions, "Create model `Book` in schemas").expect("create model");
        assert_eq!(
            apply_action(action, &schemas_uri, schemas_src),
            "from __future__ import annotations\n\nfrom pydantic import BaseModel\nimport pydantic\n\n\nclass Other(pydantic.BaseModel):\n    x: int\n\n\nclass Book(BaseModel):\n    pass\n"
        );
        assert_eq!(
            apply_action(action, &uri, handler_src),
            "from __future__ import annotations\n\nfrom schemas import Book\n@app.get(\"/b\", response_model=Book)\ndef b(): ...\n"
        );
    }

    #[test]
    fn create_model_not_offered_when_class_exists_in_unindexed_file() {
        let project = TempProject::new("dup");
        project.write(
            "schemas.py",
            "import pydantic\n\n\nclass Book(pydantic.BaseModel):\n    title: str\n",
        );
        let handler_src = "@app.get(\"/b\", response_model=Book)\ndef b(): ...\n";
        let (uri, state, cursor) = model_state(&project, "app.py", handler_src, "Book", vec![]);
        assert!(action_titled(&run_in(&project, &state, &uri, cursor), "Create model").is_none());
    }

    #[test]
    fn create_model_uses_source_root_for_module_paths() {
        let project = TempProject::new("srclayout");
        let schemas_src = "from pydantic import BaseModel\n";
        let schemas_uri = project.write("src/app/schemas.py", schemas_src);
        let handler_src = "@app.get(\"/b\", response_model=Book)\ndef b(): ...\n";
        let (uri, state, cursor) = model_state(
            &project,
            "src/app/api.py",
            handler_src,
            "Book",
            vec![project.0.join("src")],
        );
        let actions = run_in(&project, &state, &uri, cursor);
        let action =
            action_titled(&actions, "Create model `Book` in app.schemas").expect("create model");
        assert_eq!(
            apply_action(action, &schemas_uri, schemas_src),
            "from pydantic import BaseModel\n\n\nclass Book(BaseModel):\n    pass\n"
        );
        assert_eq!(
            apply_action(action, &uri, handler_src),
            "from app.schemas import Book\n@app.get(\"/b\", response_model=Book)\ndef b(): ...\n"
        );
    }

    #[test]
    fn create_model_new_file_creates_schemas_with_import_in_handler() {
        let project = TempProject::new("newfile");
        let handler_src = "@app.get(\"/b\", response_model=Book)\ndef b(): ...\n";
        let (uri, state, cursor) = model_state(&project, "app.py", handler_src, "Book", vec![]);
        state
            .can_create_files
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let actions = run_in(&project, &state, &uri, cursor);
        let action =
            action_titled(&actions, "Create model `Book` in schemas").expect("create model");
        let Some(WorkspaceEdit {
            document_changes: Some(tower_lsp_server::ls_types::DocumentChanges::Operations(ops)),
            ..
        }) = &action.edit
        else {
            panic!("expected operations");
        };
        use tower_lsp_server::ls_types::{DocumentChangeOperation, ResourceOp};
        assert!(matches!(
            &ops[0],
            DocumentChangeOperation::Op(ResourceOp::Create(_))
        ));
        let DocumentChangeOperation::Edit(new_file) = &ops[1] else {
            panic!("expected content edit");
        };
        let OneOf::Left(te) = &new_file.edits[0] else {
            panic!("plain edit");
        };
        assert_parses_clean(&te.new_text);
        assert_eq!(
            te.new_text,
            "from pydantic import BaseModel\n\n\nclass Book(BaseModel):\n    pass\n"
        );
        let DocumentChangeOperation::Edit(handler) = &ops[2] else {
            panic!("expected handler import edit");
        };
        assert_eq!(handler.text_document.uri, uri);
    }

    // ── template "Change to" with astral characters ──────────────────────────

    #[test]
    fn change_to_uses_encoding_aware_offsets() {
        use crate::state::TemplateRef;
        let uri: Uri = "file:///project/app/main.py".parse().unwrap();
        let src = "x = (\"😀\", \"book_lst.html\")\n";
        let tpl_range = range_of(src, "\"book_lst.html\"");
        let mut facts = FileFacts::new(uri.clone());
        facts.templates.push(TemplateRef {
            path: "book_lst.html".to_owned(),
            range: tpl_range,
            env_var: None,
        });
        let state = state_with_source(&uri, src, facts);
        let mut linked = Linked::default();
        linked.template_index.insert(
            "book_list.html".to_owned(),
            "file:///project/tpl/book_list.html".parse().unwrap(),
        );
        state.linked.store(Arc::new(linked));
        let actions = run(
            &state,
            &uri,
            Position::new(0, tpl_range.start.character + 3),
        );
        let action = action_titled(&actions, "Change to 'book_list.html'").expect("change-to");
        assert_eq!(
            apply_action(action, &uri, src),
            "x = (\"😀\", \"book_list.html\")\n"
        );
    }

    // ── real-pipeline fixtures (real extractors + linker) ────────────────────

    const APP_HEAD: &str = "from fastapi import FastAPI\n\napp = FastAPI()\n\n\n";

    fn puri(path: &str) -> Uri {
        format!("file:///project/{path}").parse().unwrap()
    }

    /// Index `files` (paths under `/project`) with the real extractors and link them.
    async fn real_state(files: &[(&str, &str)]) -> Arc<WorkspaceState> {
        let state =
            WorkspaceState::new(ResolvedConfig::default_for_root(PathBuf::from("/project")));
        for (path, src) in files {
            let uri = puri(path);
            let tree = parse_file(src.as_bytes());
            let facts = crate::server::extract_all_facts(
                src.as_bytes(),
                &tree,
                &uri,
                false,
                &[],
                Encoding::Utf16,
            );
            state.file_facts.insert(uri.clone(), facts);
            state.file_sources.insert(uri, (*src).to_owned());
        }
        crate::linking::relink(&state).await;
        state
    }

    /// Actions at `needle` (+ `delta` columns) in `path`.
    fn actions_at(
        state: &WorkspaceState,
        path: &str,
        src: &str,
        needle: &str,
        delta: u32,
    ) -> Vec<CodeActionOrCommand> {
        let start = range_of(src, needle).start;
        run(
            state,
            &puri(path),
            Position::new(start.line, start.character + delta),
        )
    }

    fn titles(actions: &[CodeActionOrCommand]) -> Vec<&str> {
        actions
            .iter()
            .filter_map(|a| match a {
                CodeActionOrCommand::CodeAction(ca) => Some(ca.title.as_str()),
                _ => None,
            })
            .collect()
    }

    // ── add parameter ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn add_parameter_follows_signature_layout() {
        let cases = [
            ("def f():", "def f(x: str):"),
            (
                "def f(request: Request):",
                "def f(request: Request, x: str):",
            ),
            (
                "def f(q: int = 0, db=Depends(get_db)):",
                "def f(x: str, q: int = 0, db=Depends(get_db)):",
            ),
            (
                "def f(\n    q: int,\n    limit: int,\n):",
                "def f(\n    q: int,\n    limit: int,\n    x: str,\n):",
            ),
            (
                "def f(\n    q: int\n):",
                "def f(\n    q: int,\n    x: str\n):",
            ),
            (
                "def f(\n    q: int = 0,\n):",
                "def f(\n    x: str,\n    q: int = 0,\n):",
            ),
            ("def f(q: int, /):", "def f(q: int, /, x: str):"),
            (
                "def f(q: int, /, r: int = 1):",
                "def f(q: int, /, x: str, r: int = 1):",
            ),
        ];
        for (sig, want) in cases {
            let src = format!("{APP_HEAD}@app.get(\"/items/{{x}}\")\n{sig}\n    return 1\n");
            let state = real_state(&[("main.py", &src)]).await;
            let actions = actions_at(&state, "main.py", &src, "{x}", 1);
            let action = action_titled(&actions, "Add parameter `x: str`")
                .unwrap_or_else(|| panic!("no add-parameter action for `{sig}`"));
            assert_eq!(
                apply_action(action, &puri("main.py"), &src),
                format!("{APP_HEAD}@app.get(\"/items/{{x}}\")\n{want}\n    return 1\n"),
                "for `{sig}`"
            );
        }
    }

    #[tokio::test]
    async fn add_parameter_not_offered_when_it_would_change_meaning() {
        // `json` is a module global used in the body: a parameter would shadow it.
        let shadows = format!(
            "{APP_HEAD}import json\n\n\n@app.get(\"/items/{{json}}\")\ndef f():\n    return json.dumps(1)\n"
        );
        // A default before `/` makes a required parameter impossible after it.
        let positional =
            format!("{APP_HEAD}@app.get(\"/items/{{x}}\")\ndef f(q: int = 0, /):\n    return 1\n");
        for (src, needle) in [(&shadows, "{json}"), (&positional, "{x}")] {
            let state = real_state(&[("main.py", src)]).await;
            let actions = actions_at(&state, "main.py", src, needle, 1);
            assert!(
                action_titled(&actions, "Add parameter").is_none(),
                "offered for:\n{src}"
            );
        }
    }

    #[tokio::test]
    async fn stacked_decorators_yield_one_rename_and_one_segment_fix_for_every_path() {
        let src = format!(
            "{APP_HEAD}@app.get(\"/r/{{user_id}}\")\n@app.put(\"/q/{{user_id}}\")\ndef h(user_idd: int):\n    return {{\"id\": user_idd}}\n"
        );
        let state = real_state(&[("main.py", &src)]).await;
        let actions = actions_at(&state, "main.py", &src, "user_idd: int", 0);
        let all = titles(&actions);
        assert_eq!(
            all.iter()
                .filter(|t| t.contains("Rename parameter"))
                .count(),
            1,
            "{all:?}"
        );
        assert_eq!(
            all.iter().filter(|t| t.contains("segment")).count(),
            1,
            "{all:?}"
        );
        let seg = action_titled(&actions, "segment").unwrap();
        assert_eq!(
            apply_action(seg, &puri("main.py"), &src),
            format!(
                "{APP_HEAD}@app.get(\"/r/{{user_id}}/{{user_idd}}\")\n@app.put(\"/q/{{user_id}}/{{user_idd}}\")\ndef h(user_idd: int):\n    return {{\"id\": user_idd}}\n"
            )
        );
    }

    // ── rename guards ────────────────────────────────────────────────────────

    #[test]
    fn rename_refuses_when_a_nested_def_is_named_like_the_new_parameter() {
        let src = "def h(user_idd: int):\n    def user_id(user_idd):\n        return user_idd * 2\n    return {\"id\": user_idd}\n";
        assert!(rename(src, "def h", "user_idd", "user_id").is_none());
        let rebinding =
            "def h(user_idd: int):\n    def user_idd():\n        return 1\n    return user_idd\n";
        assert!(rename(rebinding, "def h", "user_idd", "user_id").is_none());
        let lambda_param =
            "def h(user_idd: int):\n    f = lambda user_id: user_id\n    return f(user_idd)\n";
        assert!(rename(lambda_param, "def h", "user_idd", "user_id").is_none());
    }

    // ── move route above ─────────────────────────────────────────────────────

    fn move_title(actions: &[CodeActionOrCommand]) -> Option<&CodeAction> {
        action_titled(actions, "Move route above")
    }

    #[tokio::test]
    async fn move_route_moves_whole_multiline_decorator_block() {
        let body = "@app.get(\n    \"/items/{item_id}\",\n    summary=\"s\",\n)\ndef get_item(item_id: int):\n    return 1\n\n\n@app.get(\"/items/featured\")\ndef featured():\n    return 2\n";
        let src = format!("{APP_HEAD}{body}");
        let state = real_state(&[("main.py", &src)]).await;
        let actions = actions_at(&state, "main.py", &src, "def featured(", 0);
        let action = move_title(&actions).expect("move action");
        assert_eq!(
            doc_edits_for(action, &puri("main.py")).len(),
            2,
            "one delete and one insert"
        );
        assert_eq!(
            apply_action(action, &puri("main.py"), &src),
            format!(
                "{APP_HEAD}@app.get(\"/items/featured\")\ndef featured():\n    return 2\n\n\n@app.get(\n    \"/items/{{item_id}}\",\n    summary=\"s\",\n)\ndef get_item(item_id: int):\n    return 1\n"
            )
        );
    }

    #[tokio::test]
    async fn move_route_works_without_trailing_newline_and_with_crlf() {
        let body = "@app.get(\"/a/{id}\")\ndef a(id): ...\n\n@app.get(\"/a/new\")\ndef c(): ...";
        let src = format!("{APP_HEAD}{body}").replace('\n', "\r\n");
        let state = real_state(&[("main.py", &src)]).await;
        let actions = actions_at(&state, "main.py", &src, "def c(", 0);
        let action = move_title(&actions).expect("move action");
        assert_eq!(
            apply_action(action, &puri("main.py"), &src),
            format!("{APP_HEAD}@app.get(\"/a/new\")\ndef c(): ...\n\n@app.get(\"/a/{{id}}\")\ndef a(id): ...\n")
                .replace('\n', "\r\n")
        );
    }

    #[tokio::test]
    async fn move_route_not_offered_for_indented_blocks() {
        let src = format!(
            "{APP_HEAD}class R:\n    @app.get(\"/a/{{id}}\")\n    def a(self, id): ...\n\n    @app.get(\"/a/new\")\n    def c(self): ...\n"
        );
        let state = real_state(&[("main.py", &src)]).await;
        let indexed: usize = state.linked.load().route_index.values().map(Vec::len).sum();
        assert_eq!(indexed, 2, "both indented routes are linked");
        let actions = actions_at(&state, "main.py", &src, "def c(", 0);
        assert!(move_title(&actions).is_none());
    }

    #[tokio::test]
    async fn move_route_not_offered_across_objects() {
        // The shadowing comes from `include_router` order, which moving a block cannot fix; and
        // the moved block would land above `r2 = APIRouter()`.
        let src = "from fastapi import APIRouter, FastAPI\n\napp = FastAPI()\n\n\n@app.get(\"/items/{item_id}\")\ndef get_item(item_id: str):\n    return item_id\n\n\nr2 = APIRouter()\n\n\n@r2.get(\"/items/featured\")\ndef featured():\n    return 1\n\n\napp.include_router(r2)\n";
        let state = real_state(&[("main.py", src)]).await;
        let actions = actions_at(&state, "main.py", src, "def featured(", 0);
        assert!(move_title(&actions).is_none(), "{:?}", titles(&actions));
    }

    #[tokio::test]
    async fn move_route_requires_names_used_by_the_block_bound_at_the_target() {
        let below = "from fastapi import Depends, FastAPI\n\napp = FastAPI()\n\n\n@app.get(\"/items/{item_id}\")\ndef get_item(item_id: str):\n    return item_id\n\n\ndef verify():\n    return True\n\n\n@app.get(\"/items/featured\", dependencies=[Depends(verify)])\ndef featured(ok: bool = Depends(verify)):\n    return 1\n";
        let state = real_state(&[("main.py", below)]).await;
        let actions = actions_at(&state, "main.py", below, "def featured(", 0);
        assert!(move_title(&actions).is_none(), "{:?}", titles(&actions));

        let above = "from fastapi import Depends, FastAPI\n\napp = FastAPI()\n\n\ndef verify():\n    return True\n\n\n@app.get(\"/items/{item_id}\")\ndef get_item(item_id: str):\n    return item_id\n\n\n@app.get(\"/items/featured\", dependencies=[Depends(verify)])\ndef featured(ok: bool = Depends(verify)):\n    return 1\n";
        let state = real_state(&[("main.py", above)]).await;
        let actions = actions_at(&state, "main.py", above, "def featured(", 0);
        let action = move_title(&actions).expect("offered when `verify` precedes the target");
        apply_action(action, &puri("main.py"), above);
    }

    // ── extract router ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn extract_router_picks_an_unbound_name_and_keeps_the_include() {
        let main = "from fastapi import FastAPI\nfrom app.users import router\n\napp = FastAPI()\n\n\n@app.get(\"/items/a\")\ndef a():\n    return 1\n\n\n@app.get(\"/items/b\")\ndef b():\n    return 2\n\n\napp.include_router(router)\n";
        let users = "from fastapi import APIRouter\n\nrouter = APIRouter(prefix=\"/users\")\n";
        let state = real_state(&[("app/main.py", main), ("app/users.py", users)]).await;
        let actions = actions_at(&state, "app/main.py", main, "def a(", 0);
        let action = action_titled(&actions, "Extract router").expect("extract");
        let out = apply_action(action, &puri("app/main.py"), main);
        assert!(
            out.contains("items_router = APIRouter(prefix=\"/items\")\n\n\n@items_router.get(\"/a\")\ndef a()"),
            "{out}"
        );
        assert!(out.contains("@items_router.get(\"/b\")"), "{out}");
        assert!(out.contains("app.include_router(router)\n"), "{out}");
        assert!(out.ends_with("app.include_router(items_router)\n"), "{out}");

        // Every taken name is skipped.
        let taken = main.replace("app = FastAPI()", "app = FastAPI()\nitems_router = None");
        let state = real_state(&[("app/main.py", &taken), ("app/users.py", users)]).await;
        let actions = actions_at(&state, "app/main.py", &taken, "def a(", 0);
        let action = action_titled(&actions, "Extract router").expect("extract");
        let out = apply_action(action, &puri("app/main.py"), &taken);
        assert!(
            out.contains("items_router2 = APIRouter(prefix=\"/items\")"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn extract_router_declares_the_router_above_stacked_decorators() {
        let src = format!(
            "{APP_HEAD}def cache(f):\n    return f\n\n\n@app.get(\"/items/a\")\n@cache\ndef a():\n    return 1\n\n\n@app.get(\"/items/b\")\ndef b():\n    return 2\n"
        );
        let state = real_state(&[("main.py", &src)]).await;
        let actions = actions_at(&state, "main.py", &src, "def a(", 0);
        let action = action_titled(&actions, "Extract router").expect("extract");
        let out = apply_action(action, &puri("main.py"), &src);
        assert!(
            out.contains("items_router = APIRouter(prefix=\"/items\")\n\n\n@items_router.get(\"/a\")\n@cache\ndef a()"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn extract_router_includes_before_main_guard_and_trailing_run() {
        for tail in [
            "if __name__ == \"__main__\":\n    uvicorn.run(app)\n",
            "uvicorn.run(app)\n",
        ] {
            let src = format!(
                "import uvicorn\n{APP_HEAD}@app.get(\"/items/a\")\ndef a():\n    return 1\n\n\n@app.get(\"/items/b\")\ndef b():\n    return 2\n\n\n{tail}"
            );
            let state = real_state(&[("main.py", &src)]).await;
            let actions = actions_at(&state, "main.py", &src, "def a(", 0);
            let action = action_titled(&actions, "Extract router").expect("extract");
            let out = apply_action(action, &puri("main.py"), &src);
            let inc = out
                .find("app.include_router(items_router)")
                .expect("include");
            let run = out.find("uvicorn.run(app)").expect("run");
            assert!(inc < run, "{out}");
            assert!(out.trim_end().ends_with("uvicorn.run(app)"), "{out}");
        }
    }

    #[tokio::test]
    async fn extract_router_adds_apirouter_import_when_only_imported_in_a_function() {
        let src = "from fastapi import FastAPI\n\napp = FastAPI()\n\n\ndef later():\n    from fastapi import APIRouter\n    return APIRouter()\n\n\n@app.get(\"/items/a\")\ndef a():\n    return 1\n\n\n@app.get(\"/items/b\")\ndef b():\n    return 2\n";
        let state = real_state(&[("main.py", src)]).await;
        let actions = actions_at(&state, "main.py", src, "def a(", 0);
        let action = action_titled(&actions, "Extract router").expect("extract");
        let out = apply_action(action, &puri("main.py"), src);
        assert!(out.starts_with("from fastapi import APIRouter\n"), "{out}");
    }

    #[tokio::test]
    async fn add_parameter_not_offered_for_stacked_routes_with_different_params() {
        let src = "from fastapi import FastAPI\n\napp = FastAPI()\n\n\n@app.get(\"/a/{x}\")\n@app.get(\"/b/{y}\")\ndef f():\n    return 1\n";
        let state = real_state(&[("main.py", src)]).await;
        for needle in ["{x}", "{y}"] {
            let actions = actions_at(&state, "main.py", src, needle, 1);
            assert!(
                !titles(&actions)
                    .iter()
                    .any(|t| t.starts_with("Add parameter")),
                "{:?}",
                titles(&actions)
            );
        }
        assert!(crate::fixes::collect_fixes(&state).is_empty());
    }

    #[tokio::test]
    async fn extract_router_not_offered_when_the_object_has_a_route_outside_the_group() {
        let src = format!(
            "{APP_HEAD}@app.get(\"/items/a\")\ndef a():\n    return 1\n\n\n@app.get(\"/items/b\")\ndef b():\n    return 2\n\n\n@app.get(\"/{{name}}\")\ndef c(name: str):\n    return name\n"
        );
        let state = real_state(&[("main.py", &src)]).await;
        let actions = actions_at(&state, "main.py", &src, "def a(", 0);
        assert!(action_titled(&actions, "Extract router").is_none());
    }

    // ── extract to named dependency (workspace) ──────────────────────────────

    #[tokio::test]
    async fn workspace_extract_rewrites_only_files_resolving_to_the_same_definitions() {
        let imports = |models: &str, deps: &str| {
            format!(
                "from typing import Annotated\nfrom fastapi import APIRouter, Depends\nfrom {models} import User\nfrom {deps} import get_db\n\nrouter = APIRouter()\n\n\n@router.get(\"/x\")\ndef x(db: Annotated[User, Depends(get_db)]):\n    return db\n"
            )
        };
        let main = imports("app.models", "app.deps");
        let same = imports("app.models", "app.deps");
        let other = imports("app.admin.models", "app.admin.deps");
        let state = real_state(&[
            ("app/main.py", &main),
            ("app/same.py", &same),
            ("app/admin/views.py", &other),
            ("app/deps.py", "def get_db():\n    yield 1\n"),
            ("app/admin/deps.py", "def get_db():\n    yield 2\n"),
        ])
        .await;
        let actions = actions_at(&state, "app/main.py", &main, "Annotated[User", 0);
        let action = action_titled(&actions, "(workspace)").expect("workspace variant");
        let Some(WorkspaceEdit {
            document_changes: Some(tower_lsp_server::ls_types::DocumentChanges::Edits(docs)),
            ..
        }) = &action.edit
        else {
            panic!("expected edits");
        };
        let mut touched: Vec<&str> = docs.iter().map(|d| d.text_document.uri.as_str()).collect();
        touched.sort();
        assert_eq!(
            touched,
            [
                "file:///project/app/deps.py",
                "file:///project/app/main.py",
                "file:///project/app/same.py"
            ],
            "the admin file resolves `User`/`get_db` elsewhere and must stay untouched"
        );
    }

    // ── model import / create dependency ─────────────────────────────────────

    #[tokio::test]
    async fn import_model_not_offered_for_self_imports_or_qualified_names() {
        let own = format!(
            "{APP_HEAD}from pydantic import BaseModel\n\n\nclass Order(BaseModel):\n    id: int\n\n\n@app.get(\"/o\", response_model=Order)\ndef o():\n    return {{}}\n"
        );
        let state = real_state(&[("main.py", &own)]).await;
        let actions = actions_at(&state, "main.py", &own, "Order)", 0);
        assert!(
            action_titled(&actions, "Import").is_none(),
            "{:?}",
            titles(&actions)
        );

        let schemas =
            "from pydantic import BaseModel\n\n\nclass Book(BaseModel):\n    title: str\n";
        let bare =
            format!("{APP_HEAD}@app.get(\"/b\", response_model=Book)\ndef b():\n    return {{}}\n");
        let state = real_state(&[("app/main.py", &bare), ("app/schemas.py", schemas)]).await;
        let actions = actions_at(&state, "app/main.py", &bare, "Book)", 0);
        assert!(
            action_titled(&actions, "Import `Book` from `app.schemas`").is_some(),
            "control: bare name is importable, {:?}",
            titles(&actions)
        );

        let qualified = format!(
            "from app import schemas\n{APP_HEAD}@app.get(\"/b\", response_model=schemas.Book)\ndef b():\n    return {{}}\n"
        );
        let state = real_state(&[("app/main.py", &qualified), ("app/schemas.py", schemas)]).await;
        let actions = actions_at(&state, "app/main.py", &qualified, "schemas.Book", 8);
        assert!(
            action_titled(&actions, "Import").is_none(),
            "{:?}",
            titles(&actions)
        );
    }

    #[test]
    fn create_dependency_not_offered_for_builtins_or_function_locals() {
        let builtin =
            "from fastapi import Depends\n\n\n@app.get(\"/b\")\ndef b(c=Depends(dict)): ...\n";
        let (uri, state, cursor) = dep_state(builtin, "dict", false);
        assert!(action_titled(&run(&state, &uri, cursor), "Create dependency").is_none());

        let local = "from fastapi import Depends\n\n\ndef make(auth_dep):\n    @app.get(\"/x\")\n    def x(u=Depends(auth_dep)): ...\n    return x\n";
        let (uri, state, cursor) = dep_state(local, "auth_dep", false);
        assert!(action_titled(&run(&state, &uri, cursor), "Create dependency").is_none());
    }

    // ── env quick fixes ──────────────────────────────────────────────────────

    async fn env_state(src: &str, env_files: &[(&str, &str)]) -> Arc<WorkspaceState> {
        let state = real_state(&[("main.py", src)]).await;
        for (name, content) in env_files {
            let uri = puri(name);
            state
                .env_file_entries
                .insert(uri.clone(), crate::parsing::dotenv::parse(content, &uri));
        }
        crate::linking::relink(&state).await;
        state
    }

    const ENV_SRC: &str = "import os\n\nDB = os.environ[\"DB_URL\"]\n";

    #[tokio::test]
    async fn env_fixes_need_a_diagnostic_and_create_a_missing_env_file() {
        // No env file at all: no diagnostic, so no fix.
        let state = env_state(ENV_SRC, &[]).await;
        state
            .can_create_files
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let actions = actions_at(&state, "main.py", ENV_SRC, "DB_URL", 1);
        assert!(action_titled(&actions, "to .env").is_none());

        // Env files exist but `.env` does not: the fix creates it first, when allowed.
        let state = env_state(ENV_SRC, &[(".env.example", "OTHER=1\n")]).await;
        let actions = actions_at(&state, "main.py", ENV_SRC, "DB_URL", 1);
        assert!(
            action_titled(&actions, "Add 'DB_URL' to .env").is_none(),
            "creating files is not supported by the client"
        );
        state
            .can_create_files
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let actions = actions_at(&state, "main.py", ENV_SRC, "DB_URL", 1);
        let action = action_titled(&actions, "Add 'DB_URL' to .env").expect("add key");
        let Some(WorkspaceEdit {
            document_changes: Some(tower_lsp_server::ls_types::DocumentChanges::Operations(ops)),
            ..
        }) = &action.edit
        else {
            panic!("expected resource operations");
        };
        assert!(matches!(
            &ops[0],
            tower_lsp_server::ls_types::DocumentChangeOperation::Op(
                tower_lsp_server::ls_types::ResourceOp::Create(c)
            ) if c.uri.as_str() == "file:///project/.env"
        ));
        assert!(matches!(
            &ops[1],
            tower_lsp_server::ls_types::DocumentChangeOperation::Edit(d)
                if d.text_document.uri.as_str() == "file:///project/.env"
        ));

        // An existing `.env` is edited in place.
        let state = env_state(ENV_SRC, &[(".env", "OTHER=1\n")]).await;
        let actions = actions_at(&state, "main.py", ENV_SRC, "DB_URL", 1);
        let action = action_titled(&actions, "Add 'DB_URL' to .env").expect("add key");
        assert!(matches!(
            &action.edit,
            Some(WorkspaceEdit {
                document_changes: Some(tower_lsp_server::ls_types::DocumentChanges::Edits(_)),
                ..
            })
        ));
    }
}
