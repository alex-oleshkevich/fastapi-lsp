use tree_sitter::{Node, Tree};

use crate::state::{DerivedClassFact, FileFacts, ModelFact, range_from_node};

const PYDANTIC_BASE_NAMES: &[&str] = &[
    "BaseModel",
    "BaseSettings",
    "SQLModel",
    "RootModel",
    "TypedDict",
];

pub fn extract(src: &[u8], tree: &Tree, facts: &mut FileFacts, enc: crate::offset::Encoding) {
    let root = tree.root_node();
    extract_imports(src, root, facts);
    extract_module_level_names(src, root, facts);
    extract_models(src, root, facts, enc);
    extract_response_type_sites(src, root, facts, enc);
}

/// Names that can never be user response models: builtins, typing helpers, responses.
fn is_non_model_type(name: &str) -> bool {
    const NON_MODEL: &[&str] = &[
        "None",
        "object",
        "str",
        "int",
        "float",
        "bool",
        "bytes",
        "bytearray",
        "complex",
        "list",
        "dict",
        "set",
        "frozenset",
        "tuple",
        "type",
        "Any",
        "Optional",
        "List",
        "Dict",
        "Set",
        "FrozenSet",
        "Tuple",
        "Union",
        "Type",
        "ClassVar",
        "Final",
        "Literal",
        "Annotated",
        "Generator",
        "AsyncGenerator",
        "Iterator",
        "AsyncIterator",
        "Iterable",
        "AsyncIterable",
        "Sequence",
        "Mapping",
        "MutableMapping",
        "MutableSequence",
        "Callable",
        "Awaitable",
        "Coroutine",
        "Self",
        "NoReturn",
        "Never",
        "Response",
        "UploadFile",
    ];
    NON_MODEL.contains(&name) || name.ends_with("Response")
}

/// Module-level classes that are certainly not plain models to check: they have bases or
/// decorators (Enum, NamedTuple, TypedDict, dataclass, pydantic models...).
fn special_local_classes(src: &[u8], root: Node<'_>) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    let mut c = root.walk();
    for child in root.children(&mut c) {
        let (class, decorated) = match child.kind() {
            "class_definition" => (child, false),
            "decorated_definition" => match child.child_by_field_name("definition") {
                Some(d) if d.kind() == "class_definition" => (d, true),
                _ => continue,
            },
            _ => continue,
        };
        if (decorated || class.child_by_field_name("superclasses").is_some())
            && let Some(name) = class.child_by_field_name("name")
        {
            out.insert(node_text(src, name).to_owned());
        }
    }
    out
}

fn collect_type_names(
    src: &[u8],
    node: Node<'_>,
    enc: crate::offset::Encoding,
    skip: &std::collections::HashSet<String>,
    out: &mut Vec<crate::state::ResponseTypeName>,
    depth: usize,
) {
    use crate::state::ResponseTypeName;
    if depth > crate::parsing::MAX_AST_DEPTH {
        return;
    }
    match node.kind() {
        "identifier" | "attribute" => {
            let text = node_text(src, node);
            let (qualifier, name) = match text.rsplit_once('.') {
                Some((q, n)) => (Some(q.to_owned()), n),
                None => (None, text),
            };
            if name.is_empty() || is_non_model_type(name) || skip.contains(name) {
                return;
            }
            out.push(ResponseTypeName {
                name: name.to_owned(),
                qualifier,
                range: range_from_node(node, src, enc),
            });
        }
        "subscript" => {
            let Some(value) = node.child_by_field_name("value") else {
                return;
            };
            let head = node_text(src, value);
            let head = head.rsplit('.').next().unwrap_or(head);
            if head == "Literal" {
                return;
            }
            collect_type_names(src, value, enc, skip, out, depth + 1);
            let mut c = node.walk();
            let args: Vec<Node<'_>> = node.children_by_field_name("subscript", &mut c).collect();
            // `Annotated[T, meta...]`: only the first argument is a type.
            let take = if head == "Annotated" { 1 } else { args.len() };
            for arg in args.into_iter().take(take) {
                collect_type_names(src, arg, enc, skip, out, depth + 1);
            }
        }
        "binary_operator" => {
            for side in ["left", "right"] {
                if let Some(n) = node.child_by_field_name(side) {
                    collect_type_names(src, n, enc, skip, out, depth + 1);
                }
            }
        }
        "generic_type" => {
            // `Name[args]` in a type position: an identifier plus a `type_parameter`.
            let mut c = node.walk();
            let kids: Vec<Node<'_>> = node.named_children(&mut c).collect();
            let head = kids
                .first()
                .map(|h| node_text(src, *h))
                .unwrap_or("")
                .rsplit('.')
                .next()
                .unwrap_or("");
            if head == "Literal" {
                return;
            }
            for (i, kid) in kids.iter().enumerate() {
                if i > 0 && head == "Annotated" && kid.kind() == "type_parameter" {
                    let mut pc = kid.walk();
                    if let Some(first) = kid.named_children(&mut pc).next() {
                        collect_type_names(src, first, enc, skip, out, depth + 1);
                    }
                } else {
                    collect_type_names(src, *kid, enc, skip, out, depth + 1);
                }
            }
        }
        "type" | "list" | "tuple" | "parenthesized_expression" | "expression_list" => {
            let mut c = node.walk();
            for child in node.named_children(&mut c) {
                collect_type_names(src, child, enc, skip, out, depth + 1);
            }
        }
        "union_type" | "type_parameter" => {
            let mut c = node.walk();
            for child in node.named_children(&mut c) {
                collect_type_names(src, child, enc, skip, out, depth + 1);
            }
        }
        _ => {}
    }
}

/// One site per decorated function with a `response_model=` kwarg or `-> T`: the model
/// names it refers to. The kwarg wins over the annotation; `response_model=None` disables
/// the response model (and with it any check of the annotation).
fn extract_response_type_sites(
    src: &[u8],
    root: Node<'_>,
    facts: &mut FileFacts,
    enc: crate::offset::Encoding,
) {
    let skip = special_local_classes(src, root);
    let mut sites = Vec::new();
    crate::parsing::walk_preorder(root, |node| {
        if node.kind() != "decorated_definition" {
            return true;
        }
        let Some(def) = node.child_by_field_name("definition") else {
            return true;
        };
        if def.kind() != "function_definition" {
            return true;
        }
        let mut kwarg_names = Vec::new();
        let mut has_kwarg = false;
        let mut c = node.walk();
        for dec in node.children(&mut c).filter(|d| d.kind() == "decorator") {
            let Some(call) = dec.child(1).filter(|e| e.kind() == "call") else {
                continue;
            };
            let Some(args) = call.child_by_field_name("arguments") else {
                continue;
            };
            let mut ac = args.walk();
            for arg in args.named_children(&mut ac) {
                if arg.kind() != "keyword_argument"
                    || arg
                        .child_by_field_name("name")
                        .is_none_or(|n| node_text(src, n) != "response_model")
                {
                    continue;
                }
                has_kwarg = true;
                let Some(val) = arg.child_by_field_name("value") else {
                    continue;
                };
                if val.kind() == "string" {
                    let text = crate::parsing::unquote(node_text(src, val));
                    let (qualifier, name) = match text.rsplit_once('.') {
                        Some((q, n)) => (Some(q.to_owned()), n.to_owned()),
                        None => (None, text.clone()),
                    };
                    let ident = !name.is_empty()
                        && name.chars().all(|ch| ch.is_alphanumeric() || ch == '_');
                    if ident && !is_non_model_type(&name) && !skip.contains(&name) {
                        kwarg_names.push(crate::state::ResponseTypeName {
                            name,
                            qualifier,
                            range: range_from_node(val, src, enc),
                        });
                    }
                } else {
                    collect_type_names(src, val, enc, &skip, &mut kwarg_names, 0);
                }
            }
        }
        let names = if has_kwarg {
            kwarg_names
        } else {
            let mut names = Vec::new();
            if let Some(ret) = def.child_by_field_name("return_type") {
                collect_type_names(src, ret, enc, &skip, &mut names, 0);
            }
            names
        };
        sites.push(crate::state::ResponseTypeSite {
            handler_range: range_from_node(def, src, enc),
            names,
        });
        true
    });
    facts.response_type_sites = sites;
}

fn node_text<'a>(src: &'a [u8], node: Node<'_>) -> &'a str {
    std::str::from_utf8(&src[node.byte_range()]).unwrap_or("")
}

fn first_identifier_in_dotted<'a>(src: &'a [u8], node: Node<'_>) -> Option<&'a str> {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "identifier" {
            let t = std::str::from_utf8(&src[child.byte_range()]).unwrap_or("");
            if !t.is_empty() {
                return Some(t);
            }
        }
    }
    None
}

fn last_identifier_in_dotted<'a>(src: &'a [u8], node: Node<'_>) -> Option<&'a str> {
    let mut last = None;
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "identifier" {
            let t = std::str::from_utf8(&src[child.byte_range()]).unwrap_or("");
            if !t.is_empty() {
                last = Some(t);
            }
        }
    }
    last
}

/// Collect simple identifier names bound at module level via assignment or `def`/`class`.
/// These are valid response_model candidates even if they're not pydantic classes.
/// Example: `ProjectSerializer = schemas.A | schemas.B` → adds "ProjectSerializer".
fn extract_module_level_names(src: &[u8], root: Node<'_>, facts: &mut FileFacts) {
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        match child.kind() {
            "expression_statement" => {
                if let Some(inner) = child.child(0)
                    && inner.kind() == "assignment"
                    && let Some(left) = inner.child_by_field_name("left")
                    && left.kind() == "identifier"
                {
                    let name = node_text(src, left);
                    if !name.is_empty() && !name.starts_with('_') {
                        facts.imported_names.push(name.to_owned());
                    }
                }
            }
            "assignment" => {
                if let Some(left) = child.child_by_field_name("left")
                    && left.kind() == "identifier"
                {
                    let name = node_text(src, left);
                    if !name.is_empty() && !name.starts_with('_') {
                        facts.imported_names.push(name.to_owned());
                    }
                }
            }
            "function_definition" | "decorated_definition" => {
                // `def foo():` or `@decorator\ndef foo():`
                let def_node = if child.kind() == "decorated_definition" {
                    child.child_by_field_name("definition").unwrap_or(child)
                } else {
                    child
                };
                if let Some(name_node) = def_node.child_by_field_name("name") {
                    let name = node_text(src, name_node);
                    if !name.is_empty() {
                        facts.imported_names.push(name.to_owned());
                    }
                }
            }
            _ => {}
        }
    }
}

/// Where one import statement records its bindings: the module-level fields of
/// [`FileFacts`], or the table of the function/class body it appears in.
struct ImportSink<'a> {
    names: &'a mut Vec<String>,
    from: &'a mut std::collections::HashMap<String, String>,
    aliases: &'a mut std::collections::HashMap<String, String>,
}

/// Collect names brought into scope by `import` and `from ... import` statements. Module
/// level (including inside `if`/`try`/`with` blocks) fills `imported_names`, `imported_from`
/// and `import_alias_originals`; imports nested in function/class bodies (lazy imports) go
/// to `scoped_imports` under the enclosing scope name, so two functions importing the same
/// name from different modules never collide and a lazy import never makes a name look
/// available at module level.
fn extract_imports(src: &[u8], root: Node<'_>, facts: &mut FileFacts) {
    let mut frames: Vec<(bool, Option<String>)> = Vec::new();
    walk_imports(src, root, facts, &mut frames, 0);
}

fn walk_imports(
    src: &[u8],
    node: Node<'_>,
    facts: &mut FileFacts,
    frames: &mut Vec<(bool, Option<String>)>,
    depth: usize,
) {
    if depth > crate::parsing::MAX_AST_DEPTH {
        return;
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "import_statement" | "import_from_statement" => {
                let view: Vec<(bool, Option<&str>)> =
                    frames.iter().map(|(c, n)| (*c, n.as_deref())).collect();
                let scope = crate::state::scope_of(&view);
                let from_stmt = child.kind() == "import_from_statement";
                let sink = match scope {
                    None => ImportSink {
                        names: &mut facts.imported_names,
                        from: &mut facts.imported_from,
                        aliases: &mut facts.import_alias_originals,
                    },
                    Some(scope) => {
                        let entry = facts.scoped_imports.entry(scope).or_default();
                        ImportSink {
                            names: &mut entry.names,
                            from: &mut entry.from,
                            aliases: &mut entry.aliases,
                        }
                    }
                };
                if from_stmt {
                    record_from_import(src, child, sink);
                } else {
                    record_import(src, child, sink);
                }
            }
            "function_definition" | "class_definition" => {
                let name = child
                    .child_by_field_name("name")
                    .map(|n| node_text(src, n).to_owned());
                frames.push((child.kind() == "class_definition", name));
                if child.kind() == "function_definition"
                    && let Some(params) = child.child_by_field_name("parameters")
                {
                    let view: Vec<(bool, Option<&str>)> =
                        frames.iter().map(|(c, n)| (*c, n.as_deref())).collect();
                    if let Some(scope) = crate::state::scope_of(&view) {
                        let names = collect_param_names(src, params);
                        facts.scope_params.entry(scope).or_default().extend(names);
                    }
                }
                walk_imports(src, child, facts, frames, depth + 1);
                frames.pop();
            }
            _ => {
                if child.child_count() > 0 {
                    walk_imports(src, child, facts, frames, depth + 1);
                }
            }
        }
    }
}

/// Names bound by a function's parameter list (plain, typed, defaulted, `*args`, `**kw`).
fn collect_param_names(src: &[u8], params: Node<'_>) -> Vec<String> {
    let mut out = Vec::new();
    let mut c = params.walk();
    for p in params.named_children(&mut c) {
        let ident = match p.kind() {
            "identifier" => Some(p),
            "default_parameter" | "typed_default_parameter" => p.child_by_field_name("name"),
            "typed_parameter" | "list_splat_pattern" | "dictionary_splat_pattern" => {
                let mut cc = p.walk();
                p.named_children(&mut cc).find(|n| n.kind() == "identifier")
            }
            _ => None,
        };
        if let Some(n) = ident {
            out.push(node_text(src, n).to_owned());
        }
    }
    out
}

/// `import foo, a.b.c, a.b.c as z`.
/// - `import a.b.c` binds `a`; the dotted path stays implicit (`a.b.c.router` is resolved
///   from the written path alone, nothing is recorded in `imported_from`).
/// - `import a.b.c as z` is a module alias: `z` → original `c` in package `a.b`, the same
///   shape as `from a.b import c as z`, so `z.router` resolves to module `a.b.c`.
fn record_import(src: &[u8], stmt: Node<'_>, sink: ImportSink<'_>) {
    let mut c = stmt.walk();
    for item in stmt.children(&mut c) {
        match item.kind() {
            "dotted_name" => {
                if let Some(first) = first_identifier_in_dotted(src, item) {
                    sink.names.push(first.to_owned());
                }
            }
            "identifier" => {
                let text = node_text(src, item);
                if !text.is_empty() {
                    sink.names.push(text.to_owned());
                }
            }
            "aliased_import" => {
                let Some(alias) = item.child_by_field_name("alias") else {
                    continue;
                };
                let alias_text = node_text(src, alias);
                if alias_text.is_empty() {
                    continue;
                }
                sink.names.push(alias_text.to_owned());
                let Some(name_node) = item.child_by_field_name("name") else {
                    continue;
                };
                let full = node_text(src, name_node);
                let (package, original) = match full.rsplit_once('.') {
                    Some((p, o)) => (Some(p), o),
                    None => (None, full),
                };
                if let Some(p) = package {
                    sink.from.insert(alias_text.to_owned(), p.to_owned());
                }
                if !original.is_empty() && original != alias_text {
                    sink.aliases
                        .insert(alias_text.to_owned(), original.to_owned());
                }
            }
            _ => {}
        }
    }
}

/// `from foo import bar, baz as b, (multi, line as l)` / `from . import x` / `from .. import *`.
/// Tree-sitter structure: "from" <dotted_name/relative_import> "import" <names…>
fn record_from_import(src: &[u8], stmt: Node<'_>, sink: ImportSink<'_>) {
    let mut c = stmt.walk();
    let mut module_path: Option<String> = None;
    let mut past_import_kw = false;
    for item in stmt.children(&mut c) {
        if item.kind() == "import" {
            past_import_kw = true;
            continue;
        }
        if !past_import_kw {
            if item.kind() == "dotted_name" || item.kind() == "relative_import" {
                module_path = Some(node_text(src, item).to_owned());
            }
            continue;
        }
        match item.kind() {
            "dotted_name" => {
                // `from foo import Book` or `from foo import bar.Baz`: rightmost identifier.
                if let Some(last) = last_identifier_in_dotted(src, item) {
                    sink.names.push(last.to_owned());
                    if let Some(mp) = &module_path {
                        sink.from.insert(last.to_owned(), mp.clone());
                    }
                }
            }
            "aliased_import" => {
                // `from foo import Book as B` → alias is "B", original is "Book"
                let Some(alias) = item.child_by_field_name("alias") else {
                    continue;
                };
                let alias_text = node_text(src, alias);
                if alias_text.is_empty() {
                    continue;
                }
                sink.names.push(alias_text.to_owned());
                if let Some(mp) = &module_path {
                    sink.from.insert(alias_text.to_owned(), mp.clone());
                }
                if let Some(name_node) = item.child_by_field_name("name") {
                    let original = node_text(src, name_node);
                    if !original.is_empty() && original != alias_text {
                        sink.aliases
                            .insert(alias_text.to_owned(), original.to_owned());
                    }
                }
            }
            "wildcard_import" => {
                sink.names.push("*".to_owned());
            }
            _ => {}
        }
    }
}

/// Extract class definitions from the module top level. Classes directly inheriting a known
/// pydantic base become `ModelFact`s; every other class with bases is recorded as a
/// `DerivedClassFact` so the linker can resolve transitive inheritance across files.
fn extract_models(src: &[u8], root: Node<'_>, facts: &mut FileFacts, enc: crate::offset::Encoding) {
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        if child.kind() == "class_definition" {
            try_extract_class(src, child, facts, enc);
        }
    }
}

fn try_extract_class(
    src: &[u8],
    node: Node<'_>,
    facts: &mut FileFacts,
    enc: crate::offset::Encoding,
) {
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let class_name = node_text(src, name_node);
    if class_name.is_empty() {
        return;
    }
    let Some(bases_node) = node.child_by_field_name("superclasses") else {
        return;
    };
    let bases = base_names(src, bases_node);
    if bases.is_empty() {
        return;
    }

    // `from pydantic import BaseModel as BM` → `BM` still names a known base.
    let resolve = |b: &str| -> String {
        facts
            .import_alias_originals
            .get(b)
            .map_or_else(|| b.to_owned(), |o| o.clone())
    };
    let is_model = bases
        .iter()
        .any(|b| PYDANTIC_BASE_NAMES.contains(&resolve(b).as_str()));
    let range = range_from_node(node, src, enc);
    if is_model {
        let is_settings = bases.iter().any(|b| resolve(b) == "BaseSettings");
        facts.models.push(ModelFact {
            name: class_name.to_owned(),
            range,
            is_settings,
        });
    } else {
        facts.derived_classes.push(DerivedClassFact {
            name: class_name.to_owned(),
            range,
            bases,
        });
    }
}

/// Simple names of a class's bases: `Base` → `Base`, `pkg.Base` → `Base`, `Base[T]` → `Base`.
/// Keyword arguments (`metaclass=…`) and other expressions are skipped.
fn base_names(src: &[u8], bases: Node<'_>) -> Vec<String> {
    let mut out = Vec::new();
    let mut cursor = bases.walk();
    for base in bases.children(&mut cursor) {
        let mut node = base;
        if node.kind() == "subscript"
            && let Some(value) = node.child_by_field_name("value")
        {
            node = value;
        }
        let name_node = match node.kind() {
            "identifier" => Some(node),
            "attribute" => node.child_by_field_name("attribute"),
            _ => None,
        };
        if let Some(n) = name_node {
            let text = node_text(src, n);
            if !text.is_empty() {
                out.push(text.to_owned());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parsing::parse_file;

    fn extract_from(src: &str) -> FileFacts {
        use tower_lsp_server::ls_types::Uri;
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
    fn detects_basemodel_subclass() {
        let facts = extract_from("class Book(BaseModel): pass\n");
        assert_eq!(facts.models.len(), 1);
        assert_eq!(facts.models[0].name, "Book");
        assert!(!facts.models[0].is_settings);
    }

    #[test]
    fn detects_qualified_base() {
        let facts = extract_from("class Book(pydantic.BaseModel): pass\n");
        assert_eq!(facts.models.len(), 1);
        assert_eq!(facts.models[0].name, "Book");
    }

    #[test]
    fn detects_settings_subclass() {
        let facts = extract_from("class AppSettings(BaseSettings): pass\n");
        assert_eq!(facts.models.len(), 1);
        assert!(facts.models[0].is_settings);
    }

    #[test]
    fn ignores_plain_class() {
        let facts = extract_from("class MyClass: pass\n");
        assert!(facts.models.is_empty());
    }

    #[test]
    fn ignores_non_pydantic_base() {
        let facts = extract_from("class MyView(View): pass\n");
        assert!(facts.models.is_empty());
    }

    fn from_of<'a>(facts: &'a FileFacts, name: &str) -> Option<&'a str> {
        facts.imported_from.get(name).map(String::as_str)
    }

    #[test]
    fn lazy_imports_are_recorded_per_scope_not_at_module_level() {
        let facts = extract_from(
            "def create_app():\n    from pkg.api import router\n    import a.b as z\n\
             class K:\n    def m(self):\n        from .sub import r2 as rr\n",
        );
        assert!(facts.imported_from.is_empty());
        for lazy in ["router", "z", "rr"] {
            assert!(!facts.imported_names.iter().any(|n| n == lazy), "{lazy}");
        }
        let f = &facts.scoped_imports["create_app"];
        assert_eq!(f.from.get("router").map(String::as_str), Some("pkg.api"));
        assert_eq!(f.from.get("z").map(String::as_str), Some("a"));
        assert_eq!(f.aliases.get("z").map(String::as_str), Some("b"));
        let m = &facts.scoped_imports["K.m"];
        assert_eq!(m.from.get("rr").map(String::as_str), Some(".sub"));
        assert_eq!(m.aliases.get("rr").map(String::as_str), Some("r2"));
    }

    #[test]
    fn same_name_imported_in_two_functions_stays_apart() {
        let facts = extract_from(
            "def a():\n    from x.users import router\ndef b():\n    from x.items import router\n",
        );
        assert_eq!(facts.scoped_imports["a"].from["router"], "x.users");
        assert_eq!(facts.scoped_imports["b"].from["router"], "x.items");
    }

    #[test]
    fn type_checking_and_try_except_imports_are_recorded() {
        let facts = extract_from(
            "if TYPE_CHECKING:\n    from x import a\ntry:\n    from y import b\nexcept ImportError:\n    from z import b\n",
        );
        assert_eq!(from_of(&facts, "a"), Some("x"));
        assert!(from_of(&facts, "b").is_some());
    }

    #[test]
    fn module_level_binding_is_not_touched_by_nested_one() {
        let facts = extract_from("def f():\n    from lazy import router\nfrom top import router\n");
        assert_eq!(from_of(&facts, "router"), Some("top"));
        assert_eq!(facts.scoped_imports["f"].from["router"], "lazy");
    }

    #[test]
    fn dotted_import_alias_maps_to_module_alias_shape() {
        let facts = extract_from("import a.b.c as z\nimport q as w\n");
        assert_eq!(from_of(&facts, "z"), Some("a.b"));
        assert_eq!(
            facts.import_alias_originals.get("z").map(String::as_str),
            Some("c")
        );
        assert_eq!(from_of(&facts, "w"), None);
        assert_eq!(
            facts.import_alias_originals.get("w").map(String::as_str),
            Some("q")
        );
    }

    #[test]
    fn plain_dotted_import_binds_first_segment_only() {
        let facts = extract_from("import a.b.c\n");
        assert!(facts.imported_names.contains(&"a".to_owned()));
        assert!(facts.imported_from.is_empty());
    }

    #[test]
    fn relative_and_parenthesized_from_imports() {
        let facts = extract_from(
            "from .. import x as y\nfrom . import w\nfrom pkg import (\n    a as b,\n    c,\n)\n",
        );
        assert_eq!(from_of(&facts, "y"), Some(".."));
        assert_eq!(
            facts.import_alias_originals.get("y").map(String::as_str),
            Some("x")
        );
        assert_eq!(from_of(&facts, "w"), Some("."));
        assert_eq!(from_of(&facts, "b"), Some("pkg"));
        assert_eq!(
            facts.import_alias_originals.get("b").map(String::as_str),
            Some("a")
        );
        assert_eq!(from_of(&facts, "c"), Some("pkg"));
    }

    #[test]
    fn collects_from_imports() {
        let facts =
            extract_from("from app.models import Book, Author\nfrom typing import Optional\n");
        assert!(facts.imported_names.contains(&"Book".to_owned()));
        assert!(facts.imported_names.contains(&"Author".to_owned()));
        assert!(facts.imported_names.contains(&"Optional".to_owned()));
        // Module path segments must NOT appear as imported names
        assert!(!facts.imported_names.contains(&"app".to_owned()));
        assert!(!facts.imported_names.contains(&"models".to_owned()));
        assert!(!facts.imported_names.contains(&"typing".to_owned()));
    }

    #[test]
    fn collects_aliased_imports() {
        let facts = extract_from("from app.models import Book as BookModel\n");
        assert!(facts.imported_names.contains(&"BookModel".to_owned()));
        assert!(!facts.imported_names.contains(&"Book".to_owned()));
    }

    #[test]
    fn aliased_import_tracks_original_name() {
        // `from X import router as projects_router` → alias_originals["projects_router"] = "router"
        let facts =
            extract_from("from app.features.projects.router import router as projects_router\n");
        assert_eq!(
            facts
                .import_alias_originals
                .get("projects_router")
                .map(|s| s.as_str()),
            Some("router"),
            "alias original must be tracked; got {:?}",
            facts.import_alias_originals,
        );
    }

    #[test]
    fn non_aliased_import_not_in_alias_originals() {
        let facts = extract_from("from app.models import Book\n");
        assert!(
            facts.import_alias_originals.is_empty(),
            "non-aliased imports should not appear in alias_originals",
        );
    }

    #[test]
    fn wildcard_import_leaves_sentinel() {
        let facts = extract_from("from app.models import *\n");
        assert!(facts.imported_names.contains(&"*".to_owned()));
    }

    #[test]
    fn multiple_models_extracted() {
        let src = "class Book(BaseModel): pass\nclass Author(BaseModel): pass\n";
        let facts = extract_from(src);
        let names: Vec<_> = facts.models.iter().map(|m| m.name.as_str()).collect();
        assert!(names.contains(&"Book"));
        assert!(names.contains(&"Author"));
    }

    #[test]
    fn module_level_type_alias_suppresses_response_model_diag() {
        // `ProjectSerializer = A | B` at module level: the name must appear
        // in imported_names so model/unknown-response-model is silenced.
        let facts = extract_from("from schemas import A, B\nProjectSerializer = A | B\n");
        assert!(
            facts
                .imported_names
                .contains(&"ProjectSerializer".to_owned()),
            "module-level assignment target must be in imported_names; got {:?}",
            facts.imported_names,
        );
    }

    #[test]
    fn private_module_level_name_not_collected() {
        let facts = extract_from("_internal = 42\n");
        assert!(
            !facts.imported_names.contains(&"_internal".to_owned()),
            "underscore-prefixed names should be excluded",
        );
    }

    #[test]
    fn derived_class_recorded_with_simple_base_names() {
        let facts = extract_from(
            "class A(BaseModel): pass\nclass B(pkg.A, Generic[T], metaclass=M): pass\nclass C(A[int]): pass\nclass D: pass\n",
        );
        assert_eq!(facts.models.len(), 1);
        let b = &facts.derived_classes[0];
        assert_eq!(b.name, "B");
        assert_eq!(b.bases, ["A", "Generic"]);
        assert_eq!(facts.derived_classes[1].bases, ["A"]);
        assert_eq!(facts.derived_classes.len(), 2);
    }

    #[test]
    fn aliased_known_base_is_direct_model() {
        let facts = extract_from("from pydantic import BaseModel as BM\nclass A(BM): pass\n");
        assert_eq!(facts.models.len(), 1);
        assert!(facts.derived_classes.is_empty());
    }
}
