/// Extract env lookup sites, env file declarations, and BaseSettings class bindings.
/// Covers REQ-ENV-02, REQ-ENV-03, REQ-ENV-08.
use tree_sitter::{Node, Tree};

use tower_lsp_server::ls_types::Range;

use super::{unquote, walk_preorder};
use crate::state::{
    EnvFileDecl, EnvLoader, EnvLookupSite, FileFacts, LoaderKind, SettingsClassDecl, SettingsField,
    range_from_node,
};

pub fn extract(src: &[u8], tree: &Tree, facts: &mut FileFacts, enc: crate::offset::Encoding) {
    let root = tree.root_node();

    // First pass: collect binding names (config = Config(...), env = Env(), etc.)
    let bindings = collect_bindings(src, root);

    // Second pass: extract sites
    let before = facts.env_lookups.len();
    walk_preorder(root, |node| {
        match node.kind() {
            "class_definition" => extract_settings_class(src, node, facts, enc),
            "call" => extract_call_site(src, node, facts, &bindings, enc),
            "subscript" => extract_subscript_site(src, node, facts, &bindings, enc),
            _ => {}
        }
        true
    });

    // A key the same file writes (`os.environ["K"] = …`, `setdefault("K", …)`) is defined
    // there; reads of it are not undefined.
    let stored = stored_env_keys(src, root, &bindings);
    if !stored.is_empty() {
        let mut idx = 0usize;
        facts.env_lookups.retain(|site| {
            idx += 1;
            idx <= before || !stored.contains(&site.key)
        });
    }
}

// ── Binding discovery ─────────────────────────────────────────────────────────

#[derive(Default)]
struct Bindings {
    starlette_configs: Vec<String>, // names bound to starlette.config.Config(...)
    environs_envs: Vec<String>,     // names bound to environs.Env(...)
    dotenv_dicts: Vec<String>,      // names bound to dotenv_values(...)
    environ_names: Vec<String>,     // local names bound via `from os import environ [as x]`
}

fn collect_os_environ_import(src: &[u8], node: Node<'_>, b: &mut Bindings) {
    let module = node
        .child_by_field_name("module_name")
        .map(|n| node_text(src, n))
        .unwrap_or("");
    if module != "os" {
        return;
    }
    let mut c = node.walk();
    for child in node.children_by_field_name("name", &mut c) {
        match child.kind() {
            "dotted_name" if node_text(src, child) == "environ" => {
                b.environ_names.push("environ".to_owned());
            }
            "aliased_import" => {
                let name = child.child_by_field_name("name").map(|n| node_text(src, n));
                if name == Some("environ")
                    && let Some(alias) = child.child_by_field_name("alias")
                {
                    b.environ_names.push(node_text(src, alias).to_owned());
                }
            }
            _ => {}
        }
    }
}

fn collect_bindings(src: &[u8], root: Node<'_>) -> Bindings {
    let mut b = Bindings::default();
    walk_preorder(root, |node| collect_binding(src, node, &mut b));
    b
}

/// Record the binding `node` introduces; returns whether to descend into it.
fn collect_binding(src: &[u8], node: Node<'_>, b: &mut Bindings) -> bool {
    if node.kind() == "import_from_statement" {
        collect_os_environ_import(src, node, b);
        return false;
    }
    if node.kind() != "assignment" && node.kind() != "expression_statement" {
        return true;
    }
    let node = if node.kind() == "expression_statement" {
        match node.child(0) {
            Some(n) if n.kind() == "assignment" => n,
            _ => return false,
        }
    } else {
        node
    };

    let lhs = match node.child_by_field_name("left") {
        Some(n) if n.kind() == "identifier" => node_text(src, n).to_owned(),
        _ => return false,
    };
    let rhs = match node.child_by_field_name("right") {
        Some(n) if n.kind() == "call" => n,
        _ => return false,
    };

    let callee_name = callee_short_name(src, rhs);
    match callee_name {
        "Config" => b.starlette_configs.push(lhs),
        "Env" => b.environs_envs.push(lhs),
        _ if callee_name == "dotenv_values" => b.dotenv_dicts.push(lhs),
        _ => {}
    }
    false
}

fn callee_short_name<'a>(src: &'a [u8], call: Node<'_>) -> &'a str {
    let func = match call.child_by_field_name("function") {
        Some(n) => n,
        None => return "",
    };
    match func.kind() {
        "identifier" => node_text(src, func),
        "attribute" => func
            .child_by_field_name("attribute")
            .map(|n| node_text(src, n))
            .unwrap_or(""),
        _ => "",
    }
}

// ── Site extraction ───────────────────────────────────────────────────────────

/// Keys written to `os.environ` in this file: `os.environ["K"] = v` and
/// `os.environ.setdefault("K", v)` with a literal key.
fn stored_env_keys(src: &[u8], root: Node<'_>, bindings: &Bindings) -> Vec<String> {
    let mut keys = vec![];
    walk_preorder(root, |node| {
        match node.kind() {
            "subscript" => {
                if let Some(value) = node.child_by_field_name("value")
                    && is_os_environ(src, value, bindings)
                    && is_store_target(node)
                    && let Some(key) = node
                        .child_by_field_name("subscript")
                        .and_then(|k| string_value(src, k))
                {
                    keys.push(key);
                }
            }
            "call" => {
                if let Some(func) = node.child_by_field_name("function")
                    && func.kind() == "attribute"
                    && as_method_name(src, func) == Some("setdefault")
                    && let Some(obj) = func.child_by_field_name("object")
                    && is_os_environ(src, obj, bindings)
                    && let Some(args) = node.child_by_field_name("arguments")
                    && let Some(key_node) = first_string_arg_node(args)
                {
                    keys.push(unquote(node_text(src, key_node)));
                }
            }
            _ => {}
        }
        true
    });
    keys
}

/// Is this subscript written to (assignment / augmented assignment / `del` / `for`
/// target, possibly inside a tuple pattern) rather than read?
fn is_store_target(node: Node<'_>) -> bool {
    let mut cur = node;
    while let Some(parent) = cur.parent() {
        match parent.kind() {
            "assignment" | "augmented_assignment" | "for_statement" | "for_in_clause" => {
                return parent
                    .child_by_field_name("left")
                    .is_some_and(|l| l.id() == cur.id());
            }
            "delete_statement" => return true,
            "pattern_list" | "tuple_pattern" | "list_pattern" | "expression_list" | "tuple"
            | "list" => cur = parent,
            _ => return false,
        }
    }
    false
}

// ── os.environ["KEY"] / os.environ.get("KEY") ────────────────────────────────

fn extract_subscript_site(
    src: &[u8],
    node: Node<'_>,
    facts: &mut FileFacts,
    bindings: &Bindings,
    enc: crate::offset::Encoding,
) {
    let value = match node.child_by_field_name("value") {
        Some(n) => n,
        None => return,
    };
    if (!is_os_environ(src, value, bindings) && !is_dotenv_dict(src, value, bindings))
        || is_store_target(node)
    {
        return;
    }

    let key_node = match node.child_by_field_name("subscript") {
        Some(n) => n,
        None => return,
    };
    let key = match string_value(src, key_node) {
        Some(k) => k,
        None => return,
    };

    let loader = if is_os_environ(src, value, bindings) {
        EnvLoader::OsEnviron
    } else {
        EnvLoader::DotenvValues
    };
    facts.env_lookups.push(EnvLookupSite {
        key,
        has_default: false,
        loader,
        range: range_from_node(node, src, enc),
        key_range: range_from_node(key_node, src, enc),
        replace_range: key_replace_range(src, key_node, enc),
    });
}

fn is_os_environ(src: &[u8], node: Node<'_>, bindings: &Bindings) -> bool {
    // Matches `os.environ` or bare `environ`
    match node.kind() {
        "attribute" => {
            let obj = node
                .child_by_field_name("object")
                .map(|n| node_text(src, n))
                .unwrap_or("");
            let attr = node
                .child_by_field_name("attribute")
                .map(|n| node_text(src, n))
                .unwrap_or("");
            obj == "os" && attr == "environ"
        }
        "identifier" => {
            let name = node_text(src, node);
            bindings.environ_names.iter().any(|n| n == name)
        }
        _ => false,
    }
}

fn is_dotenv_dict(src: &[u8], node: Node<'_>, bindings: &Bindings) -> bool {
    node.kind() == "identifier"
        && bindings
            .dotenv_dicts
            .iter()
            .any(|n| n == node_text(src, node))
}

// ── os.environ.get("KEY") / os.getenv("KEY") ─────────────────────────────────

fn extract_call_site(
    src: &[u8],
    node: Node<'_>,
    facts: &mut FileFacts,
    bindings: &Bindings,
    enc: crate::offset::Encoding,
) {
    let func = match node.child_by_field_name("function") {
        Some(n) => n,
        None => return,
    };
    let args = match node.child_by_field_name("arguments") {
        Some(a) => a,
        None => return,
    };

    // os.environ.get("KEY") or os.getenv("KEY")
    if is_os_get(src, func, bindings) {
        if let Some(key_node) = first_string_arg_node(args) {
            let has_default = has_second_positional(src, args) || has_kwarg(src, args, "default");
            facts.env_lookups.push(EnvLookupSite {
                key: unquote(node_text(src, key_node)).to_owned(),
                has_default,
                loader: EnvLoader::OsEnviron,
                range: range_from_node(node, src, enc),
                key_range: range_from_node(key_node, src, enc),
                replace_range: key_replace_range(src, key_node, enc),
            });
        }
        return;
    }

    // starlette Config instance call: config("KEY") / config("KEY", cast=..., default=...)
    // Signature: config(key, cast=str, default=<missing>)
    // The 2nd positional is `cast` (a type), not a default — only `default=` kwarg or
    // the 3rd positional counts as a default value.
    if let Some(cfg_name) = as_callable_name(src, func) {
        if bindings.starlette_configs.iter().any(|n| n == cfg_name) {
            if let Some(key_node) = first_string_arg_node(args) {
                let has_default =
                    has_kwarg(src, args, "default") || has_third_positional(src, args);
                facts.env_lookups.push(EnvLookupSite {
                    key: unquote(node_text(src, key_node)).to_owned(),
                    has_default,
                    loader: EnvLoader::StarletteConfig,
                    range: range_from_node(node, src, enc),
                    key_range: range_from_node(key_node, src, enc),
                    replace_range: key_replace_range(src, key_node, enc),
                });
            }
            return;
        }

        // starlette Config("file") constructor → env file decl
        if cfg_name == "Config"
            && let Some(path) = first_string_arg(src, args)
        {
            facts.env_file_decls.push(EnvFileDecl {
                path,
                loader: LoaderKind::StarletteConfig,
                range: range_from_node(node, src, enc),
            });
        }

        // environs Env instance method: env.str("KEY"), env.int("KEY"), env("KEY")
        if let Some(method) = as_method_name(src, func) {
            let obj = func
                .child_by_field_name("object")
                .map(|n| node_text(src, n))
                .unwrap_or("");
            if bindings.environs_envs.iter().any(|n| n == obj) {
                let is_lookup = matches!(
                    method,
                    "str" | "int" | "float" | "bool" | "list" | "dict" | "url" | "path"
                ) || method == obj; // direct call
                if is_lookup {
                    if let Some(key_node) = first_string_arg_node(args) {
                        let has_default =
                            has_second_positional(src, args) || has_kwarg(src, args, "default");
                        facts.env_lookups.push(EnvLookupSite {
                            key: unquote(node_text(src, key_node)).to_owned(),
                            has_default,
                            loader: EnvLoader::Environs,
                            range: range_from_node(node, src, enc),
                            key_range: range_from_node(key_node, src, enc),
                            replace_range: key_replace_range(src, key_node, enc),
                        });
                    }
                    return;
                }
                // env.read_env("file") → file decl
                if method == "read_env" {
                    if let Some(path) = first_string_arg(src, args) {
                        facts.env_file_decls.push(EnvFileDecl {
                            path,
                            loader: LoaderKind::Environs,
                            range: range_from_node(node, src, enc),
                        });
                    }
                    return;
                }
            }
        }

        // load_dotenv("file") or dotenv_values("file") → file decl
        if matches!(cfg_name, "load_dotenv" | "dotenv_values") {
            let path = first_string_arg(src, args).unwrap_or_else(|| ".env".to_owned());
            facts.env_file_decls.push(EnvFileDecl {
                path,
                loader: LoaderKind::Dotenv,
                range: range_from_node(node, src, enc),
            });
        }
    }
}

fn is_os_get(src: &[u8], func: Node<'_>, bindings: &Bindings) -> bool {
    match func.kind() {
        "attribute" => {
            let attr = func
                .child_by_field_name("attribute")
                .map(|n| node_text(src, n))
                .unwrap_or("");
            let obj = func.child_by_field_name("object");
            if attr == "getenv" {
                // os.getenv
                return obj.map(|n| node_text(src, n) == "os").unwrap_or(false);
            }
            if attr == "get" {
                // os.environ.get
                return obj
                    .map(|n| is_os_environ(src, n, bindings))
                    .unwrap_or(false);
            }
            false
        }
        _ => false,
    }
}

fn as_callable_name<'a>(src: &'a [u8], func: Node<'_>) -> Option<&'a str> {
    match func.kind() {
        "identifier" => Some(node_text(src, func)),
        "attribute" => func
            .child_by_field_name("attribute")
            .map(|n| node_text(src, n)),
        _ => None,
    }
}

fn as_method_name<'a>(src: &'a [u8], func: Node<'_>) -> Option<&'a str> {
    if func.kind() == "attribute" {
        func.child_by_field_name("attribute")
            .map(|n| node_text(src, n))
    } else {
        None
    }
}

fn first_string_arg(src: &[u8], args: Node<'_>) -> Option<String> {
    first_string_arg_node(args).map(|n| unquote(node_text(src, n)).to_owned())
}

/// Compute the replace Range for textEdit: content only, excluding opening/closing quote chars.
/// Handles `"key"`, `'key'`, `"""key"""`, `f"key"`, `r'key'`, etc.
fn key_replace_range(src: &[u8], key_node: Node<'_>, enc: crate::offset::Encoding) -> Range {
    let text = key_node.utf8_text(src).unwrap_or("");
    // Count leading string-prefix chars (f, r, b, etc.); all are ASCII, so bytes == chars here.
    let after_prefix = text.trim_start_matches(['f', 'r', 'b', 'F', 'R', 'B']);
    let prefix_bytes = text.len() - after_prefix.len();
    let quote_bytes: usize =
        if after_prefix.starts_with("\"\"\"") || after_prefix.starts_with("'''") {
            3
        } else {
            1
        };

    Range {
        start: crate::offset::offset_to_position(
            src,
            key_node.start_byte() + prefix_bytes + quote_bytes,
            enc,
        ),
        end: crate::offset::offset_to_position(src, key_node.end_byte() - quote_bytes, enc),
    }
}

/// Compare env var names. Case-insensitive (ASCII) unless `case_sensitive`, matching
/// pydantic-settings' default behaviour.
pub fn env_key_eq(a: &str, b: &str, case_sensitive: bool) -> bool {
    if case_sensitive {
        a == b
    } else {
        a.eq_ignore_ascii_case(b)
    }
}

fn first_string_arg_node(args: Node<'_>) -> Option<Node<'_>> {
    let mut cursor = args.walk();
    for child in args.children(&mut cursor) {
        match child.kind() {
            "(" | ")" | "," | "comment" => continue,
            "keyword_argument" | "dictionary_splat_argument" | "list_splat_argument" => break,
            // `f"APP_{name}"` is not a literal key.
            "string" if !has_interpolation(child) => return Some(child),
            _ => break,
        }
    }
    None
}

fn has_interpolation(string: Node<'_>) -> bool {
    let mut cursor = string.walk();
    string
        .children(&mut cursor)
        .any(|c| c.kind() == "interpolation")
}

fn has_second_positional(src: &[u8], args: Node<'_>) -> bool {
    let _ = src;
    count_positionals(args) >= 2
}

fn has_third_positional(src: &[u8], args: Node<'_>) -> bool {
    let _ = src;
    count_positionals(args) >= 3
}

fn count_positionals(args: Node<'_>) -> usize {
    let mut cursor = args.walk();
    let mut count = 0usize;
    for child in args.children(&mut cursor) {
        match child.kind() {
            "(" | ")" | "," | "comment" => continue,
            "keyword_argument" | "dictionary_splat_argument" | "list_splat_argument" => break,
            _ => count += 1,
        }
    }
    count
}

fn has_kwarg(src: &[u8], args: Node<'_>, name: &str) -> bool {
    let mut cursor = args.walk();
    for child in args.children(&mut cursor) {
        if child.kind() == "keyword_argument" {
            let key = child.child(0).map(|n| node_text(src, n)).unwrap_or("");
            if key == name {
                return true;
            }
        }
    }
    false
}

// ── BaseSettings class extraction ─────────────────────────────────────────────

fn extract_settings_class(
    src: &[u8],
    node: Node<'_>,
    facts: &mut FileFacts,
    enc: crate::offset::Encoding,
) {
    // Check that the class inherits from BaseSettings (or a name containing "Settings")
    let superclasses = node.child_by_field_name("superclasses");
    let is_settings = superclasses
        .map(|sc| {
            let text = node_text(src, sc);
            text.contains("BaseSettings") || text.contains("Settings")
        })
        .unwrap_or(false);

    if !is_settings {
        return;
    }

    let superclass_names = superclasses
        .map(|sc| extract_superclass_names(src, sc))
        .unwrap_or_default();

    let class_name = match node.child_by_field_name("name") {
        Some(n) => node_text(src, n).to_owned(),
        None => return,
    };
    let body = match node.child_by_field_name("body") {
        Some(b) => b,
        None => return,
    };

    let mut env_prefix: Option<String> = None;
    let mut env_file: Option<String> = None;
    let mut fields: Vec<ParsedField> = vec![];
    let fctx = FieldCtx::new(src, node);

    let mut cursor = body.walk();
    for child in body.children(&mut cursor) {
        match child.kind() {
            "expression_statement" => {
                if let Some(inner) = child.child(0)
                    && (inner.kind() == "assignment" || inner.kind() == "annotated_assignment")
                {
                    if let Some((prefix, file)) = try_extract_settings_config_dict(src, inner) {
                        if prefix.is_some() {
                            env_prefix = prefix;
                        }
                        if file.is_some() {
                            env_file = file;
                        }
                    } else if let Some(field) = extract_settings_field(src, inner, enc, &fctx) {
                        fields.push(field);
                    }
                }
            }
            "assignment" | "annotated_assignment" => {
                if let Some((prefix, file)) = try_extract_settings_config_dict(src, child) {
                    if prefix.is_some() {
                        env_prefix = prefix;
                    }
                    if file.is_some() {
                        env_file = file;
                    }
                } else if let Some(field) = extract_settings_field(src, child, enc, &fctx) {
                    fields.push(field);
                }
            }
            "class_definition" => {
                // Inner `Config` class (legacy pydantic v1)
                let inner_name = child
                    .child_by_field_name("name")
                    .map(|n| node_text(src, n))
                    .unwrap_or("");
                if inner_name == "Config" {
                    let (prefix, file) = extract_legacy_config(src, child);
                    env_prefix = prefix;
                    env_file = file;
                }
            }
            _ => {}
        }
    }

    // Apply the prefix to field env_keys; explicit aliases bypass `env_prefix`.
    let prefixed_fields: Vec<SettingsField> = fields
        .into_iter()
        .map(|mut p| {
            if !p.aliased
                && let (Some(k), Some(prefix)) = (&p.field.env_key, &env_prefix)
            {
                p.field.env_key = Some(format!("{}{}", prefix.to_uppercase(), k));
            }
            p.field
        })
        .collect();

    facts.settings_classes.push(SettingsClassDecl {
        class_name,
        superclass_names,
        env_prefix,
        env_file,
        fields: prefixed_fields,
        range: range_from_node(node, src, enc),
    });
}

/// Extract the direct superclass names from the argument list node.
/// `class Foo(BaseSettings, SomeMixin)` → `["BaseSettings", "SomeMixin"]`
fn extract_superclass_names(src: &[u8], superclasses: Node<'_>) -> Vec<String> {
    let mut names = vec![];
    let mut cursor = superclasses.walk();
    for child in superclasses.children(&mut cursor) {
        match child.kind() {
            "identifier" => names.push(node_text(src, child).to_owned()),
            "attribute" => {
                if let Some(attr) = child.child_by_field_name("attribute") {
                    names.push(node_text(src, attr).to_owned());
                }
            }
            _ => {}
        }
    }
    names
}

/// If `node` is `model_config = SettingsConfigDict(env_prefix=..., env_file=...)`,
/// return `(env_prefix, env_file)`. Otherwise return `None`.
fn try_extract_settings_config_dict(
    src: &[u8],
    node: Node<'_>,
) -> Option<(Option<String>, Option<String>)> {
    let left = node.child_by_field_name("left")?;
    if node_text(src, left) != "model_config" {
        return None;
    }
    let right = node.child_by_field_name("right")?;
    if right.kind() != "call" || callee_short_name(src, right) != "SettingsConfigDict" {
        return None;
    }
    let args = right.child_by_field_name("arguments")?;
    Some((
        kwarg_string_value(src, args, "env_prefix"),
        kwarg_string_value(src, args, "env_file"),
    ))
}

fn kwarg_string_value(src: &[u8], args: Node<'_>, name: &str) -> Option<String> {
    let mut cursor = args.walk();
    for child in args.children(&mut cursor) {
        if child.kind() == "keyword_argument" {
            let key = child.child(0).map(|n| node_text(src, n)).unwrap_or("");
            if key == name
                && let Some(val) = child.child(2)
            {
                return string_value(src, val);
            }
        }
    }
    None
}

/// File-level facts the settings-field model needs.
struct FieldCtx {
    /// `from pydantic import BaseSettings` (pydantic v1): `Optional[X]` defaults to `None`.
    v1: bool,
    /// Classes of this file deriving from `BaseModel`; fields typed with one are nested
    /// models, populated through a delimiter rather than a single env key.
    models: Vec<String>,
}

impl FieldCtx {
    fn new(src: &[u8], class: Node<'_>) -> Self {
        let mut root = class;
        while let Some(p) = root.parent() {
            root = p;
        }
        let mut v1 = false;
        let mut models = vec![];
        let mut cursor = root.walk();
        for child in root.children(&mut cursor) {
            match child.kind() {
                "import_from_statement" => {
                    let module = child
                        .child_by_field_name("module_name")
                        .map(|n| node_text(src, n))
                        .unwrap_or("");
                    if module == "pydantic" && node_text(src, child).contains("BaseSettings") {
                        v1 = true;
                    }
                }
                "class_definition" => {
                    let derives_model = child
                        .child_by_field_name("superclasses")
                        .is_some_and(|sc| node_text(src, sc).contains("BaseModel"));
                    if derives_model && let Some(name) = child.child_by_field_name("name") {
                        models.push(node_text(src, name).to_owned());
                    }
                }
                _ => {}
            }
        }
        FieldCtx { v1, models }
    }
}

struct ParsedField {
    field: SettingsField,
    /// Key comes from an explicit alias: `env_prefix` does not apply.
    aliased: bool,
}

fn extract_settings_field(
    src: &[u8],
    node: Node<'_>,
    enc: crate::offset::Encoding,
    ctx: &FieldCtx,
) -> Option<ParsedField> {
    // Handle both `annotated_assignment` (field: type = default) and `assignment`
    let left = node.child_by_field_name("left")?;
    if left.kind() != "identifier" {
        return None;
    }
    let field_name = node_text(src, left).to_owned();
    // Skip private attributes (`_x`, dunders) and model_config
    if field_name.starts_with('_') || field_name == "model_config" {
        return None;
    }

    let annotation = node.child_by_field_name("type").map(|t| node_text(src, t));
    if let Some(ann) = annotation {
        let head = ann.split('[').next().unwrap_or("").trim();
        if head == "ClassVar" || head.ends_with(".ClassVar") {
            return None;
        }
        let mentions_model = ann
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .any(|tok| ctx.models.iter().any(|m| m == tok));
        if mentions_model {
            return None;
        }
    }

    let right = node.child_by_field_name("right");
    let right_field = right.filter(|r| is_field_call(src, *r));
    let annotated_field = node.child_by_field_name("type").and_then(|t| {
        let mut found = None;
        walk_preorder(t, |n| {
            if found.is_none() && is_field_call(src, n) {
                found = Some(n);
            }
            found.is_none()
        });
        found
    });

    let mut has_default = match (right, right_field, annotated_field) {
        (Some(_), Some(call), _) => field_call_has_default(src, call),
        (Some(_), None, _) => true,
        (None, _, Some(call)) => field_call_has_default(src, call),
        (None, _, None) => false,
    };
    if !has_default && right.is_none() && ctx.v1 && annotation.is_some_and(is_optional_annotation) {
        has_default = true;
    }

    let alias = [right_field, annotated_field]
        .into_iter()
        .flatten()
        .find_map(|call| field_alias(src, call));
    let aliased = alias.is_some();
    // A non-literal alias (`AliasChoices(...)`) has no single provable key.
    let env_key = match alias {
        Some(key) => key,
        None => Some(field_name.to_uppercase()),
    };

    Some(ParsedField {
        field: SettingsField {
            field_name,
            env_key,
            has_default,
            range: range_from_node(node, src, enc),
        },
        aliased,
    })
}

fn is_field_call(src: &[u8], node: Node<'_>) -> bool {
    node.kind() == "call" && callee_short_name(src, node) == "Field"
}

fn is_optional_annotation(ann: &str) -> bool {
    ann.contains("Optional[")
        || ann
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .any(|tok| tok == "None")
}

/// Does `Field(...)` supply a default? `Field(...)` / `default=...` mean required.
fn field_call_has_default(src: &[u8], call: Node<'_>) -> bool {
    let Some(args) = call.child_by_field_name("arguments") else {
        return false;
    };
    let mut cursor = args.walk();
    for arg in args.named_children(&mut cursor) {
        match arg.kind() {
            "comment" => {}
            "keyword_argument" => {
                let name = arg
                    .child_by_field_name("name")
                    .map(|n| node_text(src, n))
                    .unwrap_or("");
                let value = arg.child_by_field_name("value");
                match name {
                    "default" => return value.is_some_and(|v| v.kind() != "ellipsis"),
                    "default_factory" => return true,
                    _ => {}
                }
            }
            "dictionary_splat_argument" | "list_splat_argument" => {}
            // First positional of `Field(default, ...)`; `Field(...)` is required.
            kind => return kind != "ellipsis",
        }
    }
    false
}

/// Explicit env key from `Field(validation_alias=…)`/`alias=…`/`env=…`: `Some(None)` when
/// an alias is given that is not a plain string.
fn field_alias(src: &[u8], call: Node<'_>) -> Option<Option<String>> {
    let args = call.child_by_field_name("arguments")?;
    // validation_alias takes precedence over alias
    for prefer in ["validation_alias", "alias", "env"] {
        let mut cursor = args.walk();
        for child in args.children(&mut cursor) {
            if child.kind() == "keyword_argument" {
                let key = child.child(0).map(|n| node_text(src, n)).unwrap_or("");
                if key == prefer {
                    let val = child.child(2).and_then(|v| string_value(src, v));
                    return Some(val.map(|s| s.to_uppercase()));
                }
            }
        }
    }
    None
}

fn extract_legacy_config(src: &[u8], node: Node<'_>) -> (Option<String>, Option<String>) {
    let body = match node.child_by_field_name("body") {
        Some(b) => b,
        None => return (None, None),
    };
    let mut env_prefix = None;
    let mut env_file = None;
    let mut cursor = body.walk();
    for child in body.children(&mut cursor) {
        let stmt = if child.kind() == "expression_statement" {
            match child.child(0) {
                Some(n) if n.kind() == "assignment" => n,
                _ => continue,
            }
        } else if child.kind() == "assignment" {
            child
        } else {
            continue;
        };

        let name = stmt
            .child_by_field_name("left")
            .map(|n| node_text(src, n))
            .unwrap_or("");
        let val = stmt.child_by_field_name("right");

        if name == "env_prefix" {
            env_prefix = val.and_then(|v| string_value(src, v));
        } else if name == "env_file" {
            env_file = val.and_then(|v| string_value(src, v));
        }
    }
    (env_prefix, env_file)
}

// ── Helpers ───────────────────────────────────────────────────────────────────

fn string_value(src: &[u8], node: Node<'_>) -> Option<String> {
    if node.kind() == "string" && !has_interpolation(node) {
        Some(unquote(node_text(src, node)))
    } else {
        None
    }
}

fn node_text<'a>(src: &'a [u8], node: Node<'_>) -> &'a str {
    node.utf8_text(src).unwrap_or("")
}

// ── Unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parsing::parse_file;
    use tower_lsp_server::ls_types::Uri;

    fn uri() -> Uri {
        "file:///app/main.py".parse().unwrap()
    }

    fn run(src: &str) -> FileFacts {
        let bytes = src.as_bytes();
        let tree = parse_file(bytes);
        let mut facts = FileFacts::new(uri());
        extract(bytes, &tree, &mut facts, crate::offset::Encoding::Utf8);
        facts
    }

    #[test]
    fn os_environ_subscript() {
        let facts = run(r#"import os; key = os.environ["DATABASE_URL"]"#);
        assert_eq!(facts.env_lookups.len(), 1);
        assert_eq!(facts.env_lookups[0].key, "DATABASE_URL");
        assert_eq!(facts.env_lookups[0].loader, EnvLoader::OsEnviron);
    }

    #[test]
    fn os_getenv_with_default() {
        let facts = run(r#"import os; v = os.getenv("PORT", "8000")"#);
        assert_eq!(facts.env_lookups.len(), 1);
        assert_eq!(facts.env_lookups[0].key, "PORT");
        assert!(facts.env_lookups[0].has_default);
    }

    #[test]
    fn os_environ_get_no_default() {
        let facts = run(r#"import os; v = os.environ.get("SECRET_KEY")"#);
        assert_eq!(facts.env_lookups.len(), 1);
        assert!(!facts.env_lookups[0].has_default);
    }

    #[test]
    fn starlette_config_lookup() {
        let facts = run(r#"
from starlette.config import Config
config = Config()
DB = config("DATABASE_URL", cast=str)
"#);
        assert_eq!(facts.env_lookups.len(), 1);
        assert_eq!(facts.env_lookups[0].key, "DATABASE_URL");
        assert_eq!(facts.env_lookups[0].loader, EnvLoader::StarletteConfig);
    }

    #[test]
    fn starlette_config_file_decl() {
        let facts = run(r#"
from starlette.config import Config
config = Config(".env.prod")
"#);
        assert_eq!(facts.env_file_decls.len(), 1);
        assert_eq!(facts.env_file_decls[0].path, ".env.prod");
        assert!(matches!(
            facts.env_file_decls[0].loader,
            LoaderKind::StarletteConfig
        ));
    }

    #[test]
    fn load_dotenv_file_decl() {
        let facts = run(r#"from dotenv import load_dotenv; load_dotenv("conf/.env")"#);
        assert_eq!(facts.env_file_decls.len(), 1);
        assert_eq!(facts.env_file_decls[0].path, "conf/.env");
    }

    #[test]
    fn load_dotenv_default_file() {
        let facts = run(r#"from dotenv import load_dotenv; load_dotenv()"#);
        assert_eq!(facts.env_file_decls.len(), 1);
        assert_eq!(facts.env_file_decls[0].path, ".env");
    }

    #[test]
    fn base_settings_fields() {
        let facts = run(r#"
from pydantic_settings import BaseSettings

class Settings(BaseSettings):
    database_url: str
    port: int = 8000
"#);
        assert_eq!(facts.settings_classes.len(), 1);
        let cls = &facts.settings_classes[0];
        assert_eq!(cls.class_name, "Settings");
        let keys: Vec<_> = cls
            .fields
            .iter()
            .filter_map(|f| f.env_key.as_deref())
            .collect();
        assert!(keys.contains(&"DATABASE_URL"));
        assert!(keys.contains(&"PORT"));
        let port = cls.fields.iter().find(|f| f.field_name == "port").unwrap();
        assert!(port.has_default);
    }

    #[test]
    fn base_settings_with_prefix() {
        let facts = run(r#"
from pydantic_settings import BaseSettings, SettingsConfigDict

class AppSettings(BaseSettings):
    model_config = SettingsConfigDict(env_prefix="APP_")
    db_url: str
"#);
        assert_eq!(facts.settings_classes.len(), 1);
        let cls = &facts.settings_classes[0];
        assert_eq!(cls.class_name, "AppSettings");
        assert_eq!(cls.env_prefix.as_deref(), Some("APP_"));
        let keys: Vec<_> = cls
            .fields
            .iter()
            .filter_map(|f| f.env_key.as_deref())
            .collect();
        assert!(
            keys.contains(&"APP_DB_URL"),
            "expected APP_DB_URL, got {keys:?}"
        );
    }

    #[test]
    fn superclass_names_extracted() {
        let facts = run(r#"
from pydantic_settings import BaseSettings

class AppSettings(BaseSettings):
    api_key: str
"#);
        let cls = &facts.settings_classes[0];
        assert!(cls.superclass_names.contains(&"BaseSettings".to_owned()));
    }

    #[test]
    fn starlette_config_cast_is_not_default() {
        // config("KEY", str) — 2nd positional is cast type, not a default.
        // The diagnostic suppression must NOT fire.
        let facts = run(r#"
from starlette.config import Config
config = Config()
VALUE = config("MY_KEY", str)
"#);
        let lookup = facts
            .env_lookups
            .iter()
            .find(|l| l.key == "MY_KEY")
            .unwrap();
        assert!(
            !lookup.has_default,
            "cast arg must not be treated as default"
        );
    }

    #[test]
    fn starlette_config_default_kwarg_is_default() {
        let facts = run(r#"
from starlette.config import Config
config = Config()
VALUE = config("MY_KEY", default="fallback")
"#);
        let lookup = facts
            .env_lookups
            .iter()
            .find(|l| l.key == "MY_KEY")
            .unwrap();
        assert!(lookup.has_default);
    }

    #[test]
    fn starlette_config_third_positional_is_default() {
        let facts = run(r#"
from starlette.config import Config
config = Config()
VALUE = config("MY_KEY", str, "fallback")
"#);
        let lookup = facts
            .env_lookups
            .iter()
            .find(|l| l.key == "MY_KEY")
            .unwrap();
        assert!(lookup.has_default);
    }

    #[test]
    fn base_settings_alias() {
        let facts = run(r#"
from pydantic_settings import BaseSettings
from pydantic import Field

class Settings(BaseSettings):
    db: str = Field(validation_alias="DATABASE_URL")
"#);
        assert_eq!(facts.settings_classes.len(), 1);
        let cls = &facts.settings_classes[0];
        let db = cls.fields.iter().find(|f| f.field_name == "db").unwrap();
        assert_eq!(db.env_key.as_deref(), Some("DATABASE_URL"));
    }

    #[test]
    fn env_key_eq_respects_case_sensitivity() {
        assert!(env_key_eq("DATABASE_URL", "DATABASE_URL", true));
        assert!(!env_key_eq("database_url", "DATABASE_URL", true));
        assert!(env_key_eq("database_url", "DATABASE_URL", false));
        assert!(!env_key_eq("DATABASE_URL", "DATABASE_HOST", false));
    }

    #[test]
    fn replace_range_is_encoding_aware_on_non_ascii_line() {
        // `é` is 2 UTF-8 bytes / 1 UTF-16 unit; `😀` is 4 bytes / 2 units.
        let prefix = "s = \"é😀\"; v = os.environ[\"";
        let src = format!("{prefix}KEY\"]");
        for (enc, start) in [
            (crate::offset::Encoding::Utf8, prefix.len()),
            (
                crate::offset::Encoding::Utf16,
                prefix.encode_utf16().count(),
            ),
        ] {
            let tree = parse_file(src.as_bytes());
            let mut facts = FileFacts::new(uri());
            extract(src.as_bytes(), &tree, &mut facts, enc);
            let r = facts.env_lookups[0].replace_range;
            assert_eq!(r.start.character, start as u32, "{enc:?}");
            assert_eq!(r.end.character, start as u32 + 3, "{enc:?}");
        }
    }

    fn defaults(src: &str) -> Vec<(String, bool)> {
        run(src)
            .env_lookups
            .iter()
            .map(|s| (s.key.clone(), s.has_default))
            .collect()
    }

    #[test]
    fn getenv_default_kwarg() {
        let d = defaults("import os\nv = os.getenv('A', default='1')\nw = os.getenv('B')\n");
        assert_eq!(d, vec![("A".into(), true), ("B".into(), false)]);
    }

    #[test]
    fn environs_positional_and_kwarg_defaults() {
        let d = defaults(
            "from environs import Env\nenv = Env()\na = env.int('A', 20)\nb = env.str('B', default='x')\nc = env.str('C')\n",
        );
        assert_eq!(
            d,
            vec![("A".into(), true), ("B".into(), true), ("C".into(), false)]
        );
    }

    #[test]
    fn environs_multiline_default_on_next_line() {
        let d = defaults(
            "from environs import Env\nenv = Env()\nA = env.str(\n    'A',\n    # note\n    'dflt',\n)\nB = env.str(\n    'B',\n    default=None,\n)\nC = env.str(\n    'C',  # only key\n)\n",
        );
        assert_eq!(
            d,
            vec![("A".into(), true), ("B".into(), true), ("C".into(), false)]
        );
    }

    #[test]
    fn bare_environ_requires_os_import() {
        assert!(
            run("def h(environ):\n    return environ['asgi.scope']\n")
                .env_lookups
                .is_empty()
        );
        let d = defaults("from os import environ\nx = environ['A']\ny = environ.get('B', 'd')\n");
        assert_eq!(d, vec![("A".into(), false), ("B".into(), true)]);
        let d = defaults("from os import environ as e\nx = e['A']\n");
        assert_eq!(d, vec![("A".into(), false)]);
    }

    #[test]
    fn starlette_config_default_kwarg() {
        let d = defaults(
            "from starlette.config import Config\nconfig = Config()\na = config('A', cast=int, default=1)\nb = config('B', default='x')\nc = config('C', cast=int)\n",
        );
        assert_eq!(
            d,
            vec![("A".into(), true), ("B".into(), true), ("C".into(), false)]
        );
    }

    fn settings_fields(src: &str) -> Vec<(String, Option<String>, bool)> {
        run(src).settings_classes[0]
            .fields
            .iter()
            .map(|f| (f.field_name.clone(), f.env_key.clone(), f.has_default))
            .collect()
    }

    #[test]
    fn settings_field_model() {
        let fields = settings_fields(
            r#"
from typing import Annotated, ClassVar, Optional
from pydantic import BaseModel, Field
from pydantic_settings import BaseSettings, SettingsConfigDict

class Sub(BaseModel):
    x: int = 1

class S(BaseSettings):
    model_config = SettingsConfigDict(env_prefix="APP_")
    plain: str
    dflt: str = "x"
    ann_default: Annotated[str, Field(default="x")]
    ann_factory: Annotated[list[str], Field(default_factory=list)]
    ann_required: Annotated[str, Field(min_length=1)]
    req_dots: str = Field(...)
    req_kw: str = Field(default=...)
    fld_default: str = Field("y")
    fld_factory: list[str] = Field(default_factory=list)
    cv: ClassVar[str]
    _private: str
    nested: Sub
    opt_nested: Optional[Sub] = None
    aliased: str = Field(alias="Custom_Key")
    val_aliased: str = Field(validation_alias="OTHER")
    ann_aliased: Annotated[str, Field(alias="ann_key")]
    choices: str = Field(validation_alias=AliasChoices("a", "b"))
"#,
        );
        let get = |name: &str| fields.iter().find(|f| f.0 == name).cloned();
        let key = |name: &str| get(name).unwrap().1;
        let has_default = |name: &str| get(name).unwrap().2;

        assert_eq!(key("plain").as_deref(), Some("APP_PLAIN"));
        assert!(!has_default("plain"));
        assert!(has_default("dflt"));
        assert!(has_default("ann_default"));
        assert!(has_default("ann_factory"));
        assert!(!has_default("ann_required"));
        assert!(!has_default("req_dots"));
        assert!(!has_default("req_kw"));
        assert!(has_default("fld_default"));
        assert!(has_default("fld_factory"));
        for skipped in ["cv", "_private", "nested", "opt_nested"] {
            assert!(get(skipped).is_none(), "{skipped} is not an env field");
        }
        // Explicit aliases bypass env_prefix.
        assert_eq!(key("aliased").as_deref(), Some("CUSTOM_KEY"));
        assert_eq!(key("val_aliased").as_deref(), Some("OTHER"));
        assert_eq!(key("ann_aliased").as_deref(), Some("ANN_KEY"));
        // No single provable key for AliasChoices.
        assert_eq!(key("choices"), None);
    }

    #[test]
    fn pydantic_v1_optional_defaults_to_none() {
        let v1 = settings_fields(
            "from pydantic import BaseSettings\nclass S(BaseSettings):\n    opt: Optional[str]\n    opt2: str | None\n    req: str\n",
        );
        assert_eq!(
            v1.iter().map(|f| f.2).collect::<Vec<_>>(),
            vec![true, true, false]
        );
        let v2 = settings_fields(
            "from pydantic_settings import BaseSettings\nclass S(BaseSettings):\n    opt: Optional[str]\n    req: str\n",
        );
        assert_eq!(
            v2.iter().map(|f| f.2).collect::<Vec<_>>(),
            vec![false, false]
        );
    }

    #[test]
    fn environ_stores_deletes_and_dynamic_keys_are_not_lookups() {
        let keys = |src: &str| {
            run(src)
                .env_lookups
                .iter()
                .map(|s| s.key.clone())
                .collect::<Vec<_>>()
        };
        let src = "import os\nos.environ['SET1'] = '1'\nos.environ['AUG'] += 'x'\ndel os.environ['DEL1']\nos.environ.setdefault('SD', '1')\nos.environ.pop('POP', None)\nname = 'x'\nf = os.getenv(f'APP_{name}')\ng = os.environ[f'APP_{name}']\nread = os.environ['SET1']\nsd = os.environ['SD']\nreal = os.environ['REAL']\nplain_f = os.getenv(f'LITERAL')\na, os.environ['TUP'] = 1, 2\n";
        assert_eq!(keys(src), vec!["REAL".to_owned(), "LITERAL".to_owned()]);
    }

    #[test]
    fn deeply_chained_expressions_do_not_overflow_the_walkers() {
        let src = format!(
            "import os\nx = {}\nv = os.environ['AFTER']\n",
            vec!["1"; 5000].join("+")
        );
        let handle = std::thread::Builder::new()
            .stack_size(512 * 1024)
            .spawn(move || run(&src).env_lookups.len())
            .unwrap();
        assert_eq!(handle.join().unwrap(), 1);
    }
}
