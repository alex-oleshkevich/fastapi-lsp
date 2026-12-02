/// Extract template environment declarations and TemplateResponse/get_template call sites.
/// Implements REQ-TPL-01: only fires when the call receiver is provably bound to
/// Jinja2Templates(...) or jinja2.Environment(...) in the same file.
use std::collections::HashMap;

use tree_sitter::{Node, Tree};

use tower_lsp_server::ls_types::{Position, Range};

use super::{unquote, walk_preorder};
use crate::state::{
    FileFacts, TemplateDir, TemplateEnvDecl, TemplateRef, TemplateUrlForSite, range_from_node,
};

const ENV_CTORS: &[&str] = &["Jinja2Templates", "Environment"];
const TEMPLATE_METHODS: &[&str] = &["TemplateResponse", "get_template"];

pub fn extract(src: &[u8], tree: &Tree, facts: &mut FileFacts, enc: crate::offset::Encoding) {
    let root = tree.root_node();
    // Directories above the declaring file: `__file__`-relative `..` can climb this many
    // levels before it would leave the filesystem root.
    let dir_depth = facts
        .uri
        .path()
        .as_str()
        .split('/')
        .filter(|s| !s.is_empty())
        .count()
        .saturating_sub(1);
    let ctx = Ctx {
        src,
        consts: module_consts(src, root),
        dir_depth,
    };

    // Pass 1: collect env var names (bound to Jinja2Templates / jinja2.Environment).
    let mut env_names: Vec<String> = vec![];
    collect_env_decls(&ctx, root, facts, &mut env_names, enc);

    // Pass 2: collect template refs, filtered to known env bindings (P4).
    collect_template_refs(src, root, &env_names, facts, enc);
}

// ── Static directory evaluation ──────────────────────────────────────────────

/// Evaluation context: the source and the module-level `NAME = <expr>` bindings.
struct Ctx<'a, 't> {
    src: &'a [u8],
    /// `None` marks a name assigned more than once (or in a conditional branch): its
    /// value is not statically known.
    consts: HashMap<String, Option<Node<'t>>>,
    dir_depth: usize,
}

impl<'t> Ctx<'_, 't> {
    fn constant(&self, name: &str) -> Option<Node<'t>> {
        self.consts.get(name).copied().flatten()
    }
}

/// Maximum expression/constant indirection followed while evaluating a directory.
const MAX_DEPTH: u32 = 8;

fn module_consts<'t>(src: &[u8], root: Node<'t>) -> HashMap<String, Option<Node<'t>>> {
    let mut consts: HashMap<String, Option<Node<'t>>> = HashMap::new();
    let mut cursor = root.walk();
    for stmt in root.children(&mut cursor) {
        match stmt.kind() {
            "expression_statement" => {
                let Some(assign) = stmt.child(0) else {
                    continue;
                };
                let left = assign.child_by_field_name("left");
                let Some(left) = left.filter(|l| l.kind() == "identifier") else {
                    continue;
                };
                let name = node_text(src, left).to_owned();
                match (assign.kind(), assign.child_by_field_name("right")) {
                    ("assignment", Some(right)) => match consts.entry(name) {
                        // Reassigned: no single value.
                        std::collections::hash_map::Entry::Occupied(mut e) => {
                            e.insert(None);
                        }
                        std::collections::hash_map::Entry::Vacant(e) => {
                            e.insert(Some(right));
                        }
                    },
                    ("assignment" | "augmented_assignment", _) => {
                        consts.insert(name, None);
                    }
                    _ => {}
                }
            }
            "function_definition" | "class_definition" | "decorated_definition" => {}
            // `if`/`try`/`for`/`with`… at module level: any binding made there is conditional.
            _ => walk_preorder(stmt, |n| match n.kind() {
                "function_definition" | "class_definition" | "lambda" => false,
                "assignment" | "augmented_assignment" => {
                    if let Some(left) = n.child_by_field_name("left")
                        && left.kind() == "identifier"
                    {
                        consts.insert(node_text(src, left).to_owned(), None);
                    }
                    true
                }
                _ => true,
            }),
        }
    }
    consts
}

/// A statically evaluated path.
#[derive(Clone)]
enum Pv {
    /// The declaring file itself (`__file__`).
    File,
    /// Relative to the declaring file's directory (`""` = that directory).
    Rel(String),
    /// A literal path.
    Lit(String),
}

/// Lexically normalise a `/`-separated path (`.` dropped, `..` folded where possible).
fn norm(s: &str) -> String {
    let abs = s.starts_with('/');
    let mut parts: Vec<&str> = vec![];
    for seg in s.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if matches!(parts.last(), Some(l) if *l != "..") {
                    parts.pop();
                } else if !abs {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    if abs { format!("/{joined}") } else { joined }
}

fn join_seg(base: &str, seg: &str) -> String {
    if seg.starts_with('/') || base.is_empty() {
        norm(seg)
    } else {
        norm(&format!("{base}/{seg}"))
    }
}

fn up(s: &str) -> String {
    if s.is_empty() {
        "..".to_owned()
    } else {
        norm(&format!("{s}/.."))
    }
}

/// Longest `..` run a literal relative path may climb before it is no longer provable.
const MAX_LITERAL_UPS: usize = 16;
/// Largest `parents[N]` index evaluated.
const MAX_PARENTS_INDEX: usize = 64;
/// Largest argument count followed in `Path(a, b, …)` / `join(…)` style calls.
const MAX_PATH_ARGS: usize = 32;

fn leading_ups(s: &str) -> usize {
    s.split('/').take_while(|seg| *seg == "..").count()
}

/// Parent directory, or `None` when it would climb above the filesystem root (or further
/// than is provable): Python raises there, and `/..` must never be scanned.
fn pv_parent(ctx: &Ctx<'_, '_>, p: Pv) -> Option<Pv> {
    match p {
        Pv::File => Some(Pv::Rel(String::new())),
        Pv::Rel(r) => {
            let parent = up(&r);
            (leading_ups(&parent) <= ctx.dir_depth).then_some(Pv::Rel(parent))
        }
        Pv::Lit(l) => {
            if l == "/" {
                return None;
            }
            let parent = up(&l);
            (l.starts_with('/') || leading_ups(&parent) <= MAX_LITERAL_UPS)
                .then_some(Pv::Lit(parent))
        }
    }
}

fn pv_join(base: Pv, seg: &Pv) -> Option<Pv> {
    let Pv::Lit(seg) = seg else {
        return None;
    };
    match base {
        Pv::File => None,
        Pv::Rel(_) if seg.starts_with('/') => Some(Pv::Lit(norm(seg))),
        Pv::Rel(r) => Some(Pv::Rel(join_seg(&r, seg))),
        Pv::Lit(l) => Some(Pv::Lit(join_seg(&l, seg))),
    }
}

fn callee_name<'a>(src: &'a [u8], call: Node<'_>) -> Option<&'a str> {
    let f = call.child_by_field_name("function")?;
    match f.kind() {
        "identifier" => Some(node_text(src, f)),
        "attribute" => f
            .child_by_field_name("attribute")
            .map(|n| node_text(src, n)),
        _ => None,
    }
}

/// String literal value; `None` for f-strings with interpolation.
fn str_lit(ctx: &Ctx<'_, '_>, node: Node<'_>) -> Option<String> {
    if node.kind() != "string" {
        return None;
    }
    let mut cursor = node.walk();
    if node
        .children(&mut cursor)
        .any(|c| c.kind() == "interpolation")
    {
        return None;
    }
    Some(unquote(node_text(ctx.src, node)))
}

/// Positional argument nodes of a call's argument list.
fn positional_args<'t>(args: Node<'t>) -> Vec<Node<'t>> {
    let mut cursor = args.walk();
    args.named_children(&mut cursor)
        .filter(|c| c.kind() != "keyword_argument" && c.kind() != "comment")
        .collect()
}

fn kwarg<'t>(ctx: &Ctx<'_, '_>, args: Node<'t>, name: &str) -> Option<Node<'t>> {
    let mut cursor = args.walk();
    args.named_children(&mut cursor).find_map(|c| {
        if c.kind() != "keyword_argument" {
            return None;
        }
        let key = c.child_by_field_name("name")?;
        if node_text(ctx.src, key) == name {
            c.child_by_field_name("value")
        } else {
            None
        }
    })
}

/// Follow `NAME` references to module-level constants.
fn deref<'t>(ctx: &Ctx<'_, 't>, mut node: Node<'t>) -> Node<'t> {
    for _ in 0..MAX_DEPTH {
        if node.kind() != "identifier" {
            break;
        }
        match ctx.constant(node_text(ctx.src, node)) {
            Some(next) => node = next,
            None => break,
        }
    }
    node
}

fn eval_path(ctx: &Ctx<'_, '_>, node: Node<'_>, depth: u32) -> Option<Pv> {
    if depth > MAX_DEPTH {
        return None;
    }
    match node.kind() {
        "string" => str_lit(ctx, node).map(|s| Pv::Lit(norm(&s))),
        "identifier" => {
            let name = node_text(ctx.src, node);
            if name == "__file__" {
                Some(Pv::File)
            } else {
                eval_path(ctx, ctx.constant(name)?, depth + 1)
            }
        }
        "parenthesized_expression" => eval_path(ctx, node.named_child(0)?, depth + 1),
        "binary_operator" => {
            let op = node.child_by_field_name("operator")?;
            if node_text(ctx.src, op) != "/" {
                return None;
            }
            let left = eval_path(ctx, node.child_by_field_name("left")?, depth + 1)?;
            let right = eval_path(ctx, node.child_by_field_name("right")?, depth + 1)?;
            pv_join(left, &right)
        }
        "attribute" => {
            let attr = node.child_by_field_name("attribute")?;
            if node_text(ctx.src, attr) != "parent" {
                return None;
            }
            let obj = eval_path(ctx, node.child_by_field_name("object")?, depth + 1)?;
            pv_parent(ctx, obj)
        }
        "subscript" => {
            // `<path>.parents[N]`
            let value = node.child_by_field_name("value")?;
            if value.kind() != "attribute" {
                return None;
            }
            let attr = value.child_by_field_name("attribute")?;
            if node_text(ctx.src, attr) != "parents" {
                return None;
            }
            let idx = node.child_by_field_name("subscript")?;
            if idx.kind() != "integer" {
                return None;
            }
            let n: usize = node_text(ctx.src, idx).parse().ok()?;
            if n > MAX_PARENTS_INDEX {
                return None;
            }
            let mut p = eval_path(ctx, value.child_by_field_name("object")?, depth + 1)?;
            for _ in 0..=n {
                p = pv_parent(ctx, p)?;
            }
            Some(p)
        }
        "call" => eval_call(ctx, node, depth),
        _ => None,
    }
}

fn eval_call(ctx: &Ctx<'_, '_>, call: Node<'_>, depth: u32) -> Option<Pv> {
    let func = call.child_by_field_name("function")?;
    let args = positional_args(call.child_by_field_name("arguments")?);
    if args.len() > MAX_PATH_ARGS {
        return None;
    }
    let name = callee_name(ctx.src, call)?;
    let is_attr = func.kind() == "attribute";
    match name {
        "Path" | "PurePath" | "PosixPath" | "str" | "fspath" | "abspath" | "realpath"
        | "normpath" => {
            let mut it = args.iter();
            let mut acc = eval_path(ctx, *it.next()?, depth + 1)?;
            for a in it {
                acc = pv_join(acc, &eval_path(ctx, *a, depth + 1)?)?;
            }
            Some(acc)
        }
        "resolve" | "absolute" if is_attr && args.is_empty() => {
            eval_path(ctx, func.child_by_field_name("object")?, depth + 1)
        }
        "dirname" => pv_parent(ctx, eval_path(ctx, *args.first()?, depth + 1)?),
        "join" if is_attr => {
            let obj = node_text(ctx.src, func.child_by_field_name("object")?);
            if !obj.ends_with("path") {
                return None;
            }
            let mut it = args.iter();
            let mut acc = eval_path(ctx, *it.next()?, depth + 1)?;
            for a in it {
                acc = pv_join(acc, &eval_path(ctx, *a, depth + 1)?)?;
            }
            Some(acc)
        }
        "joinpath" if is_attr => {
            let mut acc = eval_path(ctx, func.child_by_field_name("object")?, depth + 1)?;
            for a in &args {
                acc = pv_join(acc, &eval_path(ctx, *a, depth + 1)?)?;
            }
            Some(acc)
        }
        _ => None,
    }
}

fn pv_to_dir(p: Option<Pv>) -> TemplateDir {
    match p {
        Some(Pv::Lit(s)) => TemplateDir::Literal(s),
        Some(Pv::Rel(s)) => TemplateDir::FileRelative(s),
        Some(Pv::File) | None => TemplateDir::Unresolved,
    }
}

/// Directories named by a path argument: one path expression or a list/tuple of them.
fn path_arg_dirs(ctx: &Ctx<'_, '_>, node: Node<'_>, out: &mut Vec<TemplateDir>) {
    let node = deref(ctx, node);
    if matches!(node.kind(), "list" | "tuple") {
        let mut cursor = node.walk();
        for el in node.named_children(&mut cursor) {
            if el.kind() != "comment" {
                out.push(pv_to_dir(eval_path(ctx, el, 0)));
            }
        }
    } else {
        out.push(pv_to_dir(eval_path(ctx, node, 0)));
    }
}

/// Directories a Jinja loader expression searches. Anything that is not a filesystem
/// lookup (`DictLoader`, `PackageLoader`, …) or not statically known is `Unresolved`.
fn loader_dirs(ctx: &Ctx<'_, '_>, node: Node<'_>, depth: u32, out: &mut Vec<TemplateDir>) {
    let node = deref(ctx, node);
    if node.kind() != "call" || depth > MAX_DEPTH {
        out.push(TemplateDir::Unresolved);
        return;
    }
    let Some(args) = node.child_by_field_name("arguments") else {
        out.push(TemplateDir::Unresolved);
        return;
    };
    match callee_name(ctx.src, node) {
        Some("FileSystemLoader") => {
            match kwarg(ctx, args, "searchpath").or_else(|| positional_args(args).first().copied())
            {
                Some(arg) => path_arg_dirs(ctx, arg, out),
                None => out.push(TemplateDir::Unresolved),
            }
        }
        Some("ChoiceLoader") => {
            let arg = kwarg(ctx, args, "loaders")
                .or_else(|| positional_args(args).first().copied())
                .map(|a| deref(ctx, a));
            match arg {
                Some(list) if matches!(list.kind(), "list" | "tuple") => {
                    let mut cursor = list.walk();
                    for el in list.named_children(&mut cursor) {
                        if el.kind() != "comment" {
                            loader_dirs(ctx, el, depth + 1, out);
                        }
                    }
                }
                _ => out.push(TemplateDir::Unresolved),
            }
        }
        _ => out.push(TemplateDir::Unresolved),
    }
}

// ── Pass 1: env declarations ─────────────────────────────────────────────────

fn collect_env_decls(
    ctx: &Ctx<'_, '_>,
    root: Node<'_>,
    facts: &mut FileFacts,
    env_names: &mut Vec<String>,
    enc: crate::offset::Encoding,
) {
    walk_preorder(root, |node| {
        if (node.kind() == "assignment" || node.kind() == "annotated_assignment")
            && let Some(decl) = try_extract_env_decl(ctx, node, enc)
        {
            env_names.push(decl.var_name.clone());
            facts.template_envs.push(decl);
        }
        true
    });
}

fn try_extract_env_decl(
    ctx: &Ctx<'_, '_>,
    assign: Node<'_>,
    enc: crate::offset::Encoding,
) -> Option<TemplateEnvDecl> {
    let src = ctx.src;
    let left = assign.child_by_field_name("left")?;
    if left.kind() != "identifier" {
        return None;
    }
    let var_name = node_text(src, left).to_owned();

    let right = assign.child_by_field_name("right")?;
    if right.kind() != "call" {
        return None;
    }

    let func = right.child_by_field_name("function")?;
    let ctor_name = match func.kind() {
        "identifier" => node_text(src, func),
        "attribute" => {
            let attr = func
                .child_by_field_name("attribute")
                .map(|n| node_text(src, n))?;
            // For attribute access, only accept jinja2.Environment — bare `Environment`
            // (from `from jinja2 import Environment`) is handled by the identifier arm.
            // Any other X.Environment (e.g., SQLAlchemy) must not be treated as a template env.
            if attr == "Environment" {
                let obj = func
                    .child_by_field_name("object")
                    .map(|n| node_text(src, n))
                    .unwrap_or("");
                if obj != "jinja2" {
                    return None;
                }
            }
            attr
        }
        _ => return None,
    };
    if !ENV_CTORS.contains(&ctor_name) {
        return None;
    }

    let args = right.child_by_field_name("arguments")?;
    let mut dir_exprs: Vec<TemplateDir> = vec![];
    if ctor_name == "Environment" {
        // The loader decides where templates come from; no loader → nothing provable.
        match kwarg(ctx, args, "loader") {
            Some(loader) => loader_dirs(ctx, loader, 0, &mut dir_exprs),
            None => dir_exprs.push(TemplateDir::Unresolved),
        }
    } else {
        // Jinja2Templates: `directory=` kwarg or first positional.
        match kwarg(ctx, args, "directory").or_else(|| positional_args(args).first().copied()) {
            Some(dir) => path_arg_dirs(ctx, dir, &mut dir_exprs),
            None => dir_exprs.push(TemplateDir::Unresolved),
        }
    }

    Some(TemplateEnvDecl {
        var_name,
        dir_exprs,
        range: range_from_node(left, src, enc),
    })
}

// ── Pass 2: template reference calls ─────────────────────────────────────────

fn collect_template_refs(
    src: &[u8],
    root: Node<'_>,
    env_names: &[String],
    facts: &mut FileFacts,
    enc: crate::offset::Encoding,
) {
    walk_preorder(root, |node| {
        if node.kind() == "call"
            && let Some(tpl) = try_extract_template_ref(src, node, env_names, enc)
        {
            facts.templates.push(tpl);
        }
        true
    });
}

fn try_extract_template_ref(
    src: &[u8],
    call: Node<'_>,
    env_names: &[String],
    enc: crate::offset::Encoding,
) -> Option<TemplateRef> {
    let callee = call.child_by_field_name("function")?;
    if callee.kind() != "attribute" {
        return None;
    }
    let obj = callee.child_by_field_name("object")?;
    let method = callee.child_by_field_name("attribute")?;

    if obj.kind() != "identifier" {
        return None;
    }
    let obj_name = node_text(src, obj);
    let method_name = node_text(src, method);

    if !TEMPLATE_METHODS.contains(&method_name) {
        return None;
    }
    // P4: only fire when receiver is a proven env binding in this file.
    if !env_names.iter().any(|n| n == obj_name) {
        return None;
    }

    let args = call.child_by_field_name("arguments")?;
    let (path, string_range) = extract_template_name(src, args, enc)?;

    Some(TemplateRef {
        path,
        range: string_range,
        env_var: Some(obj_name.to_owned()),
    })
}

/// Extract the template name string from a call's argument list.
///
/// Priority:
/// 1. `name=` keyword argument (explicit, always wins)
/// 2. First string literal in the positional args — handles both argument orders:
///    - legacy  `TemplateResponse("name.html", context)` → "name.html" is arg 0
///    - modern  `TemplateResponse(request, "name.html")` → request is not a string, "name.html" is arg 1
fn extract_template_name(
    src: &[u8],
    args: Node<'_>,
    enc: crate::offset::Encoding,
) -> Option<(String, Range)> {
    // Check for `name=` kwarg first.
    let mut cursor = args.walk();
    for child in args.children(&mut cursor) {
        if child.kind() == "keyword_argument" {
            let key = child.child(0).map(|n| node_text(src, n)).unwrap_or("");
            if key == "name"
                && let Some(val) = child.child(2)
                && val.kind() == "string"
            {
                return Some((unquote(node_text(src, val)), range_from_node(val, src, enc)));
            }
        }
    }

    // First positional string literal.
    let mut cursor = args.walk();
    for child in args.children(&mut cursor) {
        match child.kind() {
            "(" | ")" | "," => continue,
            "keyword_argument" | "dictionary_splat_argument" | "list_splat_argument" => break,
            "string" => {
                return Some((
                    unquote(node_text(src, child)),
                    range_from_node(child, src, enc),
                ));
            }
            _ => {}
        }
    }
    None
}

// ── Shared helpers ────────────────────────────────────────────────────────────

fn node_text<'a>(src: &'a [u8], node: Node<'_>) -> &'a str {
    node.utf8_text(src).unwrap_or("")
}

// ── Unit tests ────────────────────────────────────────────────────────────────

// ── Template file lexical scan (REQ-TPL-06) ───────────────────────────────────

/// Lexically scan a template file (HTML/Jinja) for `url_for(` / `url_path_for(` sites.
/// This is deliberately a narrow text scan, not a Jinja parse — we only need these islands.
/// Test helper: positions are UTF-16 based; production code uses [`scan_url_for_sites_enc`].
#[cfg(test)]
pub fn scan_url_for_sites(src: &[u8]) -> Vec<TemplateUrlForSite> {
    scan_url_for_sites_enc(src, crate::offset::Encoding::Utf16)
}

/// Like [`scan_url_for_sites`], with `string_range` columns in the negotiated encoding.
pub fn scan_url_for_sites_enc(src: &[u8], enc: crate::offset::Encoding) -> Vec<TemplateUrlForSite> {
    let text = match std::str::from_utf8(src) {
        Ok(s) => s,
        Err(_) => return vec![],
    };

    let offset_to_pos = |offset: usize| crate::offset::offset_to_position(src, offset, enc);

    const PATTERNS: &[&str] = &["url_for(", "url_path_for("];

    let mut sites: Vec<TemplateUrlForSite> = vec![];
    let mut search_from = 0;

    while search_from < text.len() {
        let found = PATTERNS
            .iter()
            .filter_map(|pat| {
                text[search_from..]
                    .find(pat)
                    .map(|i| (search_from + i, *pat))
            })
            .min_by_key(|(pos, _)| *pos);

        let (match_start, pat) = match found {
            Some(x) => x,
            None => break,
        };

        let args_start = match_start + pat.len();
        if let Some((name, string_range, kwarg_names)) =
            parse_call_args(text, args_start, &offset_to_pos)
        {
            sites.push(TemplateUrlForSite {
                name,
                string_range,
                kwarg_names,
            });
        }
        // Advance past the matched pattern (all ASCII) to stay on a char boundary.
        search_from = match_start + pat.len();
    }

    sites
}

/// Parse the argument list starting right after the opening `(` of a url_for call.
/// Returns `(route_name, string_range, kwarg_names)` or `None` if no string literal found.
fn parse_call_args(
    text: &str,
    args_start: usize,
    offset_to_pos: &impl Fn(usize) -> Position,
) -> Option<(String, Range, Vec<String>)> {
    let rest = &text[args_start..];
    let chars: Vec<(usize, char)> = rest.char_indices().collect();
    let mut i = 0;

    // Skip leading whitespace.
    while i < chars.len() && chars[i].1.is_whitespace() {
        i += 1;
    }

    // First non-whitespace must be a quote for the route name.
    if i >= chars.len() {
        return None;
    }
    let quote = chars[i].1;
    if quote != '\'' && quote != '"' {
        return None;
    }

    // Find the closing quote (no escape handling needed — route names are identifiers).
    let name_start_offset = args_start + chars[i].0 + quote.len_utf8();
    let mut j = i + 1;
    while j < chars.len() && chars[j].1 != quote {
        j += 1;
    }
    if j >= chars.len() {
        return None;
    }
    let name_end_offset = args_start + chars[j].0;
    let name = rest[chars[i].0 + quote.len_utf8()..chars[j].0].to_owned();

    let string_range = Range {
        start: offset_to_pos(name_start_offset),
        end: offset_to_pos(name_end_offset),
    };

    // Collect kwarg names after the route name string.
    // Start byte is past the closing quote character.
    let kwarg_names = collect_kwarg_names(rest, chars[j].0 + quote.len_utf8());

    Some((name, string_range, kwarg_names))
}

/// Scan the remaining argument text for `ident=` patterns (kwarg names).
/// `start_byte` is the byte offset in `rest` to begin from (just past the closing route-name quote).
fn collect_kwarg_names(rest: &str, start_byte: usize) -> Vec<String> {
    let mut names: Vec<String> = vec![];
    let slice = &rest[start_byte..];

    // Find the closing ')' to bound the scan (first unbalanced one).
    let mut depth = 1i32;
    let mut end_byte = slice.len();
    for (bi, ch) in slice.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    end_byte = bi;
                    break;
                }
            }
            _ => {}
        }
    }
    let args_text = &slice[..end_byte];

    // Extract `word=` patterns that aren't inside nested parens/brackets.
    let mut depth = 0i32;
    let mut word_start: Option<usize> = None;
    let bytes = args_text.as_bytes();
    let mut bi = 0;
    while bi < bytes.len() {
        let b = bytes[bi];
        match b {
            b'(' | b'[' | b'{' => {
                depth += 1;
                word_start = None;
                bi += 1;
            }
            b')' | b']' | b'}' => {
                depth -= 1;
                word_start = None;
                bi += 1;
            }
            b'=' if depth == 0 => {
                if let Some(ws) = word_start {
                    let ident = args_text[ws..bi].trim();
                    if !ident.is_empty() && ident.chars().all(|c| c.is_alphanumeric() || c == '_') {
                        names.push(ident.to_owned());
                    }
                }
                word_start = None;
                bi += 1;
            }
            b if b.is_ascii_alphanumeric() || b == b'_' => {
                if word_start.is_none() {
                    word_start = Some(bi);
                }
                bi += 1;
            }
            _ => {
                word_start = None;
                bi += 1;
            }
        }
    }

    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parsing::parse_file;
    use tower_lsp_server::ls_types::Uri;

    // ── Template url_for lexical scan tests ──────────────────────────────────

    fn scan(src: &str) -> Vec<TemplateUrlForSite> {
        scan_url_for_sites(src.as_bytes())
    }

    #[test]
    fn url_for_single_quotes() {
        let sites = scan(r#"{{ url_for('list_books') }}"#);
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0].name, "list_books");
        assert!(sites[0].kwarg_names.is_empty());
    }

    #[test]
    fn url_for_double_quotes() {
        let sites = scan(r#"{{ url_for("list_books") }}"#);
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0].name, "list_books");
    }

    #[test]
    fn url_path_for_recognized() {
        let sites = scan(r#"{{ url_path_for('get_book', book_id=1) }}"#);
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0].name, "get_book");
    }

    #[test]
    fn kwarg_names_extracted() {
        let sites = scan(r#"{{ url_for('get_book', book_id=book.id) }}"#);
        assert_eq!(sites[0].kwarg_names, vec!["book_id"]);
    }

    #[test]
    fn multiple_kwargs() {
        let sites = scan(r#"{{ url_for('route', a=x, b=y) }}"#);
        assert_eq!(sites[0].kwarg_names, vec!["a", "b"]);
    }

    #[test]
    fn multiple_url_for_in_file() {
        let sites = scan("{{ url_for('home') }}\n{{ url_for('detail', pk=1) }}");
        assert_eq!(sites.len(), 2);
        assert_eq!(sites[0].name, "home");
        assert_eq!(sites[1].name, "detail");
    }

    #[test]
    fn url_for_without_string_first_arg_ignored() {
        let sites = scan(r#"{{ url_for(name_var) }}"#);
        assert_eq!(sites.len(), 0);
    }

    #[test]
    fn string_range_line_and_col() {
        // "url_for('home')" — 'home' starts at col 9 (after `url_for('`)
        let sites = scan("{{ url_for('home') }}");
        assert_eq!(sites[0].string_range.start.line, 0);
        // offset: "{{ url_for('" = 12 bytes → col 12
        assert_eq!(sites[0].string_range.start.character, 12);
        // 'home' is 4 chars, ends at col 16
        assert_eq!(sites[0].string_range.end.character, 16);
    }

    #[test]
    fn string_range_second_line() {
        let src = "{% block %}\n{{ url_for('about') }}";
        let sites = scan(src);
        assert_eq!(sites[0].string_range.start.line, 1);
    }

    #[test]
    fn kwarg_nested_call_parens_not_confused() {
        // `id=get_id()` — the inner `()` must not close the outer scan early.
        let sites = scan(r#"{{ url_for('route', id=get_id(), q=compute(a=1)) }}"#);
        assert_eq!(sites[0].kwarg_names, vec!["id", "q"]);
        // `a=1` inside `compute(...)` is at depth 1 so it must be skipped.
    }

    #[test]
    fn request_url_for_not_matched() {
        // `request.url_for(` — the pattern `url_for(` appears inside but with `request.` prefix.
        // This is fine: we deliberately match ANY `url_for(` occurrence including through
        // `request.url_for(`. The Python-side url_for scanner already handles those in .py files.
        let sites = scan(r#"{{ request.url_for('home') }}"#);
        assert_eq!(
            sites.len(),
            1,
            "request.url_for( contains url_for( so it IS matched"
        );
        assert_eq!(sites[0].name, "home");
    }

    fn uri() -> Uri {
        "file:///a/b/c/d/pages.py".parse().unwrap()
    }

    fn run(src: &str) -> FileFacts {
        let bytes = src.as_bytes();
        let tree = parse_file(bytes);
        let mut facts = FileFacts::new(uri());
        extract(bytes, &tree, &mut facts, crate::offset::Encoding::Utf8);
        facts
    }

    // ── Env declaration tests ─────────────────────────────────────────────────

    #[test]
    fn jinja2templates_decl_extracted() {
        let facts = run(r#"
from fastapi.templating import Jinja2Templates
templates = Jinja2Templates(directory="templates")
"#);
        assert_eq!(facts.template_envs.len(), 1);
        assert_eq!(facts.template_envs[0].var_name, "templates");
        assert_eq!(
            facts.template_envs[0].dir_exprs,
            vec![TemplateDir::Literal("templates".into())]
        );
    }

    #[test]
    fn jinja2_environment_decl_extracted() {
        let facts = run(r#"
import jinja2
env = jinja2.Environment(loader=jinja2.FileSystemLoader("tmpl"))
"#);
        assert_eq!(facts.template_envs.len(), 1);
        assert_eq!(facts.template_envs[0].var_name, "env");
    }

    #[test]
    fn jinja2templates_positional_directory() {
        let facts = run(r#"
templates = Jinja2Templates("app/templates")
"#);
        assert_eq!(
            facts.template_envs[0].dir_exprs,
            vec![TemplateDir::Literal("app/templates".into())]
        );
    }

    // ── TemplateResponse tests ────────────────────────────────────────────────

    #[test]
    fn template_response_legacy_order() {
        let facts = run(r#"
templates = Jinja2Templates(directory="templates")
def index():
    return templates.TemplateResponse("index.html", {"request": request})
"#);
        assert_eq!(facts.templates.len(), 1);
        assert_eq!(facts.templates[0].path, "index.html");
    }

    #[test]
    fn template_response_modern_order() {
        let facts = run(r#"
templates = Jinja2Templates(directory="templates")
def index(request: Request):
    return templates.TemplateResponse(request, "index.html")
"#);
        assert_eq!(facts.templates.len(), 1);
        assert_eq!(facts.templates[0].path, "index.html");
    }

    #[test]
    fn template_response_name_kwarg() {
        let facts = run(r#"
templates = Jinja2Templates(directory="templates")
def index(request: Request):
    return templates.TemplateResponse(request=request, name="book_list.html")
"#);
        assert_eq!(facts.templates.len(), 1);
        assert_eq!(facts.templates[0].path, "book_list.html");
    }

    #[test]
    fn get_template_call() {
        let facts = run(r#"
templates = Jinja2Templates(directory="templates")
tpl = templates.get_template("email/welcome.html")
"#);
        assert_eq!(facts.templates.len(), 1);
        assert_eq!(facts.templates[0].path, "email/welcome.html");
    }

    // ── P4 guard tests ────────────────────────────────────────────────────────

    #[test]
    fn unbound_template_response_ignored() {
        let facts = run(r#"
def index():
    return something.TemplateResponse("index.html", {})
"#);
        assert_eq!(
            facts.templates.len(),
            0,
            "must not fire when receiver is not a known env"
        );
    }

    #[test]
    fn variable_template_name_ignored() {
        let facts = run(r#"
templates = Jinja2Templates(directory="templates")
def index():
    name = get_template_name()
    return templates.TemplateResponse(request, name)
"#);
        assert_eq!(
            facts.templates.len(),
            0,
            "non-literal template name must be skipped (P4)"
        );
    }

    #[test]
    fn annotated_assignment_env_decl() {
        let facts = run(r#"
from fastapi.templating import Jinja2Templates
templates: Jinja2Templates = Jinja2Templates(directory="templates")
"#);
        assert_eq!(
            facts.template_envs.len(),
            1,
            "annotated_assignment must be recognized"
        );
        assert_eq!(facts.template_envs[0].var_name, "templates");
    }

    #[test]
    fn list_directory_arg() {
        let facts = run(r#"
templates = Jinja2Templates(directory=["tmpl1", "tmpl2"])
"#);
        assert_eq!(
            facts.template_envs[0].dir_exprs,
            vec![
                TemplateDir::Literal("tmpl1".into()),
                TemplateDir::Literal("tmpl2".into())
            ]
        );
    }

    fn dirs(src: &str) -> Vec<TemplateDir> {
        run(src).template_envs[0].dir_exprs.clone()
    }

    fn rel(s: &str) -> TemplateDir {
        TemplateDir::FileRelative(s.into())
    }

    #[test]
    fn environment_file_system_loader_with_computed_constant() {
        let d = dirs(
            r#"
import jinja2
from pathlib import Path
TEMPLATES_DIR = Path(__file__).parents[3] / 'resources' / 'templates' / 'fin_docs'
jinja = jinja2.Environment(loader=jinja2.FileSystemLoader(TEMPLATES_DIR), autoescape=True)
"#,
        );
        assert_eq!(d, vec![rel("../../../resources/templates/fin_docs")]);
    }

    #[test]
    fn parent_chains_and_os_path_forms() {
        assert_eq!(
            dirs("env = Jinja2Templates(directory=Path(__file__).resolve().parent / 't')"),
            vec![rel("t")]
        );
        assert_eq!(
            dirs("env = Jinja2Templates(directory=Path(__file__).parent.parent)"),
            vec![rel("..")]
        );
        assert_eq!(
            dirs("env = Jinja2Templates(directory=os.path.join(os.path.dirname(__file__), 'tpl'))"),
            vec![rel("tpl")]
        );
        assert_eq!(
            dirs("B = Path(__file__).parent\nenv = Jinja2Templates(directory=str(B / 'x'))"),
            vec![rel("x")]
        );
    }

    #[test]
    fn file_system_loader_list_and_literal() {
        assert_eq!(
            dirs("env = jinja2.Environment(loader=jinja2.FileSystemLoader(['a', 'b/c']))"),
            vec![
                TemplateDir::Literal("a".into()),
                TemplateDir::Literal("b/c".into())
            ]
        );
        assert_eq!(
            dirs("env = Environment(loader=FileSystemLoader('tpl'))"),
            vec![TemplateDir::Literal("tpl".into())]
        );
    }

    #[test]
    fn choice_loader_flattens_and_unresolvable_loaders_are_unresolved() {
        assert_eq!(
            dirs(
                "env = Environment(loader=ChoiceLoader([FileSystemLoader('a'), FileSystemLoader(Path(__file__).parent)]))"
            ),
            vec![TemplateDir::Literal("a".into()), rel("")]
        );
        assert!(
            !run("env = Environment(loader=PackageLoader('app'))").template_envs[0].dirs_resolved()
        );
        assert!(!run("env = Environment(loader=DictLoader({}))").template_envs[0].dirs_resolved());
        assert!(
            !run("env = Environment(loader=ChoiceLoader([FileSystemLoader('a'), DictLoader({})]))")
                .template_envs[0]
                .dirs_resolved()
        );
        assert!(
            !run("env = Environment(loader=FileSystemLoader(os.environ['T']))").template_envs[0]
                .dirs_resolved()
        );
        assert!(!run("env = Environment()").template_envs[0].dirs_resolved());
    }

    #[test]
    fn template_ref_records_env_var() {
        let facts = run("env = Environment()\nenv.get_template('a.html')");
        assert_eq!(facts.templates[0].env_var.as_deref(), Some("env"));
    }

    #[test]
    fn bare_environment_import_accepted() {
        let facts = run(r#"
from jinja2 import Environment
env = Environment(loader=None)
"#);
        assert_eq!(facts.template_envs.len(), 1);
        assert_eq!(facts.template_envs[0].var_name, "env");
    }

    #[test]
    fn non_jinja2_environment_rejected() {
        // SQLAlchemy or other X.Environment must not be treated as a template env.
        let facts = run(r#"
import sqlalchemy
env = sqlalchemy.Environment()
"#);
        assert_eq!(
            facts.template_envs.len(),
            0,
            "X.Environment where X != jinja2 must be rejected"
        );
    }

    #[test]
    fn chained_call_receiver_rejected() {
        let facts = run(r#"
templates = Jinja2Templates(directory="templates")
def index():
    return get_templates().TemplateResponse(request, "index.html")
"#);
        assert_eq!(
            facts.templates.len(),
            0,
            "non-identifier receiver must be rejected"
        );
    }

    #[test]
    fn no_positional_string_returns_none() {
        let facts = run(r#"
templates = Jinja2Templates(directory="templates")
def index(request: Request):
    return templates.TemplateResponse(context=ctx)
"#);
        assert_eq!(facts.templates.len(), 0, "no string arg → no template ref");
    }

    #[test]
    fn multiple_template_refs_in_file() {
        let facts = run(r#"
templates = Jinja2Templates(directory="templates")
def list_books():
    return templates.TemplateResponse(request, "book_list.html")
def detail(pk: int):
    return templates.TemplateResponse(request, "book_detail.html")
"#);
        assert_eq!(facts.templates.len(), 2);
        let paths: Vec<&str> = facts.templates.iter().map(|t| t.path.as_str()).collect();
        assert!(paths.contains(&"book_list.html"));
        assert!(paths.contains(&"book_detail.html"));
    }

    #[test]
    fn string_range_is_encoding_aware_on_non_ascii_line() {
        use crate::offset::Encoding;
        // `é` is 2 UTF-8 bytes / 1 UTF-16 unit; `😀` is 4 bytes / 2 units.
        let head = "<p>é😀</p>{{ url_for(";
        let src = format!("{head}'home') }}");
        for (enc, expected) in [
            (Encoding::Utf8, head.len()),
            (Encoding::Utf16, head.encode_utf16().count()),
        ] {
            let sites = scan_url_for_sites_enc(src.as_bytes(), enc);
            assert_eq!(sites.len(), 1);
            // content starts after the opening quote
            assert_eq!(
                sites[0].string_range.start.character,
                expected as u32 + 1,
                "{enc:?}"
            );
        }
    }

    #[test]
    fn parents_past_the_filesystem_root_is_unresolved() {
        // The file's directory is /a/b/c/d: parents[4] is `/`, parents[5] does not exist.
        assert_eq!(
            dirs("env = Jinja2Templates(directory=Path(__file__).parents[3])"),
            vec![rel("../../..")]
        );
        for n in ["5", "15", "100000", "99999999999999999999"] {
            assert_eq!(
                dirs(&format!(
                    "env = Jinja2Templates(directory=Path(__file__).parents[{n}] / 'x')"
                )),
                vec![TemplateDir::Unresolved],
                "parents[{n}]"
            );
        }
        assert_eq!(
            dirs("env = Jinja2Templates(directory=Path('/').parent / 'x')"),
            vec![TemplateDir::Unresolved]
        );
        assert_eq!(
            dirs("env = Jinja2Templates(directory=os.path.dirname(os.path.dirname('/')))"),
            vec![TemplateDir::Unresolved]
        );
    }

    #[test]
    fn reassigned_or_conditional_constants_are_unresolved() {
        let unresolved = vec![TemplateDir::Unresolved];
        assert_eq!(
            dirs("ROOT = 'a'\nROOT = 'b'\nenv = Jinja2Templates(directory=ROOT)"),
            unresolved
        );
        assert_eq!(
            dirs("ROOT = 'a'\nif DEBUG:\n    ROOT = 'b'\nenv = Jinja2Templates(directory=ROOT)"),
            unresolved
        );
        assert_eq!(
            dirs(
                "try:\n    ROOT = 'a'\nexcept ImportError:\n    ROOT = 'b'\nenv = Jinja2Templates(directory=ROOT)"
            ),
            unresolved
        );
        assert_eq!(
            dirs("ROOT = 'a'\nROOT += 'b'\nenv = Jinja2Templates(directory=ROOT)"),
            unresolved
        );
        // A single assignment, and a different name assigned in a branch, stay resolved.
        assert_eq!(
            dirs("ROOT = 'a'\nif DEBUG:\n    OTHER = 'b'\nenv = Jinja2Templates(directory=ROOT)"),
            vec![TemplateDir::Literal("a".into())]
        );
    }
}
