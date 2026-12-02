/// Extract Depends() call sites, dependency function definitions, and
/// dependency_overrides assignments. Covers REQ-DI-01, REQ-DI-05.
use tree_sitter::{Node, Tree};

use super::MAX_AST_DEPTH;
use crate::state::{DepDef, DepRef, FileFacts, NodeId, OverrideSite, range_from_node};

pub fn extract(src: &[u8], tree: &Tree, facts: &mut FileFacts, enc: crate::offset::Encoding) {
    let root = tree.root_node();
    walk(src, root, None, facts, enc, 0);
}

fn node_text<'a>(src: &'a [u8], node: Node<'_>) -> &'a str {
    node.utf8_text(src).unwrap_or("")
}

fn walk(
    src: &[u8],
    node: Node<'_>,
    current_func: Option<(String, NodeId)>,
    facts: &mut FileFacts,
    enc: crate::offset::Encoding,
    depth: usize,
) {
    if depth > MAX_AST_DEPTH {
        return;
    }
    let child_func: Option<(String, NodeId)> = match node.kind() {
        // A `decorated_definition` wraps the inner `function_definition`; handle once here.
        "decorated_definition" => extract_func_def(src, node, facts, enc),
        "function_definition" => {
            // Skip when already handled as part of a decorated_definition.
            if node.parent().map(|p| p.kind()) != Some("decorated_definition") {
                extract_func_def(src, node, facts, enc)
            } else {
                current_func.clone()
            }
        }
        "call" => {
            if let Some(mut dep_ref) = extract_depends_call(src, node, enc) {
                if dep_ref.name.is_empty() {
                    dep_ref.name = bare_depends_type_name(src, node).unwrap_or_default();
                }
                dep_ref.containing_func = current_func.as_ref().map(|(name, _)| name.clone());
                dep_ref.caller_node_id = current_func.as_ref().map(|(_, id)| id.clone());
                facts.dep_refs.push(dep_ref);
            }
            facts
                .override_sites
                .extend(extract_override_update(src, node, enc));
            current_func.clone()
        }
        "class_definition" => {
            extract_class_def(src, node, facts, enc);
            current_func.clone()
        }
        "assignment" => {
            if let Some(site) = extract_override_subscript(src, node, enc) {
                facts.override_sites.push(site);
            }
            current_func.clone()
        }
        _ => current_func.clone(),
    };
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        walk(src, child, child_func.clone(), facts, enc, depth + 1);
    }
}

// ── Dependency function definitions ──────────────────────────────────────────

/// Extracts a function definition into facts and returns `Some((name, node_id))` for the walker.
fn extract_func_def(
    src: &[u8],
    node: Node<'_>,
    facts: &mut FileFacts,
    enc: crate::offset::Encoding,
) -> Option<(String, NodeId)> {
    let func_node = if node.kind() == "decorated_definition" {
        match node.child_by_field_name("definition") {
            Some(n) if n.kind() == "function_definition" => n,
            _ => return None,
        }
    } else {
        node
    };

    let name_node = func_node.child_by_field_name("name")?;
    let name = node_text(src, name_node).to_owned();
    let range = range_from_node(name_node, src, enc);
    let node_id = NodeId {
        uri: facts.uri.clone(),
        range,
    };
    let has_yield = body_has_yield(func_node);
    let (param_names, _) = extract_handler_params(src, func_node);

    facts.dep_defs.push(DepDef {
        is_class: false,
        name: name.clone(),
        node_id: node_id.clone(),
        has_yield,
        param_names,
    });
    Some((name, node_id))
}

/// Extract parameter names and splat-arg presence from a function_definition node.
/// Skips `self` and `cls`. Returns (names, has_splat).
fn extract_handler_params(src: &[u8], func_node: Node<'_>) -> (Vec<String>, bool) {
    let params_node = match func_node.child_by_field_name("parameters") {
        Some(p) => p,
        None => return (vec![], false),
    };

    let mut names = vec![];
    let mut has_splat = false;

    let mut cursor = params_node.walk();
    for child in params_node.children(&mut cursor) {
        if is_splat_param(child) {
            has_splat = true;
            continue;
        }
        match child.kind() {
            "identifier" => {
                let name = node_text(src, child);
                if name != "self" && name != "cls" {
                    names.push(name.to_owned());
                }
            }
            "typed_parameter" | "default_parameter" | "typed_default_parameter" => {
                if let Some(first) = child.child(0)
                    && first.kind() == "identifier"
                {
                    let name = node_text(src, first);
                    if name != "self" && name != "cls" {
                        names.push(name.to_owned());
                    }
                }
            }
            _ => {}
        }
    }

    (names, has_splat)
}

/// True for `*args` / `**kwargs` parameters, typed (`*args: Any`) or not.
pub(crate) fn is_splat_param(node: Node<'_>) -> bool {
    const SPLATS: [&str; 2] = ["list_splat_pattern", "dictionary_splat_pattern"];
    if SPLATS.contains(&node.kind()) {
        return true;
    }
    if node.kind() != "typed_parameter" {
        return false;
    }
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .any(|c| SPLATS.contains(&c.kind()))
}

/// Extract a class as a dependency definition whose parameters are those of `__init__`.
fn extract_class_def(
    src: &[u8],
    node: Node<'_>,
    facts: &mut FileFacts,
    enc: crate::offset::Encoding,
) {
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let param_names = find_init(src, node)
        .map(|init| extract_handler_params(src, init).0)
        .unwrap_or_default();
    facts.dep_defs.push(DepDef {
        is_class: true,
        name: node_text(src, name_node).to_owned(),
        node_id: NodeId {
            uri: facts.uri.clone(),
            range: range_from_node(name_node, src, enc),
        },
        has_yield: false,
        param_names,
    });
}

/// The `__init__` method defined directly in a class body.
fn find_init<'t>(src: &[u8], class_node: Node<'t>) -> Option<Node<'t>> {
    let body = class_node.child_by_field_name("body")?;
    let mut cursor = body.walk();
    for stmt in body.children(&mut cursor) {
        let func = if stmt.kind() == "decorated_definition" {
            match stmt.child_by_field_name("definition") {
                Some(d) => d,
                None => continue,
            }
        } else {
            stmt
        };
        if func.kind() == "function_definition"
            && func
                .child_by_field_name("name")
                .is_some_and(|n| node_text(src, n) == "__init__")
        {
            return Some(func);
        }
    }
    None
}

fn body_has_yield(func_node: Node<'_>) -> bool {
    match func_node.child_by_field_name("body") {
        Some(body) => node_contains_yield(body),
        None => false,
    }
}

fn node_contains_yield(node: Node<'_>) -> bool {
    let mut found = false;
    super::walk_preorder(node, |n| {
        if found {
            return false;
        }
        match n.kind() {
            "yield" | "yield_statement" => {
                found = true;
                false
            }
            // Stop at nested function scopes: a yield there doesn't make the
            // outer function a generator.
            "function_definition" | "decorated_definition" if n.id() != node.id() => false,
            _ => true,
        }
    });
    found
}

// ── Depends() call sites ──────────────────────────────────────────────────────

fn extract_depends_call(
    src: &[u8],
    node: Node<'_>,
    enc: crate::offset::Encoding,
) -> Option<DepRef> {
    let func = node.child_by_field_name("function")?;

    let func_name = match func.kind() {
        "identifier" => node_text(src, func),
        "attribute" => func
            .child_by_field_name("attribute")
            .map(|a| node_text(src, a))
            .unwrap_or(""),
        _ => return None,
    };
    if !matches!(func_name, "Depends" | "Security") {
        return None;
    }

    let args = node.child_by_field_name("arguments")?;
    let range = range_from_node(node, src, enc);

    let first_arg = first_positional_arg(args);
    let (name, is_called, callee_range) = match first_arg {
        None => (String::new(), false, None),
        Some(arg) => match arg.kind() {
            "identifier" => (node_text(src, arg).to_owned(), false, None),
            "attribute" => (dotted_name(src, arg), false, None),
            "call" => {
                let callable = arg
                    .child_by_field_name("function")
                    .map(|f| match f.kind() {
                        "identifier" => node_text(src, f).to_owned(),
                        "attribute" => dotted_name(src, f),
                        _ => String::new(),
                    })
                    .unwrap_or_default();
                (callable, true, Some(range_from_node(arg, src, enc)))
            }
            _ => (String::new(), false, None),
        },
    };

    Some(DepRef {
        name,
        range,
        is_called,
        callee_range,
        containing_func: None,
        caller_node_id: None,
    })
}

/// Name of the class a bare `Depends()` refers to: the parameter annotation
/// (`item: ItemLoader = Depends()`) or the first `Annotated` type argument
/// (`Annotated[ItemLoader, Depends()]`). `None` when the call has positional
/// arguments or the annotation is not a plain (dotted) name.
fn bare_depends_type_name(src: &[u8], call: Node<'_>) -> Option<String> {
    let args = call.child_by_field_name("arguments")?;
    let mut cursor = args.walk();
    if args
        .named_children(&mut cursor)
        .any(|a| !matches!(a.kind(), "keyword_argument" | "comment"))
    {
        return None;
    }
    let parent = call.parent()?;
    let annotation = match parent.kind() {
        "typed_default_parameter" => parent.child_by_field_name("type")?,
        "type" => {
            let params = parent.parent().filter(|p| p.kind() == "type_parameter")?;
            let generic = params.parent().filter(|g| g.kind() == "generic_type")?;
            if generic.child(0).map(|n| node_text(src, n)) != Some("Annotated") {
                return None;
            }
            let mut c = params.walk();
            let first = params.named_children(&mut c).find(|n| n.kind() == "type")?;
            if first.id() == parent.id() {
                return None;
            }
            first
        }
        _ => return None,
    };
    let inner = if annotation.kind() == "type" {
        annotation.child(0)?
    } else {
        annotation
    };
    match inner.kind() {
        "identifier" | "attribute" => Some(dotted_name(src, inner)),
        _ => None,
    }
}

fn first_positional_arg(args: Node<'_>) -> Option<Node<'_>> {
    let mut cursor = args.walk();
    for child in args.children(&mut cursor) {
        match child.kind() {
            "identifier" | "attribute" | "call" => return Some(child),
            "keyword_argument" => return None,
            _ => {}
        }
    }
    None
}

fn dotted_name(src: &[u8], node: Node<'_>) -> String {
    let mut parts = Vec::new();
    collect_dotted(src, node, &mut parts);
    parts.join(".")
}

/// Dotted parts of a `a.b.c` chain, iteratively (chains can be thousands of links long).
fn collect_dotted<'a>(src: &'a [u8], node: Node<'_>, parts: &mut Vec<&'a str>) {
    let mut attrs: Vec<&'a str> = vec![];
    let mut cur = node;
    loop {
        match cur.kind() {
            "identifier" => {
                parts.push(node_text(src, cur));
                break;
            }
            "attribute" => {
                if let Some(attr) = cur.child_by_field_name("attribute") {
                    attrs.push(node_text(src, attr));
                }
                match cur.child_by_field_name("object") {
                    Some(obj) => cur = obj,
                    None => break,
                }
            }
            _ => break,
        }
    }
    parts.extend(attrs.into_iter().rev());
}

// ── dependency_overrides ──────────────────────────────────────────────────────

fn extract_override_subscript(
    src: &[u8],
    node: Node<'_>,
    enc: crate::offset::Encoding,
) -> Option<OverrideSite> {
    // Match: <expr>.dependency_overrides[<key>] = <value>
    let lhs = node.child_by_field_name("left")?;
    if lhs.kind() != "subscript" {
        return None;
    }
    let obj = lhs.child_by_field_name("value")?;
    let attr_name = match obj.kind() {
        "attribute" => obj
            .child_by_field_name("attribute")
            .map(|a| node_text(src, a))
            .unwrap_or(""),
        _ => return None,
    };
    if attr_name != "dependency_overrides" {
        return None;
    }
    let key = lhs.child_by_field_name("subscript")?;
    let name = match key.kind() {
        "identifier" => node_text(src, key).to_owned(),
        "attribute" => dotted_name(src, key),
        _ => return None,
    };
    Some(OverrideSite {
        name,
        range: range_from_node(key, src, enc),
    })
}

fn extract_override_update(
    src: &[u8],
    call_node: Node<'_>,
    enc: crate::offset::Encoding,
) -> Vec<OverrideSite> {
    // Match: <expr>.dependency_overrides.update({<key>: <val>, ...})
    let func = match call_node.child_by_field_name("function") {
        Some(f) => f,
        None => return vec![],
    };
    if func.kind() != "attribute" {
        return vec![];
    }
    let update_attr = func
        .child_by_field_name("attribute")
        .map(|a| node_text(src, a))
        .unwrap_or("");
    if update_attr != "update" {
        return vec![];
    }
    let obj = match func.child_by_field_name("object") {
        Some(o) => o,
        None => return vec![],
    };
    let obj_attr = match obj.kind() {
        "attribute" => obj
            .child_by_field_name("attribute")
            .map(|a| node_text(src, a))
            .unwrap_or(""),
        _ => return vec![],
    };
    if obj_attr != "dependency_overrides" {
        return vec![];
    }

    let args = match call_node.child_by_field_name("arguments") {
        Some(a) => a,
        None => return vec![],
    };

    let mut sites = vec![];
    let mut cursor = args.walk();
    for arg in args.children(&mut cursor) {
        if arg.kind() == "dictionary" {
            let mut dc = arg.walk();
            for pair in arg.children(&mut dc) {
                if pair.kind() == "pair"
                    && let Some(key) = pair.child_by_field_name("key")
                {
                    let name = match key.kind() {
                        "identifier" => node_text(src, key).to_owned(),
                        "attribute" => dotted_name(src, key),
                        _ => continue,
                    };
                    sites.push(OverrideSite {
                        name,
                        range: range_from_node(key, src, enc),
                    });
                }
            }
        }
    }
    sites
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use tower_lsp_server::ls_types::Uri;

    fn parse(src: &[u8]) -> tree_sitter::Tree {
        crate::parsing::parse_file(src)
    }

    fn facts_for(src: &str) -> FileFacts {
        let bytes = src.as_bytes();
        let tree = parse(bytes);
        let uri: Uri = "file:///test.py".parse().unwrap();
        let mut facts = FileFacts::new(uri);
        extract(bytes, &tree, &mut facts, crate::offset::Encoding::Utf8);
        facts
    }

    #[test]
    fn depends_plain_name() {
        let facts = facts_for("def ep(db = Depends(get_db)): pass");
        assert_eq!(facts.dep_refs.len(), 1);
        assert_eq!(facts.dep_refs[0].name, "get_db");
        assert!(!facts.dep_refs[0].is_called);
    }

    #[test]
    fn depends_called_is_flagged() {
        let facts = facts_for("def ep(db = Depends(get_db())): pass");
        assert_eq!(facts.dep_refs.len(), 1);
        assert_eq!(facts.dep_refs[0].name, "get_db");
        assert!(facts.dep_refs[0].is_called);
    }

    #[test]
    fn depends_bare() {
        let facts = facts_for("def ep(db: Session = Depends()): pass");
        assert_eq!(facts.dep_refs.len(), 1);
        assert_eq!(facts.dep_refs[0].name, "Session");
        assert!(!facts.dep_refs[0].is_called);
    }

    #[test]
    fn depends_in_annotated() {
        let facts = facts_for("def ep(db: Annotated[Session, Depends(get_db)]): pass");
        assert_eq!(facts.dep_refs.len(), 1);
        assert_eq!(facts.dep_refs[0].name, "get_db");
    }

    #[test]
    fn depends_in_dependencies_list() {
        let facts = facts_for("router = APIRouter(dependencies=[Depends(auth)])");
        assert_eq!(facts.dep_refs.len(), 1);
        assert_eq!(facts.dep_refs[0].name, "auth");
    }

    #[test]
    fn depends_in_include_router() {
        let facts = facts_for("app.include_router(router, dependencies=[Depends(auth)])");
        assert_eq!(facts.dep_refs.len(), 1);
        assert_eq!(facts.dep_refs[0].name, "auth");
    }

    #[test]
    fn dep_def_records_functions() {
        let facts = facts_for("def get_db(): yield db\ndef helper(): pass");
        assert_eq!(facts.dep_defs.len(), 2);
        let names: Vec<&str> = facts.dep_defs.iter().map(|d| d.name.as_str()).collect();
        assert!(names.contains(&"get_db"));
        assert!(names.contains(&"helper"));
    }

    #[test]
    fn dep_def_has_yield_detected() {
        let facts = facts_for("def get_db():\n    yield db");
        assert_eq!(facts.dep_defs.len(), 1);
        assert!(facts.dep_defs[0].has_yield);
    }

    #[test]
    fn dep_def_no_yield() {
        let facts = facts_for("def helper():\n    return x");
        assert_eq!(facts.dep_defs.len(), 1);
        assert!(!facts.dep_defs[0].has_yield);
    }

    #[test]
    fn dep_def_nested_yield_does_not_propagate() {
        // yield inside an inner function must not mark the outer as has_yield
        let src = "def outer():\n    def inner():\n        yield 1\n    return inner()";
        let facts = facts_for(src);
        let outer = facts.dep_defs.iter().find(|d| d.name == "outer").unwrap();
        assert!(!outer.has_yield);
    }

    #[test]
    fn dep_def_decorated_not_double_counted() {
        let facts = facts_for("@router.get('/')\ndef ep(): pass");
        assert_eq!(facts.dep_defs.len(), 1);
        assert_eq!(facts.dep_defs[0].name, "ep");
    }

    #[test]
    fn override_site_subscript() {
        let facts = facts_for("app.dependency_overrides[get_db] = fake_db");
        assert_eq!(facts.override_sites.len(), 1);
        assert_eq!(facts.override_sites[0].name, "get_db");
    }

    #[test]
    fn override_site_update() {
        let facts = facts_for("app.dependency_overrides.update({get_db: fake_db})");
        assert_eq!(facts.override_sites.len(), 1);
        assert_eq!(facts.override_sites[0].name, "get_db");
    }

    #[test]
    fn depends_dotted_name() {
        let facts = facts_for("def ep(x = Depends(auth.get_user)): pass");
        assert_eq!(facts.dep_refs.len(), 1);
        assert_eq!(facts.dep_refs[0].name, "auth.get_user");
    }

    #[test]
    fn depends_containing_func_captured() {
        let facts = facts_for("def endpoint(db = Depends(get_db)): pass");
        assert_eq!(facts.dep_refs.len(), 1);
        assert_eq!(
            facts.dep_refs[0].containing_func.as_deref(),
            Some("endpoint")
        );
    }

    #[test]
    fn depends_module_scope_has_no_containing_func() {
        // Depends() at module scope (e.g. in a list) → containing_func is None
        let facts = facts_for("dependencies = [Depends(get_db)]");
        assert_eq!(facts.dep_refs.len(), 1);
        assert!(facts.dep_refs[0].containing_func.is_none());
    }

    #[test]
    fn depends_nested_function_uses_inner_name() {
        let src = "def outer(x = Depends(dep_a)):\n    def inner(y = Depends(dep_b)): pass";
        let facts = facts_for(src);
        let outer = facts.dep_refs.iter().find(|d| d.name == "dep_a").unwrap();
        let inner = facts.dep_refs.iter().find(|d| d.name == "dep_b").unwrap();
        assert_eq!(outer.containing_func.as_deref(), Some("outer"));
        assert_eq!(inner.containing_func.as_deref(), Some("inner"));
    }

    #[test]
    fn depends_called_stores_callee_range() {
        let facts = facts_for("def ep(db = Depends(get_db())): pass");
        assert_eq!(facts.dep_refs.len(), 1);
        let dr = &facts.dep_refs[0];
        assert!(dr.is_called);
        assert_eq!(dr.name, "get_db");
        // callee_range covers get_db() — must be set when is_called
        assert!(dr.callee_range.is_some());
        let cr = dr.callee_range.unwrap();
        // The range start is after "Depends(" — exact col depends on parsing; just verify it's nonzero
        assert!(cr.start.character > 0);
    }

    #[test]
    fn depends_not_called_has_no_callee_range() {
        let facts = facts_for("def ep(db = Depends(get_db)): pass");
        assert_eq!(facts.dep_refs.len(), 1);
        assert!(!facts.dep_refs[0].is_called);
        assert!(facts.dep_refs[0].callee_range.is_none());
    }

    #[test]
    fn security_treated_like_depends() {
        let facts = facts_for("def ep(u = Security(get_user, scopes=['a'])): pass");
        assert_eq!(facts.dep_refs.len(), 1);
        assert_eq!(facts.dep_refs[0].name, "get_user");
    }

    #[test]
    fn security_in_annotated() {
        let facts = facts_for("def ep(u: Annotated[User, Security(get_user)]): pass");
        assert_eq!(facts.dep_refs.len(), 1);
        assert_eq!(facts.dep_refs[0].name, "get_user");
    }

    #[test]
    fn bare_depends_default_named_after_annotation() {
        let facts = facts_for("def ep(item: ItemLoader = Depends()): pass");
        assert_eq!(facts.dep_refs.len(), 1);
        assert_eq!(facts.dep_refs[0].name, "ItemLoader");
        assert!(!facts.dep_refs[0].is_called);
    }

    #[test]
    fn bare_depends_in_annotated_named_after_first_type() {
        let facts = facts_for("def ep(item: Annotated[ItemLoader, Depends()]): pass");
        assert_eq!(facts.dep_refs.len(), 1);
        assert_eq!(facts.dep_refs[0].name, "ItemLoader");
    }

    #[test]
    fn bare_depends_without_resolvable_type_stays_unnamed() {
        let facts = facts_for("def ep(item = Depends()): pass");
        assert_eq!(facts.dep_refs[0].name, "");
    }

    #[test]
    fn class_dep_def_records_init_params() {
        let src = "class Loader:\n    def __init__(self, db, limit: int = 3):\n        pass\n";
        let facts = facts_for(src);
        let class = facts.dep_defs.iter().find(|d| d.name == "Loader").unwrap();
        assert!(class.is_class);
        assert_eq!(class.param_names, vec!["db", "limit"]);
        let init = facts
            .dep_defs
            .iter()
            .find(|d| d.name == "__init__")
            .unwrap();
        assert!(!init.is_class);
    }

    #[test]
    fn class_without_init_has_no_params() {
        let facts = facts_for("class Plain:\n    x = 1\n");
        let class = facts.dep_defs.iter().find(|d| d.name == "Plain").unwrap();
        assert!(class.is_class);
        assert!(class.param_names.is_empty());
    }

    #[test]
    fn function_dep_def_is_not_class() {
        let facts = facts_for("def get_db(): pass");
        assert!(!facts.dep_defs[0].is_class);
    }

    #[test]
    fn typed_splats_are_splat_params() {
        let src = "def f(a, *args: Any, **kwargs: Any): pass";
        let tree = parse(src.as_bytes());
        let func = tree.root_node().child(0).unwrap();
        let params = func.child_by_field_name("parameters").unwrap();
        let mut cursor = params.walk();
        let flags: Vec<bool> = params
            .named_children(&mut cursor)
            .map(is_splat_param)
            .collect();
        assert_eq!(flags, vec![false, true, true]);
    }

    #[test]
    fn typed_splat_does_not_leak_into_param_names() {
        let src = "def f(a, *args: Any, **kwargs: Any): pass";
        let tree = parse(src.as_bytes());
        let func = tree.root_node().child(0).unwrap();
        let (names, has_splat) = extract_handler_params(src.as_bytes(), func);
        assert_eq!(names, vec!["a"]);
        assert!(has_splat);
    }
}
