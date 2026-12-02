use std::collections::HashMap;

use tower_lsp_server::ls_types::{Range, Uri};
use tree_sitter::{Node, Tree};

use super::unquote;
use crate::offset::{Encoding, offset_to_position};
use crate::state::{
    AppDecl, ClassStrAttrs, FileFacts, IncludeCall, Method, ParamInsert, ParamMarker, PendingDecl,
    PrefixPart, PrefixValue, RouteFact, RouterDecl, ViewResponseFact, range_from_node,
};

const ROUTE_METHODS: &[&str] = &[
    "get",
    "post",
    "put",
    "delete",
    "patch",
    "options",
    "head",
    "trace",
    "websocket",
    "websocket_route",
    "api_route",
];

pub(crate) const APP_CTORS: &[&str] = &["FastAPI", "Starlette"];
pub(crate) const ROUTER_CTORS: &[&str] = &["APIRouter"];
/// Top-level modules whose app/router classes are known without looking at the workspace.
const LIBRARY_MODULES: &[&str] = &["fastapi", "starlette", "fastapi_utils"];

/// What an assignment's callee builds, as far as this file can tell.
enum DeclKind {
    Known {
        is_app: bool,
        direct: bool,
    },
    /// An imported class or factory; resolved by the linker (`FileFacts::pending_decls`).
    Imported,
}

/// `Some(is_app)` when a function's source builds an app or a router (a factory).
fn def_ctor_kind(text: &str) -> Option<bool> {
    if text.contains("FastAPI(") || text.contains("Starlette(") {
        Some(true)
    } else if text.contains("APIRouter(") {
        Some(false)
    } else {
        None
    }
}

/// Parameter default markers that move a handler parameter out of the path.
const MARKER_KINDS: &[&str] = &["Query", "Body", "Header", "Cookie", "Form", "File"];

/// Receiver names that are test doubles, never apps or routers (`@mock.patch(...)`).
const MOCK_ROOTS: &[&str] = &["mock", "mocker", "monkeypatch", "unittest", "pytest"];
/// Top-level modules whose imports are test doubles.
const MOCK_MODULES: &[&str] = &["unittest", "mock", "pytest"];

/// Maximum nesting of `routes=` lists followed through names and `Mount`s.
const MAX_ROUTE_LIST_DEPTH: usize = 8;

pub fn extract(src: &[u8], tree: &Tree, uri: &Uri, enc: Encoding) -> FileFacts {
    let root = tree.root_node();

    // First pass: per-scope bindings (constants, instances, route lists), imports,
    // known apps/routers and function/class definitions.
    let mut tables = Tables::default();
    tables.scopes.entry(root.id()).or_default();
    tables.collect(src, root, root.id(), 0);

    // Second pass: extract facts
    let mut extractor = Extractor {
        src,
        enc,
        t: tables,
        facts: FileFacts::new(uri.clone()),
        frames: vec![Frame {
            id: root.id(),
            class: false,
            name: None,
        }],
        depth: 0,
        ast_depth: 0,
    };
    extractor.walk(root);
    extractor.facts.module_consts = extractor
        .t
        .scopes
        .get(&root.id())
        .into_iter()
        .flatten()
        .filter_map(|(name, b)| match b {
            Binding::Const(s) => Some((name.clone(), s.clone())),
            _ => None,
        })
        .collect();
    extractor.facts.module_instances = extractor
        .t
        .scopes
        .get(&root.id())
        .into_iter()
        .flatten()
        .filter_map(|(name, b)| match b {
            Binding::Instance(class) => Some((name.clone(), class.clone())),
            _ => None,
        })
        .collect();
    extractor.facts.class_str_attrs = extractor.class_str_attrs();
    extractor.facts.ctor_defs = extractor.ctor_defs(root);
    extractor.facts.dunder_all = dunder_all(src, root);
    extractor.facts
}

// ── First pass: scope tables ──────────────────────────────────────────────────

/// What a name is bound to in one scope. A name assigned more than once, or to anything
/// not modelled here, is [`Binding::Other`], so it never resolves.
#[derive(Clone)]
enum Binding<'t> {
    /// Assigned exactly once to a plain (non-f) string literal.
    Const(String),
    /// Assigned exactly once to a call `Class(...)`; holds the class name.
    Instance(String),
    /// Assigned exactly once to a list literal (e.g. a Starlette `routes` table).
    List(Node<'t>),
    Other,
}

/// What an import statement binds a local name to.
struct ImportRef {
    /// Module path (`from <module> import x`, `import <module> [as x]`).
    module: String,
    /// Symbol imported by `from <module> import <original> [as x]`; `None` for `import`.
    original: Option<String>,
}

#[derive(Default)]
struct Tables<'t> {
    /// Bindings per scope node id (module, function or class definition).
    scopes: HashMap<usize, HashMap<String, Binding<'t>>>,
    /// Class name → scope id of its body; `None` when the name is defined more than once.
    classes: HashMap<String, Option<usize>>,
    /// Function/class name → definition; `None` when the name is defined more than once.
    defs: HashMap<String, Option<Node<'t>>>,
    /// Per scope node id: local name → what an import there binds it to.
    imports: HashMap<usize, HashMap<String, ImportRef>>,
    /// Class name → names of its base classes (last dotted segment); `None` when the class
    /// is defined more than once.
    class_bases: HashMap<String, Option<Vec<String>>>,
}

impl<'t> Tables<'t> {
    fn bind(&mut self, scope: usize, name: &str, binding: Binding<'t>) {
        use std::collections::hash_map::Entry;
        match self.scopes.entry(scope).or_default().entry(name.to_owned()) {
            Entry::Occupied(mut e) => {
                e.insert(Binding::Other);
            }
            Entry::Vacant(e) => {
                e.insert(binding);
            }
        }
    }

    fn bind_targets(&mut self, src: &[u8], target: Node<'t>, scope: usize, depth: usize) {
        if depth > crate::parsing::MAX_AST_DEPTH {
            return;
        }
        match target.kind() {
            "identifier" => self.bind(scope, node_text(src, target), Binding::Other),
            "pattern_list" | "tuple_pattern" | "list_pattern" | "list_splat_pattern" => {
                let mut cursor = target.walk();
                for child in target.named_children(&mut cursor) {
                    self.bind_targets(src, child, scope, depth + 1);
                }
            }
            _ => {}
        }
    }

    fn note_def(&mut self, src: &[u8], def: Node<'t>) {
        if let Some(name) = def.child_by_field_name("name") {
            self.defs
                .entry(node_text(src, name).to_owned())
                .and_modify(|e| *e = None)
                .or_insert(Some(def));
        }
    }

    fn collect(&mut self, src: &[u8], node: Node<'t>, scope: usize, depth: usize) {
        if depth > crate::parsing::MAX_AST_DEPTH {
            return;
        }
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            match child.kind() {
                "function_definition" | "async_function_definition" => {
                    self.note_def(src, child);
                    if let Some(name) = child.child_by_field_name("name") {
                        self.bind(scope, node_text(src, name), Binding::Other);
                    }
                    self.scopes.entry(child.id()).or_default();
                    if let Some(params) = child.child_by_field_name("parameters") {
                        let mut pc = params.walk();
                        for param in params.named_children(&mut pc) {
                            if let Some(name) = param_name(src, param) {
                                self.bind(child.id(), name, Binding::Other);
                            }
                        }
                    }
                    self.collect(src, child, child.id(), depth + 1);
                }
                "class_definition" => {
                    self.note_def(src, child);
                    if let Some(name) = child.child_by_field_name("name") {
                        let name = node_text(src, name);
                        self.bind(scope, name, Binding::Other);
                        self.classes
                            .entry(name.to_owned())
                            .and_modify(|e| *e = None)
                            .or_insert(Some(child.id()));
                        let bases = class_base_names(src, child);
                        self.class_bases
                            .entry(name.to_owned())
                            .and_modify(|e| *e = None)
                            .or_insert(Some(bases));
                    }
                    self.scopes.entry(child.id()).or_default();
                    self.collect(src, child, child.id(), depth + 1);
                }
                "assignment" => {
                    self.collect_assignment(src, child, scope);
                    self.collect(src, child, scope, depth + 1);
                }
                "augmented_assignment" => {
                    if let Some(left) = child.child_by_field_name("left") {
                        self.bind_targets(src, left, scope, 0);
                    }
                }
                "for_statement" => {
                    if let Some(left) = child.child_by_field_name("left") {
                        self.bind_targets(src, left, scope, 0);
                    }
                    self.collect(src, child, scope, depth + 1);
                }
                "import_statement" | "import_from_statement" => {
                    self.collect_import(src, child, scope);
                }
                "lambda" => {}
                _ => self.collect(src, child, scope, depth + 1),
            }
        }
    }

    fn collect_assignment(&mut self, src: &[u8], assign: Node<'t>, scope: usize) {
        let Some(left) = assign.child_by_field_name("left") else {
            return;
        };
        let Some(right) = assign.child_by_field_name("right") else {
            return; // bare annotation `x: int` binds nothing
        };
        if left.kind() == "identifier" {
            let binding = match right.kind() {
                "string" | "concatenated_string" => {
                    string_value(src, right).map_or(Binding::Other, Binding::Const)
                }
                "list" => Binding::List(right),
                "call" => field_default(src, right)
                    .map(Binding::Const)
                    .or_else(|| callee_name(src, right).map(|c| Binding::Instance(c.to_owned())))
                    .unwrap_or(Binding::Other),
                _ => Binding::Other,
            };
            self.bind(scope, node_text(src, left), binding);
        } else {
            self.bind_targets(src, left, scope, 0);
        }
    }

    fn collect_import(&mut self, src: &[u8], node: Node<'t>, scope: usize) {
        let from_module = (node.kind() == "import_from_statement")
            .then(|| node.child_by_field_name("module_name"))
            .flatten()
            .map(|n| node_text(src, n));
        let mut cursor = node.walk();
        for name in node.children_by_field_name("name", &mut cursor) {
            let (local, path, original) = match name.kind() {
                "aliased_import" => {
                    let (Some(real), Some(alias)) = (
                        name.child_by_field_name("name"),
                        name.child_by_field_name("alias"),
                    ) else {
                        continue;
                    };
                    (
                        node_text(src, alias),
                        from_module.unwrap_or_else(|| node_text(src, real)),
                        from_module.map(|_| node_text(src, real)),
                    )
                }
                _ => {
                    let text = node_text(src, name);
                    match from_module {
                        Some(module) => (text, module, Some(text)),
                        None => (text.split('.').next().unwrap_or(text), text, None),
                    }
                }
            };
            self.imports.entry(scope).or_default().insert(
                local.to_owned(),
                ImportRef {
                    module: path.to_owned(),
                    original: original.map(str::to_owned),
                },
            );
            self.bind(scope, local, Binding::Other);
        }
    }
}

/// Name bound by a function parameter node, if any.
fn param_name<'a>(src: &'a [u8], param: Node<'_>) -> Option<&'a str> {
    let first = match param.kind() {
        "identifier" => return Some(node_text(src, param)),
        "list_splat_pattern" | "dictionary_splat_pattern" => param.named_child(0)?,
        "typed_parameter" | "default_parameter" | "typed_default_parameter" => {
            let first = param.child(0)?;
            if matches!(
                first.kind(),
                "list_splat_pattern" | "dictionary_splat_pattern"
            ) {
                first.named_child(0)?
            } else {
                first
            }
        }
        _ => return None,
    };
    (first.kind() == "identifier").then(|| node_text(src, first))
}

// ── Second pass: extraction ───────────────────────────────────────────────────

struct Frame {
    id: usize,
    class: bool,
    name: Option<String>,
}

struct Extractor<'a, 't> {
    src: &'a [u8],
    enc: Encoding,
    t: Tables<'t>,
    facts: FileFacts,
    frames: Vec<Frame>,
    /// Current nesting of `routes=` lists (guards against self-referencing tables).
    depth: usize,
    /// Nesting of `walk`/`recurse`; subtrees deeper than `MAX_AST_DEPTH` are skipped.
    ast_depth: usize,
}

/// Handler function (or endpoint) a route is anchored on.
struct Handler {
    name: String,
    range: Range,
    block_range: Range,
    /// Signature of the handler; `None` when the definition is not in this file.
    sig: Option<HandlerSig>,
}

impl Handler {
    fn apply(&self, route: &mut RouteFact) {
        route.handler_name = self.name.clone();
        route.handler_range = self.range;
        route.block_range = self.block_range;
        if let Some(sig) = &self.sig {
            route.handler_params = sig.names.clone();
            route.handler_param_ranges = sig.ranges.clone();
            route.param_insert = sig.insert.clone();
            route.handler_has_splat_args = sig.has_splat;
            route.param_markers = sig.markers.clone();
            route.handler_params_known = true;
        }
    }
}

impl<'a, 't> Extractor<'a, 't> {
    // ── Scope-aware lookups ──────────────────────────────────────────────────

    /// Enclosing function name, qualified with the classes around it (`Class.method`); the
    /// class chain for a class body at module level; `None` at module level.
    fn scope_name(&self) -> Option<String> {
        let frames: Vec<(bool, Option<&str>)> = self
            .frames
            .iter()
            .map(|f| (f.class, f.name.as_deref()))
            .collect();
        crate::state::scope_of(&frames)
    }

    /// What the innermost import of `name` visible here binds it to. Class bodies are only
    /// visible from their own level.
    fn import_of(&self, name: &str) -> Option<&ImportRef> {
        let last = self.frames.len().checked_sub(1)?;
        self.frames
            .iter()
            .enumerate()
            .rev()
            .filter(|(i, f)| !f.class || *i == last)
            .find_map(|(_, f)| self.t.imports.get(&f.id).and_then(|m| m.get(name)))
    }

    /// Innermost binding of `name`. Class bodies are only visible from their own level.
    fn lookup(&self, name: &str) -> Option<&Binding<'t>> {
        let last = self.frames.len().checked_sub(1)?;
        self.frames
            .iter()
            .enumerate()
            .rev()
            .filter(|(i, f)| !f.class || *i == last)
            .find_map(|(_, f)| self.t.scopes.get(&f.id).and_then(|m| m.get(name)))
    }

    /// `settings.X` where `settings = Settings()` (or `Settings.X`) and `Settings` is a class of
    /// this file whose attribute `X` is assigned exactly once to a string literal.
    fn resolve_attr(&self, node: Node<'_>) -> Option<String> {
        if node.kind() != "attribute" {
            return None;
        }
        let obj = node.child_by_field_name("object")?;
        if obj.kind() != "identifier" {
            return None;
        }
        let attr = node_text(self.src, node.child_by_field_name("attribute")?);
        let obj_name = node_text(self.src, obj);
        let class = match self.lookup(obj_name) {
            Some(Binding::Instance(class)) => class.as_str(),
            Some(Binding::Other) if self.t.classes.contains_key(obj_name) => obj_name,
            _ => return None,
        };
        let scope = (*self.t.classes.get(class)?)?;
        match self.t.scopes.get(&scope)?.get(attr)? {
            Binding::Const(s) => Some(s.clone()),
            _ => None,
        }
    }

    /// String value of an expression made of literals, once-assigned constants, settings
    /// attributes, `+` concatenations and f-strings over those. `None` as soon as one piece
    /// is not statically known in this file.
    fn resolve_str(&self, node: Node<'_>) -> Option<String> {
        let mut parts = Vec::new();
        self.pieces(node, &mut parts, 0)?;
        let mut s = String::new();
        for part in parts {
            match part {
                PrefixPart::Lit(l) => s.push_str(&l),
                PrefixPart::Name(_) => return None,
            }
        }
        Some(s)
    }

    /// The pieces of a prefix expression that names an imported constant, for the linker
    /// to fold across files. `None` when every piece is known here or one is hopeless.
    fn prefix_parts(&self, node: Node<'_>) -> Option<Vec<PrefixPart>> {
        let mut parts = Vec::new();
        self.pieces(node, &mut parts, 0)?;
        parts
            .iter()
            .any(|p| matches!(p, PrefixPart::Name(_)))
            .then_some(parts)
    }

    /// Split a string expression into literal text and imported-constant names.
    fn pieces(&self, node: Node<'_>, out: &mut Vec<PrefixPart>, depth: usize) -> Option<()> {
        if depth > crate::parsing::MAX_AST_DEPTH {
            return None;
        }
        match node.kind() {
            "string" => {
                let raw = node_text(self.src, node);
                if is_fstring(raw) {
                    self.fstring_pieces(node, raw, out, depth)
                } else {
                    out.push(PrefixPart::Lit(unquote(raw)));
                    Some(())
                }
            }
            "concatenated_string" => {
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    match child.kind() {
                        "comment" => {}
                        "string" => self.pieces(child, out, depth + 1)?,
                        _ => return None,
                    }
                }
                Some(())
            }
            "parenthesized_expression" => self.pieces(node.named_child(0)?, out, depth + 1),
            "binary_operator" => {
                let op = node.child_by_field_name("operator")?;
                if node_text(self.src, op) != "+" {
                    return None;
                }
                self.pieces(node.child_by_field_name("left")?, out, depth + 1)?;
                self.pieces(node.child_by_field_name("right")?, out, depth + 1)
            }
            "identifier" => {
                let name = node_text(self.src, node);
                match self.lookup(name) {
                    Some(Binding::Const(s)) => out.push(PrefixPart::Lit(s.clone())),
                    Some(Binding::Other) | None if self.import_of(name).is_some() => {
                        out.push(PrefixPart::Name(name.to_owned()));
                    }
                    _ => return None,
                }
                Some(())
            }
            "attribute" => {
                if let Some(s) = self.resolve_attr(node) {
                    out.push(PrefixPart::Lit(s));
                    return Some(());
                }
                // `consts.API_PREFIX` with `consts` an imported module.
                let text = node_text(self.src, node);
                let root = text.split('.').next().unwrap_or("");
                let dotted = text
                    .split('.')
                    .all(|s| !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || c == '_'));
                if dotted
                    && self.import_of(root).is_some()
                    && matches!(self.lookup(root), Some(Binding::Other) | None)
                {
                    out.push(PrefixPart::Name(text.to_owned()));
                    return Some(());
                }
                None
            }
            _ => None,
        }
    }

    fn fstring_pieces(
        &self,
        node: Node<'_>,
        raw: &str,
        out: &mut Vec<PrefixPart>,
        depth: usize,
    ) -> Option<()> {
        let (prefix_len, quote_len) = quote_lens(raw);
        let start = node.start_byte() + prefix_len + quote_len;
        let end = node.end_byte().checked_sub(quote_len)?;
        let mut at = start;
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            match child.kind() {
                "interpolation" => {
                    if child.child_by_field_name("type_conversion").is_some()
                        || child.child_by_field_name("format_specifier").is_some()
                    {
                        return None;
                    }
                    out.push(PrefixPart::Lit(unescape_braces(utf8_slice(
                        self.src,
                        at,
                        child.start_byte(),
                    )?)));
                    let expr = child.child_by_field_name("expression")?;
                    self.pieces(expr, out, depth + 1)?;
                    at = child.end_byte();
                }
                "escape_interpolation" => return None,
                _ => {}
            }
        }
        out.push(PrefixPart::Lit(unescape_braces(utf8_slice(
            self.src, at, end,
        )?)));
        Some(())
    }

    /// Include target as the linker binds it: `res.router` where `res = Resource()` is
    /// written `Resource().router`, the instance form the linker resolves through the class.
    fn include_target_text(&self, node: Node<'_>) -> String {
        let text = node_text(self.src, node);
        if node.kind() == "attribute"
            && let (Some(obj), Some(attr)) = (
                node.child_by_field_name("object"),
                node.child_by_field_name("attribute"),
            )
            && obj.kind() == "identifier"
            && let Some(Binding::Instance(class)) = self.lookup(node_text(self.src, obj))
            && !APP_CTORS.contains(&class.as_str())
            && !ROUTER_CTORS.contains(&class.as_str())
        {
            return format!("{class}().{}", node_text(self.src, attr));
        }
        text.to_owned()
    }

    fn prefix_value(&self, node: Node<'_>) -> PrefixValue {
        self.resolve_str(node)
            .map_or(PrefixValue::Unresolved, PrefixValue::Literal)
    }

    /// Range of a plain string literal's content (excluding prefix and quotes).
    fn literal_content_range(&self, node: Node<'_>) -> Option<Range> {
        if node.kind() != "string" {
            return None;
        }
        let raw = node_text(self.src, node);
        if is_fstring(raw) {
            return None;
        }
        let (prefix_len, quote_len) = quote_lens(raw);
        let start = node.start_byte() + prefix_len + quote_len;
        let end = node.end_byte().checked_sub(quote_len)?;
        (start <= end).then(|| Range {
            start: offset_to_position(self.src, start, self.enc),
            end: offset_to_position(self.src, end, self.enc),
        })
    }

    fn range(&self, node: Node<'_>) -> Range {
        range_from_node(node, self.src, self.enc)
    }

    // ── Receivers ────────────────────────────────────────────────────────────

    fn is_mock_receiver(&self, obj: Node<'_>) -> bool {
        let text = node_text(self.src, obj);
        let root = text.split(['.', '(']).next().unwrap_or("");
        MOCK_ROOTS.contains(&root)
            || self.import_of(root).is_some_and(|imp| {
                MOCK_MODULES.contains(&imp.module.split('.').next().unwrap_or(""))
            })
    }

    /// True when `@obj.<method>(...)` may register a route: never a test double
    /// (`@mock.patch(...)`, `@unittest.mock.patch(...)`, `@patch.object(...)`).
    fn receiver_ok(&self, obj: Node<'_>) -> bool {
        matches!(obj.kind(), "identifier" | "attribute") && !self.is_mock_receiver(obj)
    }

    // ── Walker ───────────────────────────────────────────────────────────────

    fn walk(&mut self, node: Node<'t>) {
        match node.kind() {
            "decorated_definition" => self.extract_decorated_definition(node),
            "function_definition" | "async_function_definition" => {
                let name = node
                    .child_by_field_name("name")
                    .map(|n| node_text(self.src, n).to_owned());
                self.frames.push(Frame {
                    id: node.id(),
                    class: false,
                    name,
                });
                self.recurse(node);
                self.frames.pop();
            }
            "class_definition" => {
                let name = node
                    .child_by_field_name("name")
                    .map(|n| node_text(self.src, n).to_owned());
                self.frames.push(Frame {
                    id: node.id(),
                    class: true,
                    name,
                });
                if !self.frames.iter().any(|f| !f.class && f.name.is_some())
                    && let Some(scope) = self.scope_name()
                {
                    self.facts.class_scopes.insert(scope);
                }
                self.recurse(node);
                self.frames.pop();
            }
            "assignment" => {
                self.extract_assignment(node);
                self.recurse(node);
            }
            "expression_statement" => {
                if let Some(inner) = node.child(0) {
                    self.extract_expression(inner);
                }
                self.recurse(node);
            }
            _ => self.recurse(node),
        }
    }

    fn recurse(&mut self, node: Node<'t>) {
        if self.ast_depth > crate::parsing::MAX_AST_DEPTH {
            return;
        }
        self.ast_depth += 1;
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            self.walk(child);
        }
        self.ast_depth -= 1;
    }

    // ── Decorated function: route decorators ─────────────────────────────────

    fn extract_decorated_definition(&mut self, node: Node<'t>) {
        let Some(definition) = node.child_by_field_name("definition") else {
            return;
        };
        if matches!(
            definition.kind(),
            "function_definition" | "async_function_definition"
        ) {
            self.extract_decorated_routes(node, definition);
        }
        // Factories (`@lru_cache def create_app()`) and decorated classes (`@cbv(router)`)
        // contain apps, routers, includes and routes of their own.
        self.walk(definition);
    }

    fn extract_decorated_routes(&mut self, decorated: Node<'_>, func: Node<'_>) {
        let Some(name_node) = func.child_by_field_name("name") else {
            return;
        };
        let handler = Handler {
            name: node_text(self.src, name_node).to_owned(),
            range: self.range(func),
            block_range: self.range(decorated),
            sig: Some(extract_handler_sig(self.src, func, self.enc)),
        };
        let return_annotation = extract_return_annotation(self.src, func);
        let docstring = handler_docstring(self.src, func);

        let mut routes = vec![];
        let mut cursor = decorated.walk();
        // Python applies the innermost (bottom) decorator first, so it registers first.
        let decorators: Vec<_> = decorated.children(&mut cursor).collect();
        for decorator in decorators.into_iter().rev() {
            if decorator.kind() != "decorator" {
                continue;
            }
            // decorator → '@' expr  (the expr is the second child)
            let Some(expr) = decorator.child(1) else {
                continue;
            };
            if let Some((mut route, parts)) = self.route_from_decorator(expr, &handler) {
                route.return_annotation = return_annotation.clone();
                if route.description.is_none() {
                    route.description = docstring.clone();
                }
                routes.push((route, parts));
            }
        }

        if routes.is_empty() {
            return;
        }

        self.facts.view_responses.push(ViewResponseFact {
            has_no_content_status: routes
                .iter()
                .any(|(route, _)| route.status_code == Some(204))
                || has_unconditional_no_content_status(self.src, func),
            non_none_return_ranges: extract_non_none_return_ranges(self.src, func, self.enc),
        });
        self.push_routes(routes);
    }

    /// Append routes, remembering the path pieces the linker still has to fold.
    fn push_routes(&mut self, routes: Vec<(RouteFact, Option<Vec<PrefixPart>>)>) {
        for (route, parts) in routes {
            if let Some(parts) = parts {
                self.facts
                    .route_path_parts
                    .insert(self.facts.routes.len(), parts);
            }
            self.facts.routes.push(route);
        }
    }

    /// Pieces of an unresolved path expression that names imported constants.
    fn path_parts(&self, args: Node<'_>, route: &RouteFact) -> Option<Vec<PrefixPart>> {
        match route.path {
            PrefixValue::Unresolved => path_node(self.src, args).and_then(|n| self.prefix_parts(n)),
            PrefixValue::Literal(_) => None,
        }
    }

    /// Module-level factory functions (defined once) that build an app (`true`) or a router.
    fn ctor_defs(&self, root: Node<'_>) -> HashMap<String, bool> {
        let mut out = HashMap::new();
        for (name, def) in &self.t.defs {
            let Some(def) = def else { continue };
            if def.kind() != "function_definition" {
                continue;
            }
            let top = match def.parent() {
                Some(p) if p.kind() == "decorated_definition" => p.parent(),
                p => p,
            };
            if top.is_some_and(|t| t.id() == root.id())
                && let Some(is_app) = def_ctor_kind(node_text(self.src, *def))
            {
                out.insert(name.clone(), is_app);
            }
        }
        out
    }

    /// Class-level string defaults and bases of every class defined once in this file.
    fn class_str_attrs(&self) -> HashMap<String, ClassStrAttrs> {
        let mut out = HashMap::new();
        for (name, scope) in &self.t.classes {
            let Some(scope) = scope else { continue };
            let attrs: HashMap<String, String> = self
                .t
                .scopes
                .get(scope)
                .into_iter()
                .flatten()
                .filter_map(|(k, b)| match b {
                    Binding::Const(s) => Some((k.clone(), s.clone())),
                    _ => None,
                })
                .collect();
            let bases = self
                .t
                .class_bases
                .get(name)
                .cloned()
                .flatten()
                .unwrap_or_default();
            if !attrs.is_empty() || !bases.is_empty() {
                out.insert(name.clone(), ClassStrAttrs { bases, attrs });
            }
        }
        out
    }

    fn route_from_decorator(
        &self,
        expr: Node<'_>,
        handler: &Handler,
    ) -> Option<(RouteFact, Option<Vec<PrefixPart>>)> {
        // @obj.method(path, ...) → expr is a call
        if expr.kind() != "call" {
            return None;
        }
        let callee = expr.child_by_field_name("function")?;
        if callee.kind() != "attribute" {
            return None;
        }
        let obj = callee.child_by_field_name("object")?;
        let method_name = node_text(self.src, callee.child_by_field_name("attribute")?);
        if !ROUTE_METHODS.contains(&method_name) || !self.receiver_ok(obj) {
            return None;
        }
        let args = expr.child_by_field_name("arguments")?;
        let methods = match method_name {
            "api_route" => {
                extract_methods_kwarg(self.src, args).unwrap_or_else(|| vec![Method::Get])
            }
            "websocket" | "websocket_route" => vec![Method::WebSocket],
            other => vec![method_from_name(other)?],
        };
        let mut route = self.base_route(args, node_text(self.src, obj));
        route.methods = methods;
        handler.apply(&mut route);
        let parts = self.path_parts(args, &route);
        Some((route, parts))
    }

    /// Route fields shared by every registration form; the caller sets methods and handler.
    fn base_route(&self, args: Node<'_>, object_name: &str) -> RouteFact {
        let (path, path_range, path_quote_width) = self.path_arg(args);
        let (response_model, response_model_range) =
            extract_response_model_kwarg(self.src, args, self.enc);
        let (route_name, route_name_range) = self.kwarg_name(args, "name");
        let (operation_id, operation_id_range) = self.kwarg_name(args, "operation_id");
        RouteFact {
            object_name: object_name.to_owned(),
            path,
            path_range,
            path_quote_width,
            response_model,
            response_model_range,
            status_code: extract_kwarg_u16(self.src, args),
            dependencies: extract_dependencies_kwarg(self.src, args),
            route_name,
            route_name_range,
            operation_id,
            operation_id_range,
            summary: self.kwarg_name(args, "summary").0,
            description: self.kwarg_name(args, "description").0,
            deprecated: kwarg_is_bool(self.src, args, "deprecated", true),
            hidden_from_schema: kwarg_is_bool(self.src, args, "include_in_schema", false),
            tags: extract_string_list_kwarg(self.src, args, "tags"),
            scope: self.scope_name(),
            ..Default::default()
        }
    }

    // ── Assignments: APIRouter, FastAPI, Starlette ───────────────────────────

    fn extract_assignment(&mut self, node: Node<'_>) {
        // lhs = rhs
        // Accept both plain identifiers (`router = APIRouter()`) and
        // `self.attr` attribute assignments (`self.router = APIRouter()`), REQ-ROUTE-13.
        let Some(lhs) = node.child_by_field_name("left").or_else(|| node.child(0)) else {
            return;
        };
        let var_name = match lhs.kind() {
            "identifier" => node_text(self.src, lhs).to_owned(),
            "attribute" => {
                // Only handle `self.X` — other attribute assignments are too dynamic.
                let obj = lhs
                    .child_by_field_name("object")
                    .map(|n| node_text(self.src, n))
                    .unwrap_or("");
                let attr = lhs
                    .child_by_field_name("attribute")
                    .map(|n| node_text(self.src, n))
                    .unwrap_or("");
                if obj != "self" || attr.is_empty() {
                    return;
                }
                format!("self.{attr}")
            }
            _ => return,
        };
        let Some(rhs) = node.child_by_field_name("right").or_else(|| node.child(2)) else {
            return;
        };
        if rhs.kind() != "call" {
            return;
        }
        let Some(callee) = callee_name(self.src, rhs) else {
            return;
        };
        let callee_text = rhs
            .child_by_field_name("function")
            .map_or(callee, |f| node_text(self.src, f));
        let Some(kind) = self.decl_kind(callee_text, callee, lhs.kind() == "identifier") else {
            return;
        };
        let (is_app, direct, pending) = match kind {
            DeclKind::Known { is_app, direct } => (is_app, direct, false),
            // A class or factory from another module: the linker decides which, and what
            // the arguments mean.
            DeclKind::Imported => (false, true, true),
        };

        let range = self.range(lhs);
        // Arguments describe the app/router only for a constructor call; a factory's
        // arguments are its own.
        let args = rhs.child_by_field_name("arguments").filter(|_| direct);
        let dependencies = args.map_or_else(Vec::new, |a| extract_dependencies_kwarg(self.src, a));
        let tags = args.map_or_else(Vec::new, |a| extract_string_list_kwarg(self.src, a, "tags"));
        if !pending && let Some(args) = args {
            self.extract_table_routes(args, &var_name);
        }
        let scope = self.scope_name();
        let app = AppDecl {
            name: var_name.clone(),
            dependencies: dependencies.clone(),
            tags: tags.clone(),
            scope: scope.clone(),
            range,
        };
        if is_app && !pending {
            self.facts.apps.push(app);
            return;
        }
        // The prefix of a router built by a factory is the factory's business: unknown.
        let (prefix, prefix_range) = match args {
            Some(a) => self.prefix_kwarg(a, "prefix"),
            None => (PrefixValue::Unresolved, None),
        };
        let prefix_parts = match (&prefix, args) {
            (PrefixValue::Unresolved, Some(a)) => {
                find_kwarg_node(self.src, a, "prefix").and_then(|n| self.prefix_parts(n))
            }
            _ => None,
        };
        let router = RouterDecl {
            name: var_name,
            prefix,
            prefix_range,
            tags,
            prefix_parts,
            dependencies,
            scope: scope.clone(),
            range,
        };
        if pending {
            let has_prefix_kw =
                args.is_some_and(|a| find_kwarg_node(self.src, a, "prefix").is_some());
            self.facts.pending_decls.push(PendingDecl {
                callee: callee_text.to_owned(),
                scope,
                router,
                app,
                has_prefix_kw,
            });
        } else {
            self.facts.routers.push(router);
        }
    }

    /// What `callee(...)` (written `callee_text`, last segment `callee`) constructs. A
    /// constructor (`FastAPI`, `APIRouter` or a class deriving from them in this file) is
    /// `direct`; a local factory function returning one is not, so its arguments say nothing
    /// about the object (`app = create_app()`). An app/router class imported from
    /// `fastapi`/`starlette` is a constructor too. Any other imported callee that reads like
    /// an app/router class or factory is [`DeclKind::Imported`]: nothing can be said until
    /// the linker has seen the module it comes from.
    fn decl_kind(&self, callee_text: &str, callee: &str, plain_target: bool) -> Option<DeclKind> {
        if APP_CTORS.contains(&callee) {
            return Some(DeclKind::Known {
                is_app: true,
                direct: true,
            });
        }
        if ROUTER_CTORS.contains(&callee) {
            return Some(DeclKind::Known {
                is_app: false,
                direct: true,
            });
        }
        if let Some(bases) = self.t.class_bases.get(callee) {
            return self
                .class_kind(bases.as_deref()?, 0)
                .map(|is_app| DeclKind::Known {
                    is_app,
                    direct: true,
                });
        }
        if let Some(def) = self.t.defs.get(callee) {
            return def_ctor_kind(node_text(self.src, (*def)?)).map(|is_app| DeclKind::Known {
                is_app,
                direct: false,
            });
        }
        if !plain_target {
            return None;
        }
        let head = callee_text.split('.').next().unwrap_or("");
        let imp = self.import_of(head)?;
        let dotted = callee_text.contains('.');
        let original = if dotted {
            callee
        } else {
            imp.original.as_deref().unwrap_or(callee)
        };
        let top = imp.module.split('.').next().unwrap_or("");
        if LIBRARY_MODULES.contains(&top) {
            return match original {
                "FastAPI" | "Starlette" => Some(DeclKind::Known {
                    is_app: true,
                    direct: true,
                }),
                "APIRouter" | "InferringRouter" => Some(DeclKind::Known {
                    is_app: false,
                    direct: true,
                }),
                "Router" if top == "starlette" => Some(DeclKind::Known {
                    is_app: false,
                    direct: true,
                }),
                _ => None,
            };
        }
        let lower = original.to_ascii_lowercase();
        let has_token = |t: &str| lower.split('_').any(|p| p == t);
        (has_token("router")
            || original.ends_with("Router")
            || has_token("app")
            || has_token("application")
            || original.ends_with("App"))
        .then_some(DeclKind::Imported)
    }

    /// `Some(is_app)` when a class with these `bases` derives from an app/router constructor.
    fn class_kind(&self, bases: &[String], depth: usize) -> Option<bool> {
        if depth > 8 {
            return None;
        }
        bases.iter().find_map(|b| {
            if APP_CTORS.contains(&b.as_str()) {
                Some(true)
            } else if ROUTER_CTORS.contains(&b.as_str()) {
                Some(false)
            } else {
                let inner = self.t.class_bases.get(b)?.as_deref()?;
                self.class_kind(inner, depth + 1)
            }
        })
    }

    // ── Table-style routes: routes=[Route(...), WebSocketRoute(...)] ─────────

    fn extract_table_routes(&mut self, args: Node<'_>, app_name: &str) {
        if let Some(routes_val) = find_kwarg_node(self.src, args, "routes") {
            self.extract_route_list(routes_val, app_name);
        }
    }

    /// Entries of a `routes=` value: a list/tuple literal or a name bound once to a list.
    fn extract_route_list(&mut self, val: Node<'_>, app_name: &str) {
        if self.depth >= MAX_ROUTE_LIST_DEPTH {
            return;
        }
        let named = match val.kind() {
            "identifier" => match self.lookup(node_text(self.src, val)) {
                Some(Binding::List(list)) => Some(*list),
                _ => return,
            },
            "list" | "tuple" => None,
            _ => return,
        };
        let list = named.unwrap_or(val);
        self.depth += 1;
        let mut cursor = list.walk();
        for child in list.named_children(&mut cursor) {
            if child.kind() == "call" {
                self.route_entry(child, app_name);
            }
        }
        self.depth -= 1;
    }

    fn route_entry(&mut self, call: Node<'_>, app_name: &str) {
        let Some(name) = callee_name(self.src, call) else {
            return;
        };
        let Some(args) = call.child_by_field_name("arguments") else {
            return;
        };
        let routes = match name {
            "Route" => self.endpoint_routes(call, args, app_name, false, false),
            "APIRoute" => self.endpoint_routes(call, args, app_name, false, true),
            "WebSocketRoute" => self.endpoint_routes(call, args, app_name, true, false),
            "APIWebSocketRoute" => self.endpoint_routes(call, args, app_name, true, true),
            "Mount" => {
                self.extract_mount(call, args, app_name);
                return;
            }
            _ => return,
        };
        self.push_routes(routes);
    }

    /// Routes registered by `call(path, endpoint, ...)`: `Route`, `APIRoute`, `add_route`,
    /// `add_api_route`, and the websocket variants. `api` marks FastAPI registrations, whose
    /// endpoint parameters are validated against the path when the definition is local.
    fn endpoint_routes(
        &self,
        call: Node<'_>,
        args: Node<'_>,
        app_name: &str,
        websocket: bool,
        api: bool,
    ) -> Vec<(RouteFact, Option<Vec<PrefixPart>>)> {
        let Some(endpoint) =
            positional_arg(args, 1).or_else(|| find_kwarg_node(self.src, args, "endpoint"))
        else {
            return vec![];
        };
        let Some(handler) = self.endpoint_handler(endpoint, call, api) else {
            return vec![];
        };
        let mut base = self.base_route(args, app_name);
        handler.apply(&mut base);
        // Starlette's runtime default is None (all methods), but the spec (REQ-STAR-01)
        // calls for GET as the LSP default — intentional, not a bug.
        let methods = if websocket {
            vec![Method::WebSocket]
        } else {
            extract_methods_kwarg(self.src, args).unwrap_or_else(|| vec![Method::Get])
        };
        let parts = self.path_parts(args, &base);
        methods
            .into_iter()
            .map(|method| {
                let route = RouteFact {
                    methods: vec![method],
                    ..base.clone()
                };
                (route, parts.clone())
            })
            .collect()
    }

    /// Anchor a registered endpoint on its definition when that is unambiguous in this file;
    /// otherwise on the endpoint expression itself.
    fn endpoint_handler(
        &self,
        endpoint: Node<'_>,
        call: Node<'_>,
        with_params: bool,
    ) -> Option<Handler> {
        if !matches!(endpoint.kind(), "identifier" | "attribute") {
            return None;
        }
        let name = node_text(self.src, endpoint).to_owned();
        let block_range = self.range(call);
        let def = (endpoint.kind() == "identifier")
            .then(|| self.t.defs.get(name.as_str()).copied().flatten())
            .flatten();
        let Some(def) = def else {
            return Some(Handler {
                name,
                range: self.range(endpoint),
                block_range,
                sig: None,
            });
        };
        let sig = (with_params && def.kind() != "class_definition")
            .then(|| extract_handler_sig(self.src, def, self.enc));
        Some(Handler {
            name,
            range: self.range(def),
            block_range,
            sig,
        })
    }

    /// Extract a `Mount(...)` / `app.mount(...)` call.
    ///
    /// Cases:
    /// - `Mount(path, routes=[...])` → flatten nested route list with prefix prepended.
    /// - target is a name or dotted attribute (`sub`, `x.app`) → mount include.
    /// - target is a call (`StaticFiles(...)`) → terminal mount route.
    fn extract_mount(&mut self, call: Node<'_>, args: Node<'_>, app_name: &str) {
        let path = path_node(self.src, args);
        let prefix = path.map_or(PrefixValue::Unresolved, |n| self.prefix_value(n));
        let prefix_range = path.and_then(|n| self.literal_content_range(n));
        let mount_name = self.kwarg_name(args, "name").0;

        // `routes=` kwarg: nested route list — flatten with prefix prepended.
        if let Some(routes_val) = find_kwarg_node(self.src, args, "routes") {
            let before = self.facts.routes.len();
            self.extract_route_list(routes_val, app_name);
            for route in self.facts.routes[before..].iter_mut() {
                route.path = prepend_prefix(&prefix, &route.path);
            }
            return;
        }

        // `app=` kwarg (positional arg 2 is also checked for compatibility).
        let Some(app_val) =
            find_kwarg_node(self.src, args, "app").or_else(|| positional_arg(args, 1))
        else {
            return;
        };

        match app_val.kind() {
            "identifier" | "attribute" => {
                let prefix_parts = match prefix {
                    PrefixValue::Unresolved => path.and_then(|n| self.prefix_parts(n)),
                    PrefixValue::Literal(_) => None,
                };
                self.facts.includes.push(IncludeCall {
                    target: self.include_target_text(app_val),
                    prefix,
                    prefix_range,
                    prefix_parts,
                    app_name: app_name.to_owned(),
                    is_mount: true,
                    mount_name,
                    scope: self.scope_name(),
                    range: self.range(call),
                    ..Default::default()
                });
            }
            "call" => {
                // Terminal mount (StaticFiles, plain ASGI app, etc.)
                let handler_name = mount_name.clone().unwrap_or_else(|| {
                    node_text(
                        self.src,
                        app_val.child_by_field_name("function").unwrap_or(app_val),
                    )
                    .to_owned()
                });
                let parts = match &prefix {
                    PrefixValue::Unresolved => path.and_then(|n| self.prefix_parts(n)),
                    PrefixValue::Literal(_) => None,
                };
                self.push_routes(vec![(
                    RouteFact {
                        handler_name,
                        handler_range: self.range(app_val),
                        object_name: app_name.to_owned(),
                        methods: vec![Method::Mount],
                        path: prefix,
                        route_name: mount_name,
                        block_range: self.range(call),
                        scope: self.scope_name(),
                        mount_callee: app_val
                            .child_by_field_name("function")
                            .map(|f| node_text(self.src, f).to_owned()),
                        ..Default::default()
                    },
                    parts,
                )]);
            }
            _ => {}
        }
    }

    // ── Expression statements: include_router, app.mount, app.add_route ──────

    fn extract_expression(&mut self, node: Node<'_>) {
        if node.kind() != "call" {
            return;
        }
        let Some(callee) = node.child_by_field_name("function") else {
            return;
        };
        if callee.kind() != "attribute" {
            return;
        }
        let Some(obj) = callee.child_by_field_name("object") else {
            return;
        };
        if self.is_mock_receiver(obj) {
            return;
        }
        let attr_name = callee
            .child_by_field_name("attribute")
            .map(|n| node_text(self.src, n))
            .unwrap_or("");
        let Some(args) = node.child_by_field_name("arguments") else {
            return;
        };
        let app_name = node_text(self.src, obj).to_owned();

        match attr_name {
            "include_router" => {
                let target_node =
                    positional_arg(args, 0).or_else(|| find_kwarg_node(self.src, args, "router"));
                let target = target_node
                    .map(|n| self.include_target_text(n))
                    .unwrap_or_default();
                let (prefix, prefix_range) = self.prefix_kwarg(args, "prefix");
                let prefix_parts = match prefix {
                    PrefixValue::Unresolved => {
                        find_kwarg_node(self.src, args, "prefix").and_then(|n| self.prefix_parts(n))
                    }
                    PrefixValue::Literal(_) => None,
                };
                self.facts.includes.push(IncludeCall {
                    target,
                    prefix,
                    prefix_range,
                    prefix_parts,
                    app_name,
                    dependencies: extract_dependencies_kwarg(self.src, args),
                    tags: extract_string_list_kwarg(self.src, args, "tags"),
                    scope: self.scope_name(),
                    range: self.range(node),
                    ..Default::default()
                });
            }
            "mount" => self.extract_mount(node, args, &app_name),
            "add_route" => {
                let routes = self.endpoint_routes(node, args, &app_name, false, false);
                self.push_routes(routes);
            }
            "add_api_route" => {
                let routes = self.endpoint_routes(node, args, &app_name, false, true);
                self.push_routes(routes);
            }
            "add_websocket_route" => {
                let routes = self.endpoint_routes(node, args, &app_name, true, false);
                self.push_routes(routes);
            }
            "add_api_websocket_route" => {
                let routes = self.endpoint_routes(node, args, &app_name, true, true);
                self.push_routes(routes);
            }
            _ => {}
        }
    }

    // ── Argument helpers ─────────────────────────────────────────────────────

    /// Returns the path value, optional source range, and optional quote-prefix width.
    /// The quote-prefix width is the UTF-16 width of the string prefix+opening-quote(s)
    /// (e.g. `"` → 1, `r"` → 2, `"""` → 3). `None` for constant/variable paths.
    fn path_arg(&self, args: Node<'_>) -> (PrefixValue, Option<Range>, Option<u32>) {
        let Some(node) = path_node(self.src, args) else {
            return (PrefixValue::Unresolved, None, None);
        };
        if node.kind() == "string" {
            let raw = node_text(self.src, node);
            let range = Some(self.range(node));
            let qw = Some(string_quote_prefix_width(raw));
            return match (is_fstring(raw), self.resolve_str(node)) {
                (false, Some(s)) => (PrefixValue::Literal(s), range, qw),
                // Resolved f-string: its source offsets don't map onto the value.
                (true, Some(s)) => (PrefixValue::Literal(s), None, None),
                (_, None) => (PrefixValue::Unresolved, range, qw),
            };
        }
        (self.prefix_value(node), None, None)
    }

    /// Value and literal-content range of a prefix-like kwarg. An absent kwarg is the empty
    /// prefix; a present one that cannot be resolved is `Unresolved`.
    fn prefix_kwarg(&self, args: Node<'_>, kwarg: &str) -> (PrefixValue, Option<Range>) {
        match find_kwarg_node(self.src, args, kwarg) {
            Some(val) => (self.prefix_value(val), self.literal_content_range(val)),
            None => (PrefixValue::Literal(String::new()), None),
        }
    }

    /// `kwarg=` string value (literal, constant or settings attribute) and, for a plain string
    /// literal, its source range. `None` when the value is not statically known.
    fn kwarg_name(&self, args: Node<'_>, kwarg: &str) -> (Option<String>, Option<Range>) {
        let Some(val) = find_kwarg_node(self.src, args, kwarg) else {
            return (None, None);
        };
        let Some(name) = self.resolve_str(val) else {
            return (None, None);
        };
        let plain = val.kind() == "string" && !is_fstring(node_text(self.src, val));
        let range = plain.then(|| self.range(val));
        (Some(name), range)
    }
}

// ── Handler signature ─────────────────────────────────────────────────────────

#[derive(Default, Clone)]
struct HandlerSig {
    names: Vec<String>,
    /// Aligned with `names`.
    ranges: Vec<Range>,
    insert: Option<ParamInsert>,
    has_splat: bool,
    markers: Vec<ParamMarker>,
}

/// Parameter names (skipping `self`/`cls`), splat presence, `Query()`-style markers and the
/// edit that appends a new parameter, for a function_definition node.
///
/// The insert edit keeps the signature valid Python: a new parameter has no default, so it goes
/// before the first parameter that has a default, a splat or the bare `*`; otherwise just before
/// the closing `)`, with a leading `, ` unless the list is empty or ends with a comma.
fn extract_handler_sig(src: &[u8], func: Node<'_>, enc: Encoding) -> HandlerSig {
    let mut sig = HandlerSig::default();
    let Some(params) = func.child_by_field_name("parameters") else {
        return sig;
    };

    let mut first_special: Option<Node<'_>> = None;
    let mut has_last = false;
    let mut trailing_comma = false;

    let mut cursor = params.walk();
    for child in params.children(&mut cursor) {
        let kind = child.kind();
        match kind {
            "(" | ")" | "comment" => continue,
            "," => {
                trailing_comma = true;
                continue;
            }
            _ => {}
        }
        trailing_comma = false;
        has_last = true;
        let mut special = false;
        match kind {
            "identifier" => sig.push_name(src, child, enc),
            "typed_parameter" | "default_parameter" | "typed_default_parameter" => {
                match child.child(0).map(|n| n.kind()) {
                    Some("identifier") => {
                        if let Some(first) = child.child(0) {
                            sig.push_name(src, first, enc);
                            collect_markers(src, child, node_text(src, first), enc, &mut sig);
                        }
                    }
                    Some("list_splat_pattern" | "dictionary_splat_pattern") => {
                        sig.has_splat = true;
                        special = true;
                    }
                    _ => {}
                }
                if kind != "typed_parameter" {
                    special = true;
                }
            }
            "list_splat_pattern" | "dictionary_splat_pattern" => {
                sig.has_splat = true;
                special = true;
            }
            "keyword_separator" => special = true,
            _ => {}
        }
        if special && first_special.is_none() {
            first_special = Some(child);
        }
    }

    if !params.has_error()
        && let Some(close) = params.child(params.child_count().saturating_sub(1))
        && close.kind() == ")"
    {
        let at = |n: Node<'_>| offset_to_position(src, n.start_byte(), enc);
        sig.insert = Some(match first_special {
            Some(node) => ParamInsert {
                position: at(node),
                before: String::new(),
                after: ", ".to_owned(),
            },
            None => ParamInsert {
                position: at(close),
                before: String::from(if !has_last || trailing_comma {
                    ""
                } else {
                    ", "
                }),
                after: String::new(),
            },
        });
    }
    sig
}

impl HandlerSig {
    fn push_name(&mut self, src: &[u8], node: Node<'_>, enc: Encoding) {
        let name = node_text(src, node);
        if name != "self" && name != "cls" {
            self.names.push(name.to_owned());
            self.ranges.push(range_from_node(node, src, enc));
        }
    }
}

fn marker_kind(src: &[u8], call: Node<'_>) -> Option<&'static str> {
    if call.kind() != "call" {
        return None;
    }
    let name = callee_name(src, call)?;
    MARKER_KINDS.iter().find(|k| **k == name).copied()
}

/// Record `= Query(...)` defaults and `Annotated[T, Query(...)]` metadata of one parameter.
fn collect_markers(src: &[u8], param: Node<'_>, name: &str, enc: Encoding, sig: &mut HandlerSig) {
    let mut push = |call: Node<'_>, kind: &str| {
        sig.markers.push(ParamMarker {
            name: name.to_owned(),
            kind: kind.to_owned(),
            range: range_from_node(call, src, enc),
        });
    };
    if let Some(value) = param.child_by_field_name("value")
        && let Some(kind) = marker_kind(src, value)
    {
        push(value, kind);
    }
    let Some(ty) = param.child_by_field_name("type") else {
        return;
    };
    let ty = if ty.kind() == "type" {
        ty.named_child(0).unwrap_or(ty)
    } else {
        ty
    };
    // Annotations parse as `generic_type` (identifier + type_parameter) or `subscript`.
    if !matches!(ty.kind(), "generic_type" | "subscript") {
        return;
    }
    let text = node_text(src, ty);
    if last_segment(text.split('[').next().unwrap_or("").trim()) != "Annotated" {
        return;
    }
    let mut stack = vec![ty];
    while let Some(node) = stack.pop() {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            if let Some(kind) = marker_kind(src, child) {
                push(child, kind);
            } else if child.kind() != "call" {
                stack.push(child);
            }
        }
    }
}

// ── View response facts (route/no-content-return) ─────────────────────────────

fn has_unconditional_no_content_status(src: &[u8], func: Node<'_>) -> bool {
    let Some(body) = func.child_by_field_name("body") else {
        return false;
    };
    let mut cursor = body.walk();
    body.named_children(&mut cursor)
        .filter_map(|statement| match statement.kind() {
            "assignment" => Some(statement),
            "expression_statement" => statement
                .named_child(0)
                .filter(|child| child.kind() == "assignment"),
            _ => None,
        })
        .any(|assignment| {
            let Some(left) = assignment.child_by_field_name("left") else {
                return false;
            };
            let Some(right) = assignment.child_by_field_name("right") else {
                return false;
            };
            if left.kind() != "attribute" || status_code_of(src, right) != Some(204) {
                return false;
            }
            let object = left.child_by_field_name("object");
            let attribute = left.child_by_field_name("attribute");
            object.is_some_and(|node| node_text(src, node) == "response")
                && attribute.is_some_and(|node| node_text(src, node) == "status_code")
        })
}

fn extract_non_none_return_ranges(src: &[u8], func: Node<'_>, enc: Encoding) -> Vec<Range> {
    let Some(body) = func.child_by_field_name("body") else {
        return vec![];
    };
    let mut ranges = vec![];
    collect_non_none_return_ranges(body, src, enc, &mut ranges);
    ranges
}

/// A value that can only be a response body: a non-`None` constant or a literal
/// display. Calls, names and attributes may be `Response` objects (which FastAPI passes
/// through unchanged), so they are never flagged.
fn is_provable_body(node: Node<'_>) -> bool {
    let mut node = node;
    for _ in 0..=crate::parsing::MAX_AST_DEPTH {
        match node.kind() {
            "parenthesized_expression" => match node.named_child(0) {
                Some(inner) => node = inner,
                None => return false,
            },
            "string"
            | "concatenated_string"
            | "integer"
            | "float"
            | "true"
            | "false"
            | "dictionary"
            | "list"
            | "set"
            | "tuple"
            | "list_comprehension"
            | "dictionary_comprehension"
            | "set_comprehension" => return true,
            _ => return false,
        }
    }
    false
}

fn collect_non_none_return_ranges(
    node: Node<'_>,
    src: &[u8],
    enc: Encoding,
    ranges: &mut Vec<Range>,
) {
    crate::parsing::walk_preorder(node, |n| match n.kind() {
        "return_statement" => {
            if let Some(value) = n.named_child(0)
                && is_provable_body(value)
            {
                ranges.push(range_from_node(value, src, enc));
            }
            false
        }
        "function_definition" | "async_function_definition" | "class_definition" | "lambda" => {
            false
        }
        _ => true,
    });
}

/// Returns None for subscripts, attributes, and Python builtin type names.
fn extract_return_annotation(src: &[u8], func_node: Node<'_>) -> Option<String> {
    let return_type = func_node.child_by_field_name("return_type")?;
    // return_type yields a "type" wrapper node; its named child is the actual expression.
    let type_node = return_type.named_child(0)?;
    if type_node.kind() != "identifier" {
        return None;
    }
    let name = node_text(src, type_node);
    // Suppress Python builtins and typing utilities that are never Pydantic models.
    const BUILTINS: &[&str] = &[
        "None",
        "str",
        "int",
        "float",
        "bool",
        "bytes",
        "bytearray",
        "list",
        "dict",
        "set",
        "tuple",
        "Any",
        "Optional",
        "List",
        "Dict",
        "Set",
        "Tuple",
        "Union",
        "Type",
        "ClassVar",
        "Final",
        "Literal",
        "Generator",
        "AsyncGenerator",
        "Iterator",
        "AsyncIterator",
        "Callable",
        "Awaitable",
        "Coroutine",
        "JSONResponse",
        "Response",
        "HTMLResponse",
        "PlainTextResponse",
        "RedirectResponse",
        "StreamingResponse",
        "FileResponse",
    ];
    if BUILTINS.contains(&name) {
        return None;
    }
    Some(name.to_owned())
}

/// Prepend `mount_prefix` to `route_path`, collapsing doubled slashes.
fn prepend_prefix(mount_prefix: &PrefixValue, route_path: &PrefixValue) -> PrefixValue {
    match (mount_prefix, route_path) {
        (PrefixValue::Literal(pre), PrefixValue::Literal(path)) => {
            let joined = if pre.ends_with('/') && path.starts_with('/') {
                format!("{}{}", pre, &path[1..])
            } else if !pre.ends_with('/') && !path.starts_with('/') && !path.is_empty() {
                format!("{}/{}", pre, path)
            } else {
                format!("{}{}", pre, path)
            };
            PrefixValue::Literal(joined)
        }
        _ => PrefixValue::Unresolved,
    }
}

// ── Argument helpers ──────────────────────────────────────────────────────────

/// The n-th positional argument; `None` once a keyword or splat argument is reached.
fn positional_arg<'a>(args: Node<'a>, index: usize) -> Option<Node<'a>> {
    let mut pos = 0usize;
    let mut cursor = args.walk();
    for child in args.named_children(&mut cursor) {
        match child.kind() {
            "comment" => {}
            "keyword_argument"
            | "dictionary_splat"
            | "list_splat"
            | "dictionary_splat_argument"
            | "list_splat_argument" => return None,
            _ => {
                if pos == index {
                    return Some(child);
                }
                pos += 1;
            }
        }
    }
    None
}

/// The route path argument: first positional, else `path=`.
fn path_node<'a>(src: &[u8], args: Node<'a>) -> Option<Node<'a>> {
    positional_arg(args, 0).or_else(|| find_kwarg_node(src, args, "path"))
}

/// UTF-16 width of a Python string literal's prefix + opening quote(s).
/// e.g. `"` → 1, `r"` → 2, `"""` → 3, `r"""` → 4.
fn string_quote_prefix_width(raw: &str) -> u32 {
    let (prefix_len, quote_len) = quote_lens(raw);
    (prefix_len + quote_len) as u32
}

/// Byte lengths of a string literal's prefix letters and of one quote delimiter (1 or 3).
fn quote_lens(raw: &str) -> (usize, usize) {
    let s = raw.trim();
    let prefix_len = s.find(['"', '\'']).unwrap_or(0);
    let rest = &s[prefix_len..];
    let quote_len = if rest.len() >= 6 && (rest.starts_with("\"\"\"") || rest.starts_with("'''")) {
        3
    } else {
        1
    };
    (prefix_len, quote_len)
}

/// `response_model=` value: a name, dotted name or plain string literal, with the range of
/// the value expression.
fn extract_response_model_kwarg(
    src: &[u8],
    args: Node<'_>,
    enc: Encoding,
) -> (Option<String>, Option<Range>) {
    let Some(val) = find_kwarg_node(src, args, "response_model") else {
        return (None, None);
    };
    let range = Some(range_from_node(val, src, enc));
    let name = match val.kind() {
        "identifier" | "attribute" => Some(node_text(src, val).to_owned()),
        _ => string_value(src, val),
    };
    (name, range)
}

/// `status_code=` as a number or a well-known status name
/// (`status.HTTP_204_NO_CONTENT`, `HTTPStatus.NO_CONTENT`).
fn extract_kwarg_u16(src: &[u8], args: Node<'_>) -> Option<u16> {
    status_code_of(src, find_kwarg_node(src, args, "status_code")?)
}

fn status_code_of(src: &[u8], val: Node<'_>) -> Option<u16> {
    match val.kind() {
        "integer" => node_text(src, val).parse().ok(),
        "identifier" | "attribute" => status_name_code(last_segment(node_text(src, val))),
        _ => None,
    }
}

fn status_name_code(name: &str) -> Option<u16> {
    if name == "NO_CONTENT" {
        return Some(204);
    }
    name.strip_prefix("HTTP_")?.get(..3)?.parse().ok()
}

fn method_from_name(name: &str) -> Option<Method> {
    match name.to_ascii_lowercase().as_str() {
        "get" => Some(Method::Get),
        "post" => Some(Method::Post),
        "put" => Some(Method::Put),
        "delete" => Some(Method::Delete),
        "patch" => Some(Method::Patch),
        "options" => Some(Method::Options),
        "head" => Some(Method::Head),
        "trace" => Some(Method::Trace),
        "websocket" => Some(Method::WebSocket),
        _ => None,
    }
}

/// `methods=` given as a list, tuple or set of string literals.
fn extract_methods_kwarg(src: &[u8], args: Node<'_>) -> Option<Vec<Method>> {
    let val = find_kwarg_node(src, args, "methods")?;
    if !matches!(val.kind(), "list" | "tuple" | "set") {
        return None;
    }
    let mut methods = vec![];
    let mut cursor = val.walk();
    for child in val.named_children(&mut cursor) {
        if let Some(method) = string_value(src, child).and_then(|s| method_from_name(&s))
            && !methods.contains(&method)
        {
            methods.push(method);
        }
    }
    if methods.is_empty() {
        None
    } else {
        Some(methods)
    }
}

fn depends_arg_name<'a>(src: &'a [u8], node: Node<'_>) -> Option<String> {
    let mut node = node;
    for _ in 0..=crate::parsing::MAX_AST_DEPTH {
        match node.kind() {
            "identifier" => return Some(node_text(src, node).to_owned()),
            "attribute" => {
                let mut parts: Vec<&'a str> = Vec::new();
                collect_dotted_parts(src, node, &mut parts);
                return (!parts.is_empty()).then(|| parts.join("."));
            }
            "call" => node = node.child_by_field_name("function")?,
            _ => return None,
        }
    }
    None
}

fn collect_dotted_parts<'a>(src: &'a [u8], node: Node<'_>, parts: &mut Vec<&'a str>) {
    // Walk down the `object` chain, then emit the attribute names innermost first.
    let mut attrs = vec![];
    let mut cur = node;
    while cur.kind() == "attribute" && attrs.len() <= crate::parsing::MAX_AST_DEPTH {
        if let Some(attr) = cur.child_by_field_name("attribute") {
            attrs.push(node_text(src, attr));
        }
        match cur.child_by_field_name("object") {
            Some(obj) => cur = obj,
            None => break,
        }
    }
    if cur.kind() == "identifier" {
        parts.push(node_text(src, cur));
    }
    parts.extend(attrs.into_iter().rev());
}

fn extract_dependencies_kwarg(src: &[u8], args: Node<'_>) -> Vec<String> {
    let val = match find_kwarg_node(src, args, "dependencies") {
        Some(v) => v,
        None => return vec![],
    };
    if !matches!(val.kind(), "list" | "tuple") {
        return vec![];
    }
    let mut deps = vec![];
    let mut cursor = val.walk();
    for child in val.named_children(&mut cursor) {
        if child.kind() == "call" {
            // Depends(name), Depends(auth.name), or Depends(factory())
            if let Some(arg_list) = child.child_by_field_name("arguments") {
                let mut cursor2 = arg_list.walk();
                for sub in arg_list.children(&mut cursor2) {
                    if matches!(sub.kind(), "identifier" | "attribute" | "call")
                        && let Some(name) = depends_arg_name(src, sub)
                    {
                        deps.push(name);
                        break;
                    }
                }
            }
        }
    }
    deps
}

/// String literals of a list/tuple/set kwarg such as `tags=["a", "b"]`.
fn extract_string_list_kwarg(src: &[u8], args: Node<'_>, kwarg: &str) -> Vec<String> {
    let Some(val) = find_kwarg_node(src, args, kwarg) else {
        return vec![];
    };
    if !matches!(val.kind(), "list" | "tuple" | "set") {
        return vec![];
    }
    let mut cursor = val.walk();
    val.named_children(&mut cursor)
        .filter_map(|child| string_value(src, child))
        .collect()
}

/// `kwarg=True` (`expected`) / `kwarg=False` literal.
fn kwarg_is_bool(src: &[u8], args: Node<'_>, kwarg: &str, expected: bool) -> bool {
    let kind = if expected { "true" } else { "false" };
    find_kwarg_node(src, args, kwarg).is_some_and(|v| v.kind() == kind)
}

/// First paragraph of the handler's docstring, whitespace-normalised to one line.
fn handler_docstring(src: &[u8], func: Node<'_>) -> Option<String> {
    let first = func.child_by_field_name("body")?.named_child(0)?;
    if first.kind() != "expression_statement" {
        return None;
    }
    let text = string_value(src, first.named_child(0)?)?;
    let paragraph = text.split("\n\n").map(str::trim).find(|p| !p.is_empty())?;
    Some(paragraph.split_whitespace().collect::<Vec<_>>().join(" "))
}

// ── Low-level helpers ─────────────────────────────────────────────────────────

fn find_kwarg_node<'a>(src: &[u8], args: Node<'a>, name: &str) -> Option<Node<'a>> {
    let mut cursor = args.walk();
    for child in args.named_children(&mut cursor) {
        if child.kind() == "keyword_argument" {
            let key = child.child_by_field_name("name")?;
            if node_text(src, key) == name {
                return child.child_by_field_name("value");
            }
        }
    }
    None
}

/// Literal text of an f-string segment: `{{` and `}}` stand for one brace each.
fn unescape_braces(text: &str) -> String {
    text.replace("{{", "{").replace("}}", "}")
}

/// `Field("literal")` / `Field(default="literal")`: pydantic's declared default string.
fn field_default(src: &[u8], call: Node<'_>) -> Option<String> {
    if callee_name(src, call)? != "Field" {
        return None;
    }
    let args = call.child_by_field_name("arguments")?;
    let value = find_kwarg_node(src, args, "default").or_else(|| positional_arg(args, 0))?;
    string_value(src, value)
}

/// Value of a plain string literal (or implicit concatenation of them). `None` for f-strings
/// and everything else.
fn string_value(src: &[u8], node: Node<'_>) -> Option<String> {
    match node.kind() {
        "string" => {
            let raw = node_text(src, node);
            (!is_fstring(raw)).then(|| unquote(raw))
        }
        "concatenated_string" => {
            // "a" "b" → "ab"
            let mut s = String::new();
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                match child.kind() {
                    "comment" => {}
                    "string" => s.push_str(&string_value(src, child)?),
                    _ => return None,
                }
            }
            Some(s)
        }
        _ => None,
    }
}

/// String entries of the module-level `__all__` list/tuple literal(s): `__all__ = [...]`,
/// `__all__: list[str] = [...]` and `__all__ += [...]`.
fn dunder_all(src: &[u8], root: Node<'_>) -> Vec<String> {
    let mut names = Vec::new();
    let mut cursor = root.walk();
    for stmt in root.children(&mut cursor) {
        if stmt.kind() != "expression_statement" {
            continue;
        }
        let Some(assign) = stmt.named_child(0) else {
            continue;
        };
        if !matches!(assign.kind(), "assignment" | "augmented_assignment") {
            continue;
        }
        let (Some(left), Some(right)) = (
            assign.child_by_field_name("left"),
            assign.child_by_field_name("right"),
        ) else {
            continue;
        };
        if left.kind() != "identifier"
            || node_text(src, left) != "__all__"
            || !matches!(right.kind(), "list" | "tuple")
        {
            continue;
        }
        let mut items = right.walk();
        for item in right.named_children(&mut items) {
            if item.kind() == "string"
                && let Some(s) = string_value(src, item)
            {
                names.push(s);
            }
        }
    }
    names
}

/// True when the literal's prefix letters (before the first quote) contain `f`/`F`.
fn is_fstring(raw: &str) -> bool {
    let s = raw.trim();
    s.find(['"', '\''])
        .is_some_and(|quote| s[..quote].contains(['f', 'F']))
}

fn last_segment(text: &str) -> &str {
    text.rsplit('.').next().unwrap_or(text)
}

/// Name of the function a call invokes: `Foo(...)` and `mod.Foo(...)` both give `Foo`.
/// Base class names (last dotted segment) of a `class` definition.
fn class_base_names(src: &[u8], class: Node<'_>) -> Vec<String> {
    let Some(bases) = class.child_by_field_name("superclasses") else {
        return vec![];
    };
    let mut cursor = bases.walk();
    bases
        .named_children(&mut cursor)
        .filter_map(|b| match b.kind() {
            "identifier" => Some(node_text(src, b).to_owned()),
            "attribute" => b
                .child_by_field_name("attribute")
                .map(|n| node_text(src, n).to_owned()),
            _ => None,
        })
        .collect()
}

fn callee_name<'a>(src: &'a [u8], call: Node<'_>) -> Option<&'a str> {
    let func = call.child_by_field_name("function")?;
    match func.kind() {
        "identifier" => Some(node_text(src, func)),
        "attribute" => func
            .child_by_field_name("attribute")
            .map(|n| node_text(src, n)),
        _ => None,
    }
}

fn utf8_slice(src: &[u8], from: usize, to: usize) -> Option<&str> {
    std::str::from_utf8(src.get(from..to)?).ok()
}

fn node_text<'a>(src: &'a [u8], node: Node<'_>) -> &'a str {
    node.utf8_text(src).unwrap_or("")
}

// ── Unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parsing::parse_file;

    fn test_uri() -> Uri {
        "file:///app/main.py".parse().unwrap()
    }

    fn run(src: &str) -> FileFacts {
        let bytes = src.as_bytes();
        let tree = parse_file(bytes);
        extract(bytes, &tree, &test_uri(), crate::offset::Encoding::Utf8)
    }

    #[test]
    fn extracts_simple_get_route() {
        let facts = run(r#"
from fastapi import FastAPI
app = FastAPI()

@app.get("/items")
def list_items(): ...
"#);
        assert_eq!(facts.routes.len(), 1);
        let route = &facts.routes[0];
        assert_eq!(route.handler_name, "list_items");
        assert_eq!(route.methods, vec![Method::Get]);
        assert!(matches!(&route.path, PrefixValue::Literal(p) if p == "/items"));
    }

    #[test]
    fn extracts_router_prefix() {
        let facts = run(r#"
from fastapi import APIRouter
router = APIRouter(prefix="/books", tags=["books"])

@router.post("/{book_id}", response_model="Book", status_code=201)
def create_book(book_id: int): ...
"#);
        assert_eq!(facts.routers.len(), 1);
        assert_eq!(facts.routers[0].name, "router");
        assert!(matches!(&facts.routers[0].prefix, PrefixValue::Literal(p) if p == "/books"));

        assert_eq!(facts.routes.len(), 1);
        let r = &facts.routes[0];
        assert_eq!(r.handler_name, "create_book");
        assert_eq!(r.methods, vec![Method::Post]);
        assert_eq!(r.response_model.as_deref(), Some("Book"));
    }

    #[test]
    fn extracts_include_router() {
        let facts = run(r#"
from fastapi import FastAPI
from app.routers import books
app = FastAPI()
app.include_router(books.router, prefix="/api")
"#);
        assert_eq!(facts.includes.len(), 1);
        let inc = &facts.includes[0];
        assert_eq!(inc.app_name, "app");
        assert!(matches!(&inc.prefix, PrefixValue::Literal(p) if p == "/api"));
    }

    #[test]
    fn include_router_captures_dependencies() {
        let facts = run(r#"
from fastapi import FastAPI, Depends
from app.routers import items
app = FastAPI()
app.include_router(items.router, dependencies=[Depends(get_token_header)])
"#);
        assert_eq!(facts.includes.len(), 1);
        assert_eq!(facts.includes[0].dependencies, vec!["get_token_header"]);
    }

    #[test]
    fn resolves_module_constant_prefix() {
        let facts = run(r#"
PREFIX = "/api"
from fastapi import APIRouter
router = APIRouter(prefix=PREFIX)
"#);
        assert_eq!(facts.routers.len(), 1);
        assert!(matches!(&facts.routers[0].prefix, PrefixValue::Literal(p) if p == "/api"));
    }

    #[test]
    fn websocket_route() {
        let facts = run(r#"
from fastapi import FastAPI
app = FastAPI()

@app.websocket("/ws")
async def ws_endpoint(websocket): ...
"#);
        assert_eq!(facts.routes.len(), 1);
        assert_eq!(facts.routes[0].methods, vec![Method::WebSocket]);
    }

    #[test]
    fn broken_syntax_yields_partial_facts() {
        // Incomplete decorator should not panic (P3)
        let src = b"@app.get\ndef foo(): ...";
        let tree = parse_file(src);
        let _ = extract(src, &tree, &test_uri(), crate::offset::Encoding::Utf8); // must not panic
    }

    #[test]
    fn fstring_path_with_dynamic_interpolation_is_unresolved() {
        let facts = run(r#"
from fastapi import FastAPI
app = FastAPI()
name = compute()

@app.get(f"/hello/{name}")
def hello(): ...
"#);
        assert_eq!(facts.routes.len(), 1);
        assert!(matches!(facts.routes[0].path, PrefixValue::Unresolved));
    }

    #[test]
    fn annotated_constant_resolved() {
        // PREFIX: str = "/api" is an annotated assignment — must still be collected
        let facts = run(r#"
PREFIX: str = "/api"
from fastapi import APIRouter
router = APIRouter(prefix=PREFIX)
"#);
        assert_eq!(facts.routers.len(), 1);
        assert!(matches!(&facts.routers[0].prefix, PrefixValue::Literal(p) if p == "/api"));
    }

    #[test]
    fn trace_method_extracted() {
        let facts = run(r#"
from fastapi import FastAPI
app = FastAPI()

@app.trace("/trace-me")
def trace_handler(): ...
"#);
        assert_eq!(facts.routes.len(), 1);
        assert_eq!(facts.routes[0].methods, vec![Method::Trace]);
    }

    #[test]
    fn factory_pattern_extracts_at_any_depth() {
        // REQ-ROUTE-12: facts extracted inside function bodies
        let facts = run(r#"
from fastapi import APIRouter, FastAPI

def create_app(debug: bool = False) -> FastAPI:
    app = FastAPI(debug=debug)
    router = APIRouter(prefix="/items")

    @router.get("/")
    def list_items():
        return []

    @router.get("/{item_id}")
    def get_item(item_id: int):
        return {"id": item_id}

    app.include_router(router)
    return app

app = create_app()
"#);
        // AppDecl inside factory body
        assert!(
            facts.apps.iter().any(|a| a.name == "app"),
            "AppDecl not found; apps: {:?}",
            facts.apps.iter().map(|a| &a.name).collect::<Vec<_>>()
        );
        // RouterDecl with prefix
        assert!(
            facts.routers.iter().any(|r| r.name == "router"),
            "RouterDecl 'router' not found"
        );
        assert!(matches!(
            &facts.routers.iter().find(|r| r.name == "router").unwrap().prefix,
            PrefixValue::Literal(p) if p == "/items"
        ));
        // Routes extracted from decorated defs inside factory
        assert!(
            facts.routes.iter().any(|r| r.handler_name == "list_items"),
            "list_items route not found"
        );
        assert!(
            facts.routes.iter().any(|r| r.handler_name == "get_item"),
            "get_item route not found"
        );
        // include_router call
        assert!(
            facts.includes.iter().any(|i| i.app_name == "app"),
            "include_router call not found"
        );
    }

    #[test]
    fn nested_factory_local_constant() {
        // Function-local string constants resolve for factory-local APIRouter (REQ-ROUTE-12)
        let facts = run(r#"
from fastapi import APIRouter, FastAPI

def create_app():
    PREFIX = "/v2"
    router = APIRouter(prefix=PREFIX)
    return router
"#);
        assert_eq!(facts.routers.len(), 1);
        assert_eq!(facts.routers[0].name, "router");
        assert!(
            matches!(
                &facts.routers[0].prefix,
                PrefixValue::Literal(p) if p == "/v2"
            ),
            "expected /v2, got {:?}",
            facts.routers[0].prefix
        );
    }

    // ── REQ-STAR-01: table-style Route / WebSocketRoute extraction ────────────

    #[test]
    fn route_table_simple_get() {
        let facts = run(r#"
from starlette.applications import Starlette
from starlette.routing import Route
app = Starlette(routes=[Route("/items", list_items)])
"#);
        assert_eq!(facts.routes.len(), 1);
        let r = &facts.routes[0];
        assert_eq!(r.handler_name, "list_items");
        assert_eq!(r.methods, vec![Method::Get]);
        assert!(matches!(&r.path, PrefixValue::Literal(p) if p == "/items"));
        assert_eq!(r.object_name, "app");
    }

    #[test]
    fn route_table_explicit_post() {
        let facts = run(r#"
from starlette.routing import Route
app = Starlette(routes=[Route("/items", create_item, methods=["POST"])])
"#);
        assert_eq!(facts.routes.len(), 1);
        assert_eq!(facts.routes[0].methods, vec![Method::Post]);
        assert_eq!(facts.routes[0].handler_name, "create_item");
    }

    #[test]
    fn route_table_multiple_methods_each_becomes_own_fact() {
        // One Route entry with methods=["GET","POST"] → two RouteFacts
        let facts = run(r#"
from starlette.routing import Route
app = Starlette(routes=[Route("/items", items_view, methods=["GET", "POST"])])
"#);
        assert_eq!(facts.routes.len(), 2);
        let methods: Vec<&Method> = facts.routes.iter().map(|r| &r.methods[0]).collect();
        assert!(methods.contains(&&Method::Get));
        assert!(methods.contains(&&Method::Post));
        assert!(facts.routes.iter().all(|r| r.handler_name == "items_view"));
    }

    #[test]
    fn route_table_websocket() {
        let facts = run(r#"
from starlette.routing import WebSocketRoute
app = Starlette(routes=[WebSocketRoute("/ws", ws_handler)])
"#);
        assert_eq!(facts.routes.len(), 1);
        assert_eq!(facts.routes[0].methods, vec![Method::WebSocket]);
        assert_eq!(facts.routes[0].handler_name, "ws_handler");
        assert!(matches!(&facts.routes[0].path, PrefixValue::Literal(p) if p == "/ws"));
    }

    #[test]
    fn route_table_mixed_routes_and_websocket() {
        let facts = run(r#"
from starlette.routing import Route, WebSocketRoute
app = Starlette(routes=[
    Route("/items", list_items),
    WebSocketRoute("/ws", ws_handler),
])
"#);
        assert_eq!(facts.routes.len(), 2);
        assert!(facts.routes.iter().any(|r| r.methods == vec![Method::Get]));
        assert!(
            facts
                .routes
                .iter()
                .any(|r| r.methods == vec![Method::WebSocket])
        );
    }

    #[test]
    fn route_table_endpoint_class_captured() {
        // REQ-STAR-02: endpoint classes count as handlers
        let facts = run(r#"
from starlette.routing import Route
app = Starlette(routes=[Route("/items", ItemsView)])
"#);
        assert_eq!(facts.routes.len(), 1);
        assert_eq!(facts.routes[0].handler_name, "ItemsView");
    }

    #[test]
    fn route_table_route_name_kwarg() {
        let facts = run(r#"
from starlette.routing import Route
app = Starlette(routes=[Route("/items", list_items, name="items-list")])
"#);
        assert_eq!(facts.routes.len(), 1);
        assert_eq!(facts.routes[0].route_name.as_deref(), Some("items-list"));
    }

    #[test]
    fn route_table_fastapi_ctor() {
        // FastAPI also accepts routes= for Starlette-compatible table routing
        let facts = run(r#"
from fastapi import FastAPI
from starlette.routing import Route
app = FastAPI(routes=[Route("/ping", ping_handler)])
"#);
        assert_eq!(facts.routes.len(), 1);
        assert_eq!(facts.routes[0].handler_name, "ping_handler");
    }

    #[test]
    fn route_table_app_decl_still_recorded() {
        // AppDecl must still be emitted even when routes= is present
        let facts = run(r#"
from starlette.applications import Starlette
from starlette.routing import Route
app = Starlette(routes=[Route("/items", list_items)])
"#);
        assert_eq!(facts.apps.len(), 1);
        assert_eq!(facts.apps[0].name, "app");
    }

    #[test]
    fn return_annotation_bare_identifier_extracted() {
        let facts = run(r#"
from fastapi import FastAPI
app = FastAPI()

@app.get("/books")
def list_books() -> Book:
    pass
"#);
        assert_eq!(facts.routes.len(), 1);
        assert_eq!(facts.routes[0].return_annotation, Some("Book".to_owned()));
    }

    #[test]
    fn return_annotation_builtin_suppressed() {
        let facts = run(r#"
from fastapi import FastAPI
app = FastAPI()

@app.get("/none")
def nothing() -> None:
    pass
"#);
        assert_eq!(facts.routes.len(), 1);
        assert_eq!(
            facts.routes[0].return_annotation, None,
            "None should be suppressed"
        );
    }

    #[test]
    fn return_annotation_response_type_suppressed() {
        let facts = run(r#"
from fastapi import FastAPI
from fastapi.responses import JSONResponse
app = FastAPI()

@app.get("/json")
def get_json() -> JSONResponse:
    pass
"#);
        assert_eq!(facts.routes.len(), 1);
        assert_eq!(
            facts.routes[0].return_annotation, None,
            "JSONResponse should be suppressed"
        );
    }

    #[test]
    fn return_annotation_subscript_yields_none() {
        let facts = run(r#"
from fastapi import FastAPI
app = FastAPI()

@app.get("/books")
def list_books() -> list[Book]:
    pass
"#);
        assert_eq!(facts.routes.len(), 1);
        assert_eq!(
            facts.routes[0].return_annotation, None,
            "subscript should be suppressed"
        );
    }

    #[test]
    fn return_annotation_attribute_yields_none() {
        let facts = run(r#"
from fastapi import FastAPI
app = FastAPI()

@app.get("/books")
def get_book() -> schemas.Book:
    pass
"#);
        assert_eq!(facts.routes.len(), 1);
        assert_eq!(
            facts.routes[0].return_annotation, None,
            "attribute access should be suppressed"
        );
    }

    #[test]
    fn return_annotation_absent_when_no_annotation() {
        let facts = run(r#"
from fastapi import FastAPI
app = FastAPI()

@app.get("/books")
def list_books():
    pass
"#);
        assert_eq!(facts.routes.len(), 1);
        assert_eq!(
            facts.routes[0].return_annotation, None,
            "no annotation should be None"
        );
    }

    // ── REQ-STAR-01 / REQ-STAR-04: Mount handling ─────────────────────────────

    #[test]
    fn mount_routes_kwarg_flattens_with_prefix() {
        let facts = run(r#"
from starlette.applications import Starlette
from starlette.routing import Route, Mount

app = Starlette(routes=[
    Mount("/api", routes=[
        Route("/books", list_books),
        Route("/users", list_users),
    ]),
])
"#);
        assert_eq!(facts.routes.len(), 2);
        let paths: Vec<&str> = facts
            .routes
            .iter()
            .filter_map(|r| {
                if let PrefixValue::Literal(p) = &r.path {
                    Some(p.as_str())
                } else {
                    None
                }
            })
            .collect();
        assert!(
            paths.contains(&"/api/books"),
            "nested route should be /api/books"
        );
        assert!(
            paths.contains(&"/api/users"),
            "nested route should be /api/users"
        );
    }

    #[test]
    fn mount_nested_websocket_route() {
        let facts = run(r#"
from starlette.applications import Starlette
from starlette.routing import WebSocketRoute, Mount

app = Starlette(routes=[
    Mount("/ws", routes=[
        WebSocketRoute("/chat", chat_handler),
    ]),
])
"#);
        assert_eq!(facts.routes.len(), 1);
        assert_eq!(facts.routes[0].methods, vec![Method::WebSocket]);
        assert!(matches!(&facts.routes[0].path, PrefixValue::Literal(p) if p == "/ws/chat"));
    }

    #[test]
    fn mount_app_identifier_creates_include() {
        let facts = run(r#"
from starlette.applications import Starlette
from starlette.routing import Mount

subapp = Starlette()
app = Starlette(routes=[
    Mount("/sub", app=subapp),
])
"#);
        assert_eq!(
            facts.routes.len(),
            0,
            "cross-app mount should produce include, not route"
        );
        assert_eq!(facts.includes.len(), 1);
        assert_eq!(facts.includes[0].target, "subapp");
        assert!(matches!(&facts.includes[0].prefix, PrefixValue::Literal(p) if p == "/sub"));
    }

    #[test]
    fn mount_staticfiles_creates_terminal_mount_route() {
        let facts = run(r#"
from starlette.applications import Starlette
from starlette.routing import Mount
from starlette.staticfiles import StaticFiles

app = Starlette(routes=[
    Mount("/static", app=StaticFiles(directory="static"), name="static"),
])
"#);
        assert_eq!(facts.routes.len(), 1);
        assert_eq!(facts.routes[0].methods, vec![Method::Mount]);
        assert!(
            matches!(&facts.routes[0].path, PrefixValue::Literal(p) if p == "/static"),
            "path should be /static, got {:?}",
            facts.routes[0].path
        );
        assert_eq!(facts.routes[0].route_name, Some("static".to_owned()));
    }

    #[test]
    fn unnamed_mount_has_no_route_name() {
        let facts = run(r#"
from starlette.applications import Starlette
from starlette.routing import Mount
from starlette.staticfiles import StaticFiles

app = Starlette(routes=[
    Mount("/static", app=StaticFiles(directory="static")),
])
"#);
        assert_eq!(facts.routes.len(), 1);
        assert_eq!(facts.routes[0].methods, vec![Method::Mount]);
        assert_eq!(
            facts.routes[0].route_name, None,
            "unnamed mount should have no route_name"
        );
    }

    #[test]
    fn imperative_app_mount_creates_include() {
        let facts = run(r#"
from starlette.applications import Starlette

subapp = Starlette()
app = Starlette()
app.mount("/sub", subapp)
"#);
        assert_eq!(facts.includes.len(), 1);
        assert_eq!(facts.includes[0].target, "subapp");
        assert!(matches!(&facts.includes[0].prefix, PrefixValue::Literal(p) if p == "/sub"));
    }

    #[test]
    fn imperative_app_mount_staticfiles_terminal() {
        let facts = run(r#"
from starlette.applications import Starlette
from starlette.staticfiles import StaticFiles

app = Starlette()
app.mount("/static", StaticFiles(directory="static"), name="static")
"#);
        assert_eq!(facts.routes.len(), 1);
        assert_eq!(facts.routes[0].methods, vec![Method::Mount]);
        assert!(
            matches!(&facts.routes[0].path, PrefixValue::Literal(p) if p == "/static"),
            "got {:?}",
            facts.routes[0].path
        );
        assert_eq!(facts.routes[0].route_name, Some("static".to_owned()));
    }

    #[test]
    fn mount_nested_mount_double_prefix() {
        let facts = run(r#"
from starlette.applications import Starlette
from starlette.routing import Route, Mount

app = Starlette(routes=[
    Mount("/outer", routes=[
        Mount("/inner", routes=[
            Route("/item", get_item),
        ]),
    ]),
])
"#);
        assert_eq!(facts.routes.len(), 1);
        assert!(
            matches!(&facts.routes[0].path, PrefixValue::Literal(p) if p == "/outer/inner/item"),
            "double-mount prefix should produce /outer/inner/item, got {:?}",
            facts.routes[0].path
        );
    }

    #[test]
    fn mount_table_style_positional_app() {
        // Mount("/sub", subapp) — positional, no app= keyword
        let facts = run(r#"
from starlette.applications import Starlette
from starlette.routing import Mount

subapp = Starlette()
app = Starlette(routes=[
    Mount("/sub", subapp),
])
"#);
        assert_eq!(facts.includes.len(), 1);
        assert_eq!(facts.includes[0].target, "subapp");
        assert!(matches!(&facts.includes[0].prefix, PrefixValue::Literal(p) if p == "/sub"));
    }

    #[test]
    fn imperative_add_route_creates_route_fact() {
        let facts = run(r#"
from starlette.applications import Starlette

app = Starlette()
app.add_route("/health", health_check, methods=["GET"])
"#);
        assert_eq!(facts.routes.len(), 1);
        assert_eq!(facts.routes[0].handler_name, "health_check");
        assert!(matches!(&facts.routes[0].path, PrefixValue::Literal(p) if p == "/health"));
        assert_eq!(facts.routes[0].methods, vec![Method::Get]);
    }

    #[test]
    fn two_routes_same_path_on_router_both_extracted() {
        let facts = run(r#"
from fastapi import APIRouter
router = APIRouter()

@router.get("/import-from-pca")
async def view2(): ...

@router.get("/import-from-pca")
async def pca_import_view(
    pca_id: str,
):
    pass
"#);
        assert_eq!(
            facts.routes.len(),
            2,
            "both routes must be extracted; got {:?}",
            facts
                .routes
                .iter()
                .map(|r| &r.handler_name)
                .collect::<Vec<_>>()
        );
        let names: Vec<_> = facts
            .routes
            .iter()
            .map(|r| r.handler_name.as_str())
            .collect();
        assert!(names.contains(&"view2"), "view2 must be in routes");
        assert!(
            names.contains(&"pca_import_view"),
            "pca_import_view must be in routes"
        );
        for route in &facts.routes {
            assert!(
                matches!(&route.path, crate::state::PrefixValue::Literal(p) if p == "/import-from-pca"),
                "route {} path should be /import-from-pca",
                route.handler_name,
            );
        }
    }

    #[test]
    fn route_dependencies_plain_identifier() {
        let facts = run(r#"
from fastapi import FastAPI, Depends
app = FastAPI()
@app.get("/items", dependencies=[Depends(verify_token)])
def list_items(): pass
"#);
        assert_eq!(facts.routes.len(), 1);
        assert_eq!(facts.routes[0].dependencies, vec!["verify_token"]);
    }

    #[test]
    fn route_dependencies_dotted_attribute() {
        let facts = run(r#"
from fastapi import FastAPI, Depends
import auth
app = FastAPI()
@app.get("/items", dependencies=[Depends(auth.get_user)])
def list_items(): pass
"#);
        assert_eq!(facts.routes.len(), 1);
        assert_eq!(facts.routes[0].dependencies, vec!["auth.get_user"]);
    }

    #[test]
    fn route_dependencies_called_factory() {
        let facts = run(r#"
from fastapi import FastAPI, Depends
app = FastAPI()
@app.get("/items", dependencies=[Depends(get_db())])
def list_items(): pass
"#);
        assert_eq!(facts.routes.len(), 1);
        assert_eq!(facts.routes[0].dependencies, vec!["get_db"]);
    }

    #[test]
    fn route_dependencies_multiple_mixed() {
        let facts = run(r#"
from fastapi import FastAPI, Depends
import auth
app = FastAPI()
@app.get("/items", dependencies=[Depends(verify_token), Depends(auth.rate_limit), Depends(get_db())])
def list_items(): pass
"#);
        assert_eq!(facts.routes.len(), 1);
        assert_eq!(
            facts.routes[0].dependencies,
            vec!["verify_token", "auth.rate_limit", "get_db"]
        );
    }

    // ── class-attribute router (REQ-ROUTE-13) ─────────────────────────────────

    #[test]
    fn self_router_assignment_creates_router_decl() {
        let facts = run(r#"
from fastapi import APIRouter

class MyView:
    def __init__(self):
        self.router = APIRouter(prefix="/items")
"#);
        let router = facts.routers.iter().find(|r| r.name == "self.router");
        assert!(
            router.is_some(),
            "self.router = APIRouter() must produce a RouterDecl with name 'self.router'"
        );
        let router = router.unwrap();
        assert!(
            matches!(&router.prefix, PrefixValue::Literal(p) if p == "/items"),
            "prefix must be extracted"
        );
    }

    #[test]
    fn self_router_decorator_sets_object_name() {
        let facts = run(r#"
from fastapi import APIRouter

class MyView:
    def __init__(self):
        self.router = APIRouter()

    @self.router.get("/list")
    def list_items(self): pass
"#);
        assert_eq!(facts.routes.len(), 1);
        assert_eq!(
            facts.routes[0].object_name, "self.router",
            "route object_name must be 'self.router'"
        );
    }

    #[test]
    fn decorator_status_204_captures_non_none_return() {
        let facts = run(r#"
from fastapi import FastAPI
app = FastAPI()

@app.delete("/items/{item_id}", status_code=204)
def delete_item(item_id: int):
    return {"item_id": item_id}
"#);

        assert_eq!(facts.view_responses.len(), 1);
        let response = &facts.view_responses[0];
        assert!(response.has_no_content_status);
        assert_eq!(response.non_none_return_ranges.len(), 1);
    }

    #[test]
    fn no_content_view_accepts_none_returns_and_ignores_nested_functions() {
        let facts = run(r#"
from fastapi import FastAPI
app = FastAPI()

@app.delete("/items/{item_id}", status_code=204)
def delete_item(item_id: int):
    def audit():
        return {"item_id": item_id}
    if item_id < 0:
        return None
    if item_id == 0:
        return
    if item_id == 1:
        return (None)
"#);

        assert_eq!(facts.view_responses.len(), 1);
        assert!(facts.view_responses[0].non_none_return_ranges.is_empty());
    }

    #[test]
    fn unconditional_response_status_204_marks_view_as_no_content() {
        let facts = run(r#"
from fastapi import FastAPI, Response
app = FastAPI()

@app.delete("/items/{item_id}")
def delete_item(item_id: int, response: Response):
    response.status_code = 204
    return {"item_id": item_id}
"#);

        assert_eq!(facts.view_responses.len(), 1);
        assert!(facts.view_responses[0].has_no_content_status);
        assert_eq!(facts.view_responses[0].non_none_return_ranges.len(), 1);
    }

    #[test]
    fn conditional_response_status_204_does_not_mark_view_as_no_content() {
        let facts = run(r#"
from fastapi import FastAPI, Response
app = FastAPI()

@app.delete("/items/{item_id}")
def delete_item(item_id: int, response: Response):
    if item_id == 0:
        response.status_code = 204
        return None
    return {"item_id": item_id}
"#);

        assert_eq!(facts.view_responses.len(), 1);
        assert!(!facts.view_responses[0].has_no_content_status);
    }

    #[test]
    fn api_route_status_204_marks_view_as_no_content() {
        let facts = run(r#"
from fastapi import FastAPI
app = FastAPI()

@app.api_route("/items/{item_id}", methods=["DELETE"], status_code=204)
def delete_item(item_id: int):
    return {"item_id": item_id}
"#);

        assert_eq!(facts.view_responses.len(), 1);
        assert!(facts.view_responses[0].has_no_content_status);
        assert_eq!(facts.view_responses[0].non_none_return_ranges.len(), 1);
    }

    #[test]
    fn stacked_route_decorators_produce_one_view_response_fact() {
        let facts = run(r#"
from fastapi import FastAPI
app = FastAPI()

@app.delete("/items/{item_id}", status_code=204)
@app.post("/items/{item_id}/delete", status_code=204)
def delete_item(item_id: int):
    return {"item_id": item_id}
"#);

        assert_eq!(facts.routes.len(), 2);
        assert_eq!(facts.view_responses.len(), 1);
        assert_eq!(facts.view_responses[0].non_none_return_ranges.len(), 1);
    }

    #[test]
    fn no_content_returns_flag_only_provable_bodies() {
        let facts = run(r#"
from fastapi import FastAPI
from starlette.responses import Response as R2
app = FastAPI()

@app.delete("/1", status_code=204)
def a(): return no_content()
@app.delete("/2", status_code=204)
async def b(x):
    resp = await x.delete()
    return resp
@app.delete("/3", status_code=204)
def c(): return R2(status_code=204)
@app.delete("/4", status_code=204)
def d():
    resp = R2(status_code=204)
    return resp
@app.delete("/5", status_code=204)
def f(): return (R2(status_code=204))
@app.delete("/6", status_code=204)
def g(): return {"ok": True}
@app.delete("/7", status_code=204)
def h(n):
    return f"deleted {n}"
@app.delete("/8", status_code=204)
def i(): return ("x")
@app.delete("/9", status_code=204)
def j(): return x.y
"#);
        let counts: Vec<usize> = facts
            .view_responses
            .iter()
            .map(|v| v.non_none_return_ranges.len())
            .collect();
        assert_eq!(counts, [0, 0, 0, 0, 0, 1, 1, 1, 0]);
    }

    #[test]
    fn stacked_decorators_register_bottom_first() {
        let facts = run(r#"
from fastapi import FastAPI
app = FastAPI()

@app.get("/s/new")
@app.get("/s/{x}")
def f(x=None): ...
"#);
        let paths: Vec<_> = facts.routes.iter().map(|r| lit(&r.path)).collect();
        assert_eq!(paths, [Some("/s/{x}"), Some("/s/new")]);
    }

    // ── helpers for the facts below ───────────────────────────────────────────

    fn run_enc(src: &str, enc: Encoding) -> FileFacts {
        let bytes = src.as_bytes();
        let tree = parse_file(bytes);
        extract(bytes, &tree, &test_uri(), enc)
    }

    fn lit(p: &PrefixValue) -> Option<&str> {
        match p {
            PrefixValue::Literal(s) => Some(s.as_str()),
            PrefixValue::Unresolved => None,
        }
    }

    fn route_with_path<'a>(facts: &'a FileFacts, path: &str) -> &'a RouteFact {
        facts
            .routes
            .iter()
            .find(|r| lit(&r.path) == Some(path))
            .unwrap_or_else(|| panic!("no route with path {path}: {:?}", facts.routes))
    }

    // ── H2: receivers ─────────────────────────────────────────────────────────

    #[test]
    fn mock_patch_decorators_are_not_routes() {
        let facts = run(r#"
from unittest import mock
import unittest

@mock.patch("pkg.config")
def test_a(m): ...

@unittest.mock.patch("pkg.config")
def test_b(m): ...

@mocker.patch("pkg.config")
def test_c(m): ...
"#);
        assert!(facts.routes.is_empty(), "got {:?}", facts.routes);
    }

    #[test]
    fn patch_routes_kept_on_any_receiver_but_mocks_dropped() {
        let facts = run(r#"
import functools
from unittest import mock
from unittest.mock import patch
from fastapi import APIRouter

def create_app():
    return FastAPI()

class MyRouter(APIRouter):
    pass

app = create_app()
router = MyRouter(prefix="/m")

@app.patch("/p")
def p(): ...

@router.patch("/b")
def b(): ...

def register(rt: APIRouter):
    @rt.patch("/dyn")
    def dyn(): ...

@mock.patch("app.views.thing")
def t1(m): ...

@patch("app.views.thing")
def t2(m): ...

@patch.object(Thing, "x")
def t3(m): ...
"#);
        let paths: Vec<_> = facts.routes.iter().filter_map(|r| lit(&r.path)).collect();
        assert_eq!(paths, vec!["/p", "/b", "/dyn"]);
        assert!(
            facts
                .routes
                .iter()
                .all(|r| r.methods == vec![Method::Patch])
        );
    }

    #[test]
    fn factory_and_subclass_receivers_get_decls() {
        let facts = run(r#"
from fastapi import APIRouter
from app.factory import create_app

class MyRouter(APIRouter):
    pass

class Deeper(MyRouter):
    pass

def make():
    return FastAPI()

a = create_app()
b = make()
r = MyRouter(prefix="/m")
d = Deeper()
x = unrelated()
"#);
        let apps: Vec<_> = facts.apps.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(apps, vec!["b"]);
        // An imported factory is judged by the linker, not by its name.
        let pending: Vec<_> = facts
            .pending_decls
            .iter()
            .map(|p| (p.app.name.as_str(), p.callee.as_str()))
            .collect();
        assert_eq!(pending, vec![("a", "create_app")]);
        let routers: Vec<_> = facts
            .routers
            .iter()
            .map(|r| (r.name.as_str(), lit(&r.prefix)))
            .collect();
        assert_eq!(routers, vec![("r", Some("/m")), ("d", Some(""))]);
    }

    #[test]
    fn mock_import_receiver_is_not_a_route_even_for_get() {
        let facts = run(r#"
import mock as m

@m.get("/x")
def f(): ...
"#);
        assert!(facts.routes.is_empty());
    }

    // ── H12: prefixes and constants ───────────────────────────────────────────

    #[test]
    fn fstring_and_concatenated_prefix_fold_module_constants() {
        let facts = run(r#"
from fastapi import APIRouter
API_VERSION = "v1"
BASE = "/api"
a = APIRouter(prefix=f"/api/{API_VERSION}")
b = APIRouter(prefix=BASE + "/" + API_VERSION)
c = APIRouter(prefix=f"/api/{computed()}")
"#);
        let prefix = |name: &str| {
            let r = facts.routers.iter().find(|r| r.name == name).unwrap();
            assert!(r.prefix_range.is_none());
            lit(&r.prefix).map(str::to_owned)
        };
        assert_eq!(prefix("a").as_deref(), Some("/api/v1"));
        assert_eq!(prefix("b").as_deref(), Some("/api/v1"));
        assert_eq!(prefix("c"), None);
    }

    #[test]
    fn imported_constant_prefix_is_deferred_to_the_linker() {
        let facts = run(r#"
from fastapi import FastAPI, APIRouter
from .consts import API_PREFIX
from . import consts
app = FastAPI()
r = APIRouter()
app.include_router(r, prefix=f"{API_PREFIX}/v1")
app.include_router(r, prefix=consts.API_PREFIX + "/v2")
app.include_router(r, prefix=f"{missing}/v3")
"#);
        use crate::state::PrefixPart::{Lit, Name};
        let parts = |i: usize| facts.includes[i].prefix_parts.clone();
        assert!(matches!(facts.includes[0].prefix, PrefixValue::Unresolved));
        assert_eq!(
            parts(0),
            Some(vec![
                Lit(String::new()),
                Name("API_PREFIX".into()),
                Lit("/v1".into())
            ])
        );
        assert_eq!(
            parts(1),
            Some(vec![Name("consts.API_PREFIX".into()), Lit("/v2".into())])
        );
        assert_eq!(parts(2), None);
    }

    #[test]
    fn module_constants_and_dunder_all_are_recorded() {
        let facts = run(r#"
__all__ = ["router", "other"]
__all__ += ("third",)
PREFIX = "/p"
TWICE = "a"
TWICE = "b"
n = 3
"#);
        assert_eq!(facts.dunder_all, ["router", "other", "third"]);
        assert_eq!(
            facts.module_consts.get("PREFIX").map(String::as_str),
            Some("/p")
        );
        assert!(!facts.module_consts.contains_key("TWICE"));
        assert!(!facts.module_consts.contains_key("n"));
    }

    #[test]
    fn settings_constant_prefixes_resolve_in_same_file() {
        let facts = run(r#"
from fastapi import APIRouter

class Settings:
    API_PREFIX: str = "/api"

settings = Settings()
a = APIRouter(prefix=f"{settings.API_PREFIX}/items")
b = APIRouter(prefix=settings.API_PREFIX)
c = APIRouter(prefix=f"{other.API_PREFIX}/items")
d = APIRouter(prefix=f"{settings.MISSING}/items")
"#);
        let prefix = |name: &str| {
            facts
                .routers
                .iter()
                .find(|r| r.name == name)
                .map(|r| lit(&r.prefix).map(str::to_owned))
                .unwrap()
        };
        assert_eq!(prefix("a").as_deref(), Some("/api/items"));
        assert_eq!(prefix("b").as_deref(), Some("/api"));
        assert_eq!(prefix("c"), None);
        assert_eq!(prefix("d"), None);
    }

    #[test]
    fn fstring_path_with_settings_resolves_without_range() {
        let facts = run(r#"
from fastapi import FastAPI
app = FastAPI()
class Settings:
    BASE = "/v1"
settings = Settings()

@app.get(f"{settings.BASE}/items")
def items(): ...
"#);
        let route = &facts.routes[0];
        assert_eq!(lit(&route.path), Some("/v1/items"));
        assert!(route.path_range.is_none() && route.path_quote_width.is_none());
    }

    #[test]
    fn function_local_constant_does_not_affect_module_level() {
        let facts = run(r#"
from fastapi import APIRouter
PREFIX = "/a"
router = APIRouter(prefix=PREFIX)

def factory():
    PREFIX = "/b"
    inner = APIRouter(prefix=PREFIX)
    return inner
"#);
        let get = |n: &str| facts.routers.iter().find(|r| r.name == n).unwrap();
        assert_eq!(lit(&get("router").prefix), Some("/a"));
        assert_eq!(lit(&get("inner").prefix), Some("/b"));
    }

    #[test]
    fn constant_assigned_twice_is_unresolved() {
        let facts = run(r#"
from fastapi import APIRouter
PREFIX = "/a"
PREFIX = "/b"
router = APIRouter(prefix=PREFIX)
"#);
        assert!(matches!(facts.routers[0].prefix, PrefixValue::Unresolved));
    }

    #[test]
    fn prefix_range_excludes_quotes_and_follows_encoding() {
        let src =
            "from fastapi import APIRouter\nrouter = APIRouter(tags=[\"é\"], prefix=\"/p\")\n";
        let utf8 = run_enc(src, Encoding::Utf8);
        let utf16 = run_enc(src, Encoding::Utf16);
        let r8 = utf8.routers[0].prefix_range.unwrap();
        let r16 = utf16.routers[0].prefix_range.unwrap();
        // `router = APIRouter(tags=["é"], prefix="` is 38 chars; `é` is 2 bytes in UTF-8.
        assert_eq!((r16.start.character, r16.end.character), (39, 41));
        assert_eq!((r8.start.character, r8.end.character), (40, 42));
    }

    // ── H13: no-content views ─────────────────────────────────────────────────

    #[test]
    fn response_returns_are_not_bodies() {
        let facts = run(r#"
from fastapi import FastAPI, Response
app = FastAPI()

@app.delete("/a", status_code=204)
def a():
    return Response(status_code=204)

@app.delete("/b", status_code=204)
def b(response: Response):
    return response

@app.delete("/c", status_code=204)
def c():
    resp = JSONResponse(content={}, status_code=204)
    return resp

@app.delete("/d", status_code=204)
def d():
    return starlette.responses.Response(status_code=204)

@app.delete("/e", status_code=204)
def e():
    return {"x": 1}
"#);
        let counts: Vec<_> = facts
            .view_responses
            .iter()
            .map(|v| v.non_none_return_ranges.len())
            .collect();
        assert_eq!(counts, vec![0, 0, 0, 0, 1]);
    }

    #[test]
    fn status_204_names_are_recognized() {
        let facts = run(r#"
from fastapi import FastAPI
app = FastAPI()

@app.delete("/a", status_code=status.HTTP_204_NO_CONTENT)
def a(): ...

@app.delete("/b", status_code=HTTPStatus.NO_CONTENT)
def b(): ...

@app.delete("/c", status_code=starlette.status.HTTP_204_NO_CONTENT)
def c(): ...

@app.post("/d", status_code=status.HTTP_201_CREATED)
def d(): ...
"#);
        let codes: Vec<_> = facts.routes.iter().map(|r| r.status_code).collect();
        assert_eq!(codes, vec![Some(204), Some(204), Some(204), Some(201)]);
        let no_content: Vec<_> = facts
            .view_responses
            .iter()
            .map(|v| v.has_no_content_status)
            .collect();
        assert_eq!(no_content, vec![true, true, true, false]);
    }

    #[test]
    fn response_status_code_assignment_accepts_status_names() {
        let facts = run(r#"
from fastapi import FastAPI, Response, status
app = FastAPI()

@app.delete("/a")
def a(response: Response):
    response.status_code = status.HTTP_204_NO_CONTENT
"#);
        assert!(facts.view_responses[0].has_no_content_status);
    }

    // ── M7: descend into decorated definitions, record scope ──────────────────

    #[test]
    fn decorated_factory_is_descended_with_scope() {
        let facts = run(r#"
from functools import lru_cache
from fastapi import APIRouter, FastAPI
top = FastAPI()

@lru_cache
def create_app():
    app = FastAPI()
    router = APIRouter(prefix="/x")
    app.include_router(router)

    @app.get("/inside")
    def inside(): ...

    return app
"#);
        let app = facts.apps.iter().find(|a| a.name == "app").unwrap();
        assert_eq!(app.scope.as_deref(), Some("create_app"));
        assert_eq!(
            facts.apps.iter().find(|a| a.name == "top").unwrap().scope,
            None
        );
        assert_eq!(facts.routers[0].scope.as_deref(), Some("create_app"));
        assert_eq!(facts.includes[0].scope.as_deref(), Some("create_app"));
        let route = route_with_path(&facts, "/inside");
        assert_eq!(route.scope.as_deref(), Some("create_app"));
        assert_eq!(route.object_name, "app");
    }

    #[test]
    fn local_factory_router_has_unknown_prefix() {
        let facts = run(r#"
from fastapi import APIRouter

def make_router(prefix):
    return APIRouter(prefix=prefix)

users = make_router("/users")
direct = APIRouter(prefix="/d")
"#);
        let prefixes: Vec<_> = facts
            .routers
            .iter()
            .map(|r| (r.name.as_str(), lit(&r.prefix)))
            .collect();
        assert_eq!(prefixes, vec![("users", None), ("direct", Some("/d"))]);
    }

    #[test]
    fn imported_router_names_need_evidence() {
        let facts = run(r#"
from litellm import Router
from aiogram import Router as TgRouter
from fastapi import APIRouter as AR
from starlette.routing import Router as StarRouter
from lib import make_router

router = Router(model_list=[])
tg_router = TgRouter()
api = AR(prefix="/api")
star = StarRouter()
mine = make_router("/x")
"#);
        let names: Vec<_> = facts.routers.iter().map(|r| r.name.as_str()).collect();
        // Only fastapi/starlette classes are declarations here; library-looking names are
        // pending until the linker finds a workspace class or factory behind them.
        assert_eq!(names, vec!["api", "star"]);
        assert_eq!(lit(&facts.routers[0].prefix), Some("/api"));
        let pending: Vec<_> = facts
            .pending_decls
            .iter()
            .map(|p| p.callee.as_str())
            .collect();
        assert_eq!(pending, vec!["Router", "TgRouter", "make_router"]);
    }

    #[test]
    fn class_body_declarations_get_the_class_scope() {
        let facts = run(r#"
from fastapi import APIRouter
router = APIRouter()

class UserView:
    router = APIRouter(prefix="/users")

    @router.get("/")
    def index(self): ...
"#);
        let scopes: Vec<_> = facts.routers.iter().map(|r| r.scope.as_deref()).collect();
        assert_eq!(scopes, vec![None, Some("UserView")]);
        assert_eq!(facts.routes[0].scope.as_deref(), Some("UserView"));
    }

    #[test]
    fn module_level_route_has_no_scope() {
        let facts = run(r#"
from fastapi import FastAPI
app = FastAPI()

@app.get("/x")
def x(): ...
"#);
        assert_eq!(facts.routes[0].scope, None);
    }

    #[test]
    fn decorated_class_body_routes_are_found() {
        let facts = run(r#"
from fastapi import APIRouter
router = APIRouter()

@cbv(router)
class View:
    @router.get("/items")
    def items(self): ...
"#);
        assert_eq!(facts.routes.len(), 1);
        assert_eq!(facts.routes[0].handler_name, "items");
        assert_eq!(facts.routes[0].scope.as_deref(), Some("View"));
    }

    // ── M8 / M9: names, methods, keyword paths ────────────────────────────────

    #[test]
    fn route_name_resolves_constant_or_is_unknown() {
        let facts = run(r#"
from fastapi import FastAPI
app = FastAPI()
ROUTE_NAME = "listing"

@app.get("/a", name=ROUTE_NAME)
def a(): ...

@app.get("/b", name=UNKNOWN)
def b(): ...

@app.get("/c", name="lit")
def c(): ...
"#);
        assert_eq!(
            route_with_path(&facts, "/a").route_name.as_deref(),
            Some("listing")
        );
        assert!(route_with_path(&facts, "/a").route_name_range.is_none());
        assert_eq!(route_with_path(&facts, "/b").route_name, None);
        let c = route_with_path(&facts, "/c");
        assert_eq!(c.route_name.as_deref(), Some("lit"));
        assert!(c.route_name_range.is_some());
    }

    #[test]
    fn methods_accept_tuple_set_and_trace() {
        let facts = run(r#"
from fastapi import FastAPI
app = FastAPI()

@app.api_route("/multi", methods=("GET", "POST"))
def multi(): ...

@app.api_route("/set", methods={"PUT", "trace"})
def s(): ...
"#);
        assert_eq!(
            route_with_path(&facts, "/multi").methods,
            vec![Method::Get, Method::Post]
        );
        let mut set = route_with_path(&facts, "/set").methods.clone();
        set.sort_by_key(|m| m.to_string());
        assert_eq!(set, vec![Method::Put, Method::Trace]);
    }

    #[test]
    fn keyword_path_argument_resolves() {
        let facts = run(r#"
from fastapi import FastAPI
app = FastAPI()

@app.get(path="/kw")
def kw(): ...
"#);
        assert_eq!(lit(&facts.routes[0].path), Some("/kw"));
    }

    // ── H7 / STAR: mounts ─────────────────────────────────────────────────────

    #[test]
    fn imperative_mount_with_attribute_target_creates_named_include() {
        let facts = run(r#"
from fastapi import FastAPI
app = FastAPI()
app.mount("/admin", admin_pkg.app, name="admin")
"#);
        assert!(facts.routes.is_empty());
        let inc = &facts.includes[0];
        assert_eq!(inc.target, "admin_pkg.app");
        assert!(inc.is_mount);
        assert_eq!(inc.mount_name.as_deref(), Some("admin"));
        assert_eq!(lit(&inc.prefix), Some("/admin"));
        assert_eq!(inc.app_name, "app");
        let range = inc.prefix_range.unwrap();
        assert_eq!((range.start.character, range.end.character), (11, 17));
    }

    #[test]
    fn table_mount_with_attribute_app_creates_include() {
        let facts = run(r#"
from starlette.applications import Starlette
from starlette.routing import Mount
app = Starlette(routes=[Mount("/p", app=x.app, name="n")])
"#);
        assert!(facts.routes.is_empty());
        let inc = &facts.includes[0];
        assert_eq!(inc.target, "x.app");
        assert!(inc.is_mount);
        assert_eq!(inc.mount_name.as_deref(), Some("n"));
    }

    #[test]
    fn module_level_route_list_constant_is_followed() {
        let facts = run(r#"
from starlette.applications import Starlette
from starlette.routing import Route, Mount

routes = [
    Route("/a", a_view),
    Mount("/m", app=sub.app),
]
app = Starlette(routes=routes)
"#);
        assert_eq!(facts.routes.len(), 1);
        assert_eq!(facts.routes[0].object_name, "app");
        assert_eq!(facts.includes.len(), 1);
    }

    #[test]
    fn route_list_constant_assigned_twice_is_not_followed() {
        let facts = run(r#"
from starlette.applications import Starlette
from starlette.routing import Route
routes = [Route("/a", a_view)]
routes = [Route("/b", b_view)]
app = Starlette(routes=routes)
"#);
        assert!(facts.routes.is_empty());
    }

    #[test]
    fn table_route_anchors_on_local_endpoint_definition() {
        let facts = run_enc(
            "async def homepage(request): ...\napp = Starlette(routes=[Route(\"/\", homepage)])\n",
            Encoding::Utf8,
        );
        let route = &facts.routes[0];
        assert_eq!(route.handler_name, "homepage");
        assert_eq!(route.handler_range.start.line, 0);
        assert!(!route.handler_params_known);
        assert_eq!(route.block_range.start.line, 1);
    }

    // ── New registration forms ────────────────────────────────────────────────

    #[test]
    fn add_api_route_forms() {
        let facts = run(r#"
from fastapi import FastAPI, APIRouter
app = FastAPI()
router = APIRouter()

def list_items(skip: int): ...
async def chat(websocket): ...

router.add_api_route("/items", list_items, methods=["GET", "POST"], name="items", response_model=Item)
router.add_api_websocket_route("/ws", chat)
app.add_websocket_route("/ws2", chat)
app.add_api_route("/remote", imported_endpoint)

@app.websocket_route("/ws3")
async def w3(ws): ...
"#);
        let items: Vec<_> = facts
            .routes
            .iter()
            .filter(|r| lit(&r.path) == Some("/items"))
            .collect();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].methods, vec![Method::Get]);
        assert_eq!(items[1].methods, vec![Method::Post]);
        assert_eq!(items[0].handler_name, "list_items");
        assert_eq!(items[0].object_name, "router");
        assert_eq!(items[0].route_name.as_deref(), Some("items"));
        assert_eq!(items[0].response_model.as_deref(), Some("Item"));
        assert!(items[0].handler_params_known);
        assert_eq!(items[0].handler_params, vec!["skip"]);
        assert_eq!(items[0].handler_range.start.line, 5);

        let ws = route_with_path(&facts, "/ws");
        assert_eq!(ws.methods, vec![Method::WebSocket]);
        assert!(ws.handler_params_known);

        let ws2 = route_with_path(&facts, "/ws2");
        assert_eq!(ws2.methods, vec![Method::WebSocket]);
        assert!(!ws2.handler_params_known);
        assert_eq!(ws2.object_name, "app");

        let remote = route_with_path(&facts, "/remote");
        assert_eq!(remote.handler_name, "imported_endpoint");
        assert!(!remote.handler_params_known);

        let ws3 = route_with_path(&facts, "/ws3");
        assert_eq!(ws3.methods, vec![Method::WebSocket]);
        assert_eq!(ws3.handler_name, "w3");
    }

    #[test]
    fn api_router_routes_kwarg_with_api_route() {
        let facts = run(r#"
from fastapi import APIRouter
from fastapi.routing import APIRoute

def endpoint(): ...

router = APIRouter(routes=[APIRoute("/r", endpoint, methods=["POST"])])
"#);
        assert_eq!(facts.routes.len(), 1);
        let route = &facts.routes[0];
        assert_eq!(route.object_name, "router");
        assert_eq!(route.methods, vec![Method::Post]);
        assert!(route.handler_params_known);
    }

    // ── New facts ─────────────────────────────────────────────────────────────

    #[test]
    fn constructor_dependencies_and_tags_are_recorded() {
        let facts = run(r#"
from fastapi import APIRouter, FastAPI, Depends
app = FastAPI(dependencies=[Depends(auth)], tags=["t"])
router = APIRouter(dependencies=[Depends(a), Depends(b.c)], tags=["x", "y"])
app.include_router(router=router, prefix="/p", dependencies=[Depends(d)], tags=["z"])
"#);
        assert_eq!(facts.apps[0].dependencies, vec!["auth"]);
        assert_eq!(facts.apps[0].tags, vec!["t"]);
        assert_eq!(facts.routers[0].dependencies, vec!["a", "b.c"]);
        assert_eq!(facts.routers[0].tags, vec!["x", "y"]);
        let inc = &facts.includes[0];
        assert_eq!(inc.target, "router");
        assert!(!inc.is_mount);
        assert_eq!(lit(&inc.prefix), Some("/p"));
        assert!(inc.prefix_range.is_some());
        assert_eq!(inc.dependencies, vec!["d"]);
        assert_eq!(inc.tags, vec!["z"]);
    }

    #[test]
    fn operation_id_tags_and_markers_are_recorded() {
        let facts = run(r#"
from typing import Annotated
from fastapi import FastAPI, Query, Header, Body
app = FastAPI()

@app.get("/", operation_id="op1", tags=["a", "b"])
def f(a: int = Query(1), b: Annotated[str, Header()], c=Body(...), d: int = 3, e: Annotated[int, Depends(x)] = 1): ...
"#);
        let route = &facts.routes[0];
        assert_eq!(route.operation_id.as_deref(), Some("op1"));
        assert!(route.operation_id_range.is_some());
        assert_eq!(route.tags, vec!["a", "b"]);
        let markers: Vec<_> = route
            .param_markers
            .iter()
            .map(|m| (m.name.as_str(), m.kind.as_str()))
            .collect();
        assert_eq!(
            markers,
            vec![("a", "Query"), ("b", "Header"), ("c", "Body")]
        );
    }

    #[test]
    fn summary_description_deprecated_and_schema_flag_are_recorded() {
        let facts = run(r#"
app = FastAPI()

@app.get("/a", summary="S", deprecated=True, include_in_schema=False)
def a():
    """Doc para one.
    still one.

    Para two."""

@app.get("/b", description="kw", deprecated=False)
def b():
    """ignored"""
"#);
        let a = &facts.routes[0];
        assert_eq!(a.summary.as_deref(), Some("S"));
        assert!(a.deprecated && a.hidden_from_schema);
        assert_eq!(a.description.as_deref(), Some("Doc para one. still one."));
        let b = &facts.routes[1];
        assert_eq!(b.description.as_deref(), Some("kw"));
        assert!(!b.deprecated && !b.hidden_from_schema);
    }

    #[test]
    fn block_range_covers_multiline_decorators_and_body() {
        let facts = run_enc(
            "app = FastAPI()\n@app.get(\n    \"/x\",\n    name=\"n\",\n)\ndef f():\n    return 1\n",
            Encoding::Utf8,
        );
        let block = facts.routes[0].block_range;
        assert_eq!((block.start.line, block.start.character), (1, 0));
        assert_eq!((block.end.line, block.end.character), (6, 12));
    }

    // ── M5: encodings ─────────────────────────────────────────────────────────

    #[test]
    fn columns_follow_negotiated_encoding() {
        let src = "app = FastAPI()\n@app.get(\"/ü\", name=\"n\")\ndef f(a: str, _: \"é\"): ...\n";
        let utf8 = run_enc(src, Encoding::Utf8);
        let utf16 = run_enc(src, Encoding::Utf16);
        // `@app.get("/ü", ` is 15 chars + `name=` → value at 20 (UTF-16) / 21 (UTF-8).
        assert_eq!(
            utf16.routes[0].route_name_range.unwrap().start.character,
            20
        );
        assert_eq!(utf8.routes[0].route_name_range.unwrap().start.character, 21);
        assert_eq!(
            utf16.routes[0]
                .param_insert
                .as_ref()
                .unwrap()
                .position
                .character,
            20
        );
        assert_eq!(
            utf8.routes[0]
                .param_insert
                .as_ref()
                .unwrap()
                .position
                .character,
            21
        );
    }

    // ── C3: ParamInsert ───────────────────────────────────────────────────────

    /// Apply the route's `param_insert` for `x: str` to the signature in `HEAD + sig`.
    fn insert_param(sig: &str) -> String {
        const HEAD: &str = "app = FastAPI()\n@app.get(\"/\")\n";
        let src = format!("{HEAD}{sig}\n");
        let facts = run(&src);
        let insert = facts.routes[0].param_insert.clone().unwrap();
        let at = crate::offset::position_to_offset(src.as_bytes(), insert.position, Encoding::Utf8);
        let out = format!(
            "{}{}x: str{}{}",
            &src[..at],
            insert.before,
            insert.after,
            &src[at..]
        );
        out[HEAD.len()..out.len() - 1].to_owned()
    }

    #[test]
    fn param_insert_empty_params() {
        assert_eq!(insert_param("def f(): ..."), "def f(x: str): ...");
        assert_eq!(insert_param("def f(self): ..."), "def f(self, x: str): ...");
    }

    #[test]
    fn param_insert_appends_after_plain_params() {
        assert_eq!(
            insert_param("def f(a: int): ..."),
            "def f(a: int, x: str): ..."
        );
    }

    #[test]
    fn param_insert_respects_trailing_comma() {
        assert_eq!(
            insert_param("def f(\n    a,\n): ..."),
            "def f(\n    a,\nx: str): ..."
        );
        assert_eq!(insert_param("def f(a, ): ..."), "def f(a, x: str): ...");
    }

    #[test]
    fn param_insert_multiline_without_trailing_comma() {
        assert_eq!(
            insert_param("def f(\n    a: int\n): ..."),
            "def f(\n    a: int\n, x: str): ..."
        );
    }

    #[test]
    fn param_insert_goes_before_first_defaulted_param() {
        assert_eq!(
            insert_param("def f(q: int = 0, db=Depends(get_db)): ..."),
            "def f(x: str, q: int = 0, db=Depends(get_db)): ..."
        );
        assert_eq!(
            insert_param("def f(\n    a: int,\n    b: int = 1,\n): ..."),
            "def f(\n    a: int,\n    x: str, b: int = 1,\n): ..."
        );
    }

    #[test]
    fn param_insert_goes_before_splats_and_keyword_marker() {
        assert_eq!(
            insert_param("def f(a, *args): ..."),
            "def f(a, x: str, *args): ..."
        );
        assert_eq!(
            insert_param("def f(a, *, k): ..."),
            "def f(a, x: str, *, k): ..."
        );
        assert_eq!(
            insert_param("def f(a, **kw): ..."),
            "def f(a, x: str, **kw): ..."
        );
        assert_eq!(
            insert_param("def f(a, *args: Any): ..."),
            "def f(a, x: str, *args: Any): ..."
        );
    }

    #[test]
    fn typed_splat_parameters_set_splat_flag() {
        let facts = run(r#"
from fastapi import FastAPI
app = FastAPI()

@app.get("/{a}")
def f(a, *args: Any, **kwargs: Any): ...
"#);
        assert!(facts.routes[0].handler_has_splat_args);
        assert_eq!(facts.routes[0].handler_params, vec!["a"]);
    }
}
