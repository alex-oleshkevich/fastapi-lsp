use tree_sitter::{Node, Tree};

use super::MAX_AST_DEPTH;
use crate::state::{AnnotatedParam, FileFacts, PlainTypedParam, range_from_node};

fn node_text<'a>(src: &'a [u8], node: Node<'_>) -> &'a str {
    std::str::from_utf8(&src[node.byte_range()]).unwrap_or("")
}

pub fn extract(src: &[u8], tree: &Tree, facts: &mut FileFacts, enc: crate::offset::Encoding) {
    let aliases = annotated_aliases(src, tree.root_node());
    walk(src, tree.root_node(), facts, enc, false, &aliases, 0);
}

/// `nested`: true when inside a function or class body — module-level alias extraction is skipped.
fn walk(
    src: &[u8],
    node: Node<'_>,
    facts: &mut FileFacts,
    enc: crate::offset::Encoding,
    nested: bool,
    aliases: &[String],
    depth: usize,
) {
    if depth > MAX_AST_DEPTH {
        return;
    }
    match node.kind() {
        "function_definition" => {
            let func_name = node
                .child_by_field_name("name")
                .map(|n| node_text(src, n).to_owned())
                .unwrap_or_default();
            if let Some(params) = node.child_by_field_name("parameters") {
                extract_params(src, params, &func_name, facts, enc, aliases);
            }
            // Recurse into nested body — functions defined inside functions still have params.
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                walk(src, child, facts, enc, true, aliases, depth + 1);
            }
            return;
        }
        "class_definition" => {
            // Class bodies may contain method definitions; recurse but mark as nested
            // so class-level assignments are not captured as module dep-type aliases.
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                walk(src, child, facts, enc, true, aliases, depth + 1);
            }
            return;
        }
        "assignment" if !nested => {
            if let Some((alias, dep_fn)) = try_extract_dep_type_alias(src, node) {
                let range = range_from_node(node, src, enc);
                facts.dep_type_alias_ranges.insert(alias.clone(), range);
                facts.dep_type_aliases.insert(alias, dep_fn);
            }
        }
        _ => {}
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        walk(src, child, facts, enc, nested, aliases, depth + 1);
    }
}

fn extract_params(
    src: &[u8],
    params_node: Node<'_>,
    func_name: &str,
    facts: &mut FileFacts,
    enc: crate::offset::Encoding,
    aliases: &[String],
) {
    let mut cursor = params_node.walk();
    for param in params_node.children(&mut cursor) {
        match param.kind() {
            "typed_default_parameter" => {
                let Some(name_node) = param.child_by_field_name("name") else {
                    continue;
                };
                let Some(type_node) = param.child_by_field_name("type") else {
                    continue;
                };
                let Some(value_node) = param.child_by_field_name("value") else {
                    continue;
                };
                if !is_depends_call(src, value_node) {
                    continue;
                }
                facts.annotated_params.push(AnnotatedParam {
                    containing_func: func_name.to_owned(),
                    param_name: node_text(src, name_node).to_owned(),
                    is_annotated: false,
                    annotation_range: range_from_node(type_node, src, enc),
                    default_range: Some(range_from_node(value_node, src, enc)),
                    type_text: node_text(src, type_node).to_owned(),
                    depends_text: node_text(src, value_node).to_owned(),
                    has_extra_args: false,
                });
            }
            "default_parameter" => {
                // Untyped `user=Depends(verify_owner)`: no annotation to convert.
                let (Some(name_node), Some(value_node)) = (
                    param.child_by_field_name("name"),
                    param.child_by_field_name("value"),
                ) else {
                    continue;
                };
                if !is_depends_call(src, value_node) {
                    continue;
                }
                facts.annotated_params.push(AnnotatedParam {
                    containing_func: func_name.to_owned(),
                    param_name: node_text(src, name_node).to_owned(),
                    is_annotated: false,
                    annotation_range: range_from_node(name_node, src, enc),
                    default_range: Some(range_from_node(value_node, src, enc)),
                    type_text: String::new(),
                    depends_text: node_text(src, value_node).to_owned(),
                    has_extra_args: false,
                });
            }
            "typed_parameter" => {
                let Some(name_node) = first_identifier(param) else {
                    continue;
                };
                // child_by_field_name("type") returns a "type" wrapper node; the actual
                // generic_type is one level inside it.
                let Some(type_wrapper) = param.child_by_field_name("type") else {
                    continue;
                };
                let mut c = type_wrapper.walk();
                let type_children: Vec<Node> = type_wrapper.children(&mut c).collect();
                if let Some((type_text, depends_text, has_extra_args)) =
                    extract_annotated_type(src, type_wrapper, aliases)
                {
                    facts.annotated_params.push(AnnotatedParam {
                        containing_func: func_name.to_owned(),
                        param_name: node_text(src, name_node).to_owned(),
                        is_annotated: true,
                        annotation_range: range_from_node(type_wrapper, src, enc),
                        default_range: None,
                        type_text,
                        depends_text,
                        has_extra_args,
                    });
                } else if let Some(ident_node) =
                    type_children.iter().find(|n| n.kind() == "identifier")
                {
                    let type_name = node_text(src, *ident_node);
                    // Skip Python built-in types — they will never appear in dep_type_aliases.
                    if !matches!(
                        type_name,
                        "int"
                            | "str"
                            | "bool"
                            | "float"
                            | "bytes"
                            | "list"
                            | "dict"
                            | "set"
                            | "tuple"
                            | "None"
                            | "type"
                    ) {
                        facts.plain_typed_params.push(PlainTypedParam {
                            containing_func: func_name.to_owned(),
                            param_name: node_text(src, name_node).to_owned(),
                            type_name: type_name.to_owned(),
                            annotation_range: range_from_node(*ident_node, src, enc),
                        });
                    }
                }
            }
            _ => {}
        }
    }
}

fn first_identifier(node: Node<'_>) -> Option<Node<'_>> {
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .find(|c| c.kind() == "identifier")
}

/// `Depends(...)` and `Security(...)` (a `Depends` subclass) declare dependencies identically.
fn is_depends_call(src: &[u8], node: Node<'_>) -> bool {
    if node.kind() != "call" {
        return false;
    }
    let Some(func) = node.child_by_field_name("function") else {
        return false;
    };
    let name = match func.kind() {
        "identifier" => node_text(src, func),
        "attribute" => func
            .child_by_field_name("attribute")
            .map(|a| node_text(src, a))
            .unwrap_or(""),
        _ => return false,
    };
    matches!(name, "Depends" | "Security")
}

/// `Annotated` as written in this file: the bare name, any `from typing import Annotated as X`
/// alias, or a dotted `typing.Annotated` / `typing_extensions.Annotated` / `te.Annotated`.
fn is_annotated_head(src: &[u8], head: Node<'_>, aliases: &[String]) -> bool {
    match head.kind() {
        "identifier" => {
            let t = node_text(src, head);
            t == "Annotated" || aliases.iter().any(|a| a == t)
        }
        "attribute" => head
            .child_by_field_name("attribute")
            .is_some_and(|a| node_text(src, a) == "Annotated"),
        _ => false,
    }
}

/// Strip single-child `type` wrappers (annotation position wraps every argument in one).
fn unwrap_type(mut node: Node<'_>) -> Node<'_> {
    while node.kind() == "type" && node.named_child_count() == 1 {
        match node.named_child(0) {
            Some(inner) => node = inner,
            None => break,
        }
    }
    node
}

/// Split `X[a, b, ...]` (`generic_type` in annotation position, `subscript` for dotted heads)
/// into its head and argument nodes, in source order.
fn split_subscript(node: Node<'_>) -> Option<(Node<'_>, Vec<Node<'_>>)> {
    match node.kind() {
        "generic_type" => {
            let mut cursor = node.walk();
            let children: Vec<Node> = node.children(&mut cursor).collect();
            let head = *children.first()?;
            let params = children.get(1).filter(|p| p.kind() == "type_parameter")?;
            let mut c = params.walk();
            let args = params.named_children(&mut c).collect();
            Some((head, args))
        }
        "subscript" => {
            let head = node.child_by_field_name("value")?;
            let mut cursor = node.walk();
            let args = node
                .children_by_field_name("subscript", &mut cursor)
                .collect();
            Some((head, args))
        }
        _ => None,
    }
}

struct Flat<'t> {
    base: Node<'t>,
    /// Metadata in `typing` order: inner `Annotated` metadata first, then outer, each left to right.
    meta: Vec<Node<'t>>,
}

/// Flatten `Annotated[T, m1, m2]`, and `Annotated[Annotated[T, m1], m2]` into `T` + `[m1, m2]`.
fn flatten_annotated<'t>(src: &[u8], node: Node<'t>, aliases: &[String]) -> Option<Flat<'t>> {
    let (head, args) = split_subscript(unwrap_type(node))?;
    if !is_annotated_head(src, head, aliases) || args.len() < 2 {
        return None;
    }
    let first = unwrap_type(args[0]);
    let mut flat = flatten_annotated(src, first, aliases).unwrap_or(Flat {
        base: first,
        meta: Vec::new(),
    });
    flat.meta.extend(args[1..].iter().map(|m| unwrap_type(*m)));
    Some(flat)
}

/// For an annotation that is `Annotated[T, ..., Depends(fn), ...]`, extract
/// `(type_text, depends_text, has_extra_args)`. The first `Depends`/`Security` marker in
/// flattened source order wins; `has_extra_args` is true when any other marker exists.
/// String annotations (`"Annotated[...]"`) are parsed and analysed the same way.
fn extract_annotated_type(
    src: &[u8],
    node: Node<'_>,
    aliases: &[String],
) -> Option<(String, String, bool)> {
    let node = unwrap_type(node);
    if node.kind() == "string" {
        return extract_from_string(src, node, aliases);
    }
    let flat = flatten_annotated(src, node, aliases)?;
    let depends = flat.meta.iter().find(|m| is_depends_call(src, **m))?;
    Some((
        node_text(src, flat.base).to_owned(),
        node_text(src, *depends).to_owned(),
        flat.meta.len() > 1,
    ))
}

fn extract_from_string(
    src: &[u8],
    node: Node<'_>,
    aliases: &[String],
) -> Option<(String, String, bool)> {
    let raw = node_text(src, node);
    let body = raw.trim_start_matches(|c: char| c.is_ascii_alphabetic());
    let inner = body
        .strip_prefix("\"\"\"")
        .and_then(|b| b.strip_suffix("\"\"\""))
        .or_else(|| body.strip_prefix('"').and_then(|b| b.strip_suffix('"')))
        .or_else(|| body.strip_prefix('\'').and_then(|b| b.strip_suffix('\'')))?
        .trim();
    let tree = crate::parsing::parse_file(inner.as_bytes());
    let stmt = tree.root_node().named_child(0)?;
    let expr = if stmt.kind() == "expression_statement" {
        stmt.named_child(0)?
    } else {
        stmt
    };
    extract_annotated_type(inner.as_bytes(), expr, aliases)
}

/// Local names bound to `Annotated` via `from x import Annotated as Name`.
fn annotated_aliases(src: &[u8], root: Node<'_>) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        if n.kind() == "aliased_import"
            && let (Some(name), Some(alias)) = (
                n.child_by_field_name("name"),
                n.child_by_field_name("alias"),
            )
            && node_text(src, name).rsplit('.').next() == Some("Annotated")
        {
            out.push(node_text(src, alias).to_owned());
        }
        let mut c = n.walk();
        stack.extend(n.children(&mut c));
    }
    out
}

/// For a module-level `X = Annotated[T, Depends(fn)]` assignment, extract `("X", "fn")`.
/// RHS must be a `subscript` whose value is `Annotated` (or `X.Annotated`), and the
/// subscript args must contain a `Depends(fn)` call anywhere in the subtree.
fn try_extract_dep_type_alias(src: &[u8], node: Node<'_>) -> Option<(String, String)> {
    if node.kind() != "assignment" {
        return None;
    }
    let lhs = node.child_by_field_name("left")?;
    if lhs.kind() != "identifier" {
        return None;
    }
    let alias_name = node_text(src, lhs).to_owned();

    let rhs = node.child_by_field_name("right")?;
    if rhs.kind() != "subscript" {
        return None;
    }
    let value = rhs.child_by_field_name("value")?;
    let is_annotated = match value.kind() {
        "identifier" => node_text(src, value) == "Annotated",
        "attribute" => value
            .child_by_field_name("attribute")
            .map(|a| node_text(src, a) == "Annotated")
            .unwrap_or(false),
        _ => false,
    };
    if !is_annotated {
        return None;
    }

    let dep_fn = find_depends_arg_in_subtree(src, rhs, 0)?;
    Some((alias_name, dep_fn))
}

/// Walk all descendants of `node` looking for a `Depends(fn)` call.
/// Returns the first positional argument text when found.
fn find_depends_arg_in_subtree(src: &[u8], node: Node<'_>, depth: usize) -> Option<String> {
    if is_depends_call(src, node) {
        return extract_depends_first_arg(src, node);
    }
    if depth >= MAX_AST_DEPTH {
        return None;
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if let Some(found) = find_depends_arg_in_subtree(src, child, depth + 1) {
            return Some(found);
        }
    }
    None
}

/// Extract the first positional argument from a `Depends(fn)` call node.
fn extract_depends_first_arg(src: &[u8], depends_call: Node<'_>) -> Option<String> {
    let args = depends_call.child_by_field_name("arguments")?;
    let mut cursor = args.walk();
    for child in args.children(&mut cursor) {
        match child.kind() {
            "identifier" | "attribute" => return Some(node_text(src, child).to_owned()),
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parsing::parse_file;
    use tower_lsp_server::ls_types::Uri;

    fn extract_from(src: &str) -> FileFacts {
        let uri: Uri = "file:///a.py".parse().unwrap();
        let mut facts = FileFacts::new(uri);
        let tree = parse_file(src.as_bytes());
        extract(
            src.as_bytes(),
            &tree,
            &mut facts,
            crate::offset::Encoding::Utf8,
        );
        facts
    }

    #[test]
    fn detects_inline_depends_param() {
        let facts = extract_from("def get_book(db: Session = Depends(get_db)): pass\n");
        assert_eq!(facts.annotated_params.len(), 1);
        let p = &facts.annotated_params[0];
        assert_eq!(p.param_name, "db");
        assert_eq!(p.containing_func, "get_book");
        assert!(!p.is_annotated);
        assert_eq!(p.type_text, "Session");
        assert_eq!(p.depends_text, "Depends(get_db)");
        assert!(p.default_range.is_some());
    }

    #[test]
    fn detects_annotated_depends_param() {
        let facts = extract_from("def get_book(db: Annotated[Session, Depends(get_db)]): pass\n");
        assert_eq!(facts.annotated_params.len(), 1);
        let p = &facts.annotated_params[0];
        assert_eq!(p.param_name, "db");
        assert_eq!(p.containing_func, "get_book");
        assert!(p.is_annotated);
        assert_eq!(p.type_text, "Session");
        assert_eq!(p.depends_text, "Depends(get_db)");
        assert!(p.default_range.is_none());
    }

    #[test]
    fn ignores_non_depends_default() {
        let facts = extract_from("def get_book(db: Session = None): pass\n");
        assert!(facts.annotated_params.is_empty());
    }

    #[test]
    fn ignores_plain_param() {
        let facts = extract_from("def get_book(book_id: int): pass\n");
        assert!(facts.annotated_params.is_empty());
    }

    #[test]
    fn collects_multiple_params() {
        let facts = extract_from(
            "def handler(db: Session = Depends(get_db), auth: Auth = Depends(get_auth)): pass\n",
        );
        assert_eq!(facts.annotated_params.len(), 2);
    }

    #[test]
    fn handles_annotated_with_extra_args() {
        // Annotated with more than 2 args — only first two matter, second must be Depends
        let facts = extract_from("def f(x: Annotated[int, Depends(fn), Field()]): pass\n");
        // Second subscript arg is Depends(fn) — should still be detected
        assert_eq!(facts.annotated_params.len(), 1);
    }

    #[test]
    fn ignores_annotated_without_depends_second_arg() {
        let facts = extract_from("def f(x: Annotated[int, Query()]): pass\n");
        assert!(facts.annotated_params.is_empty());
    }

    #[test]
    fn module_level_annotated_alias_captured_in_dep_type_aliases() {
        let facts = extract_from("CurrentProject = Annotated[Project, Depends(fetch_project)]\n");
        assert_eq!(
            facts
                .dep_type_aliases
                .get("CurrentProject")
                .map(|s| s.as_str()),
            Some("fetch_project"),
            "module-level Annotated alias must be captured in dep_type_aliases"
        );
    }

    #[test]
    fn typing_qualified_annotated_alias_captured() {
        let facts = extract_from(
            "CurrentProject = typing.Annotated[Project, fastapi.Depends(fetch_project)]\n",
        );
        assert_eq!(
            facts
                .dep_type_aliases
                .get("CurrentProject")
                .map(|s| s.as_str()),
            Some("fetch_project"),
        );
    }

    #[test]
    fn local_assignment_inside_function_not_captured_as_alias() {
        let facts = extract_from("def handler():\n    X = Annotated[T, Depends(fn)]\n    pass\n");
        assert!(
            facts.dep_type_aliases.is_empty(),
            "assignments inside function bodies must not populate dep_type_aliases"
        );
    }

    #[test]
    fn class_level_assignment_not_captured_as_alias() {
        let facts = extract_from("class Deps:\n    X = Annotated[T, Depends(fn)]\n");
        assert!(
            facts.dep_type_aliases.is_empty(),
            "class-level assignments must not populate dep_type_aliases"
        );
    }

    #[test]
    fn builtin_typed_param_not_captured_as_plain_typed() {
        let facts = extract_from("def f(book_id: int, name: str): pass\n");
        assert!(
            facts.plain_typed_params.is_empty(),
            "built-in typed params must not be captured in plain_typed_params"
        );
    }

    #[test]
    fn plain_typed_param_captured_when_type_is_identifier() {
        // `project: CurrentProject` — plain identifier type, not Annotated[...]
        let facts = extract_from("def view(project: CurrentProject, guard: Guard): pass\n");
        assert!(
            facts.annotated_params.is_empty(),
            "plain identifier type must not produce annotated_param"
        );
        assert!(
            facts
                .plain_typed_params
                .iter()
                .any(|p| p.param_name == "project" && p.type_name == "CurrentProject"),
            "plain_typed_params must include project:CurrentProject"
        );
    }

    #[test]
    fn untyped_default_depends_param_recorded() {
        let facts = extract_from("def view(user=Depends(verify_owner)): pass\n");
        assert_eq!(facts.annotated_params.len(), 1);
        let p = &facts.annotated_params[0];
        assert_eq!(p.param_name, "user");
        assert_eq!(p.containing_func, "view");
        assert!(!p.is_annotated);
        assert_eq!(p.depends_text, "Depends(verify_owner)");
    }

    #[test]
    fn untyped_default_non_depends_ignored() {
        let facts = extract_from("def view(user=None, n=Query(1)): pass\n");
        assert!(facts.annotated_params.is_empty());
    }

    #[test]
    fn security_default_treated_like_depends() {
        let facts = extract_from("def view(user: User = Security(get_user, scopes=['a'])): pass\n");
        assert_eq!(facts.annotated_params.len(), 1);
        assert_eq!(facts.annotated_params[0].type_text, "User");
    }

    #[test]
    fn security_inside_annotated_detected() {
        let facts = extract_from("def view(user: Annotated[User, Security(get_user)]): pass\n");
        assert_eq!(facts.annotated_params.len(), 1);
        assert!(facts.annotated_params[0].is_annotated);
    }

    #[test]
    fn security_annotated_alias_captured() {
        let facts = extract_from("Me = Annotated[User, Security(get_user)]\n");
        assert_eq!(
            facts.dep_type_aliases.get("Me").map(|s| s.as_str()),
            Some("get_user")
        );
    }

    fn one(src: &str) -> (String, String, bool) {
        let facts = extract_from(src);
        assert_eq!(facts.annotated_params.len(), 1, "{src}");
        let p = &facts.annotated_params[0];
        (
            p.type_text.clone(),
            p.depends_text.clone(),
            p.has_extra_args,
        )
    }

    #[test]
    fn depends_found_after_other_markers_in_source_order() {
        let (t, d, extra) =
            one("def f(x: Annotated[int, Path(gt=0), Query(), Depends(x)]): pass\n");
        assert_eq!((t.as_str(), d.as_str(), extra), ("int", "Depends(x)", true));
    }

    #[test]
    fn first_depends_wins_among_several() {
        let (_, d, extra) =
            one("def f(x: Annotated[int, Depends(a), Query(), Depends(b)]): pass\n");
        assert_eq!(d, "Depends(a)");
        assert!(extra);
    }

    #[test]
    fn three_markers_depends_last_is_extra_only_when_others_exist() {
        let (_, _, extra) = one("def f(x: Annotated[int, Depends(a)]): pass\n");
        assert!(!extra);
        let (_, d, extra) = one("def f(x: Annotated[int, Query(), Header(), Depends(c)]): pass\n");
        assert_eq!(d, "Depends(c)");
        assert!(extra);
    }

    #[test]
    fn nested_annotated_flattens_inner_first() {
        let (t, d, extra) = one("def f(x: Annotated[Annotated[int, Query()], Depends(b)]): pass\n");
        assert_eq!((t.as_str(), d.as_str(), extra), ("int", "Depends(b)", true));
        // Inner Depends precedes outer Depends.
        let (t, d, _) =
            one("def f(x: Annotated[Annotated[int, Depends(inner)], Depends(outer)]): pass\n");
        assert_eq!((t.as_str(), d.as_str()), ("int", "Depends(inner)"));
    }

    #[test]
    fn nested_annotated_without_depends_ignored() {
        let facts = extract_from("def f(x: Annotated[Annotated[int, Query()], Path()]): pass\n");
        assert!(facts.annotated_params.is_empty());
    }

    #[test]
    fn typing_extensions_and_aliased_annotated() {
        let (t, d, _) =
            one("def f(x: typing_extensions.Annotated[int, Query(), Depends(a)]): pass\n");
        assert_eq!((t.as_str(), d.as_str()), ("int", "Depends(a)"));
        let (t, d, _) = one("def f(x: te.Annotated[int, Depends(a)]): pass\n");
        assert_eq!((t.as_str(), d.as_str()), ("int", "Depends(a)"));
        let (t, d, extra) = one(
            "from typing_extensions import Annotated as Ann\ndef f(x: Ann[int, Query(), Depends(a)]): pass\n",
        );
        assert_eq!((t.as_str(), d.as_str(), extra), ("int", "Depends(a)", true));
    }

    #[test]
    fn unrelated_alias_name_not_treated_as_annotated() {
        let facts = extract_from("def f(x: Ann[int, Depends(a)]): pass\n");
        assert!(facts.annotated_params.is_empty());
    }

    #[test]
    fn string_annotation_is_analysed() {
        let (t, d, extra) = one("def f(x: \"Annotated[int, Query(), Depends(a)]\"): pass\n");
        assert_eq!((t.as_str(), d.as_str(), extra), ("int", "Depends(a)", true));
        let (t, d, _) = one("def f(x: 'Annotated[Annotated[int, Query()], Depends(a)]'): pass\n");
        assert_eq!((t.as_str(), d.as_str()), ("int", "Depends(a)"));
    }

    #[test]
    fn optional_union_inside_annotated_keeps_union_as_type() {
        let (t, d, _) = one("def f(x: Annotated[int | None, Query(), Depends(a)]): pass\n");
        assert_eq!((t.as_str(), d.as_str()), ("int | None", "Depends(a)"));
        let (t, _, _) = one("def f(x: Annotated[Optional[int], Depends(a)]): pass\n");
        assert_eq!(t, "Optional[int]");
    }

    #[test]
    fn annotated_wrapped_in_optional_is_not_a_dependency() {
        // FastAPI does not unwrap `Optional[Annotated[...]]`, so neither do we.
        let facts = extract_from("def f(x: Optional[Annotated[int, Depends(a)]]): pass\n");
        assert!(facts.annotated_params.is_empty());
        let facts = extract_from("def f(x: Annotated[int, Depends(a)] | None): pass\n");
        assert!(facts.annotated_params.is_empty());
    }
}
