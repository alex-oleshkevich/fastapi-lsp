#![allow(dead_code)]
use arc_swap::ArcSwap;
use dashmap::{DashMap, DashSet};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{Mutex, RwLock};
use tower_lsp_server::ls_types::{Position, Range, Uri};
use tree_sitter::Tree;

use crate::config::ResolvedConfig;

// ── Pass-1 facts ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct FileFacts {
    pub uri: Uri,
    pub apps: Vec<AppDecl>,
    pub routers: Vec<RouterDecl>,
    pub includes: Vec<IncludeCall>,
    pub routes: Vec<RouteFact>,
    pub view_responses: Vec<ViewResponseFact>,
    pub dep_defs: Vec<DepDef>,
    pub dep_refs: Vec<DepRef>,
    pub templates: Vec<TemplateRef>,
    pub template_envs: Vec<TemplateEnvDecl>,
    pub models: Vec<ModelFact>,
    pub client_calls: Vec<ClientCall>,
    pub middlewares: Vec<MiddlewareCall>,
    pub mw_classes: Vec<MwClassDecl>,
    pub override_sites: Vec<OverrideSite>,
    pub url_for_sites: Vec<UrlForSite>,
    pub env_lookups: Vec<EnvLookupSite>,
    pub env_file_decls: Vec<EnvFileDecl>,
    pub settings_classes: Vec<SettingsClassDecl>,
    /// Names imported into this file's scope (from any import statement).
    /// Used to suppress false-positive model diagnostics for external library symbols.
    pub imported_names: Vec<String>,
    /// Maps imported symbol name → dotted source module path, for `from X import Y` statements.
    /// Used to resolve the target module for "Create model" actions (imports-first targeting).
    pub imported_from: HashMap<String, String>,
    /// Maps alias → original symbol name for aliased imports: `from X import Y as Z` → Z → Y.
    /// Used in the linker to resolve `include_router(alias)` back to the original router name.
    pub import_alias_originals: HashMap<String, String>,
    /// Imports made inside a function or class body (lazy imports), keyed by the enclosing
    /// scope name (same format as `RouterDecl::scope`). Never merged into the module-level
    /// maps above: two functions may bind one name to different modules.
    pub scoped_imports: HashMap<String, ScopedImports>,
    /// Type names a route handler's `response_model=` (or, absent that, `-> T`) refers to,
    /// generics unwrapped (`list[Mdl]`, `Optional[Mdl]`, `A | None`). Builtins, typing
    /// helpers, `*Response` classes and local classes with bases or decorators (Enum,
    /// NamedTuple, TypedDict, dataclasses) are already dropped. One entry per decorated
    /// function with a `response_model=` kwarg or a return annotation.
    pub response_type_sites: Vec<ResponseTypeSite>,
    /// Parameter names of each function, keyed like `scoped_imports`. A parameter shadows a
    /// same-named module-level import inside that function.
    pub scope_params: HashMap<String, std::collections::HashSet<String>>,
    /// `name = callee(...)` where `callee` is an imported name that reads like an app/router
    /// class or factory. Only the linker can tell whether the import reaches a workspace
    /// class/factory that builds one; confirmed ones become declarations there.
    pub pending_decls: Vec<PendingDecl>,
    /// Module-level `def` names (defined once) whose body builds an app (`true`) or an
    /// `APIRouter` (`false`): local factories other files may import.
    pub ctor_defs: HashMap<String, bool>,
    /// Scope names (`RouterDecl::scope` format) that are class bodies at module level, as
    /// opposed to functions: code there runs at import time, like module-level code.
    pub class_scopes: std::collections::HashSet<String>,
    /// Parameters using `Depends(...)` — either inline (`T = Depends(fn)`) or Annotated-style.
    /// Drives the "Convert to Annotated / Convert to inline" refactor actions.
    pub annotated_params: Vec<AnnotatedParam>,
    /// Module-level type alias name → dep fn name for `X = Annotated[T, Depends(fn)]` patterns.
    /// Used in route_param_checks to resolve plain-typed handler params to their dep fns.
    pub dep_type_aliases: std::collections::HashMap<String, String>,
    /// Range of each dep type alias assignment (same keys as `dep_type_aliases`).
    /// Stored separately so code lenses can position the "N usages" annotation without
    /// changing the value type of `dep_type_aliases`.
    pub dep_type_alias_ranges: std::collections::HashMap<String, Range>,
    /// Handler params with plain identifier types (not `Depends(...)` or `Annotated[...,Depends]`).
    /// Paired with `dep_type_aliases` to detect path params consumed by type-alias deps.
    pub plain_typed_params: Vec<PlainTypedParam>,
    /// OAuth2 security scheme sites — `OAuth2PasswordBearer(tokenUrl=...)` etc.
    pub security_scheme_sites: Vec<SecuritySchemeSite>,
    /// Classes with bases that are not direct model subclasses; candidates for transitive models.
    pub derived_classes: Vec<DerivedClassFact>,
    /// Module-level names assigned exactly once to a plain string literal.
    pub module_consts: HashMap<String, String>,
    /// Names listed in a module-level `__all__` list/tuple literal.
    pub dunder_all: Vec<String>,
    /// Route index (into `routes`) → path expression pieces naming imported constants or
    /// settings attributes; the linker folds them across files.
    pub route_path_parts: HashMap<usize, Vec<PrefixPart>>,
    /// Module-level `name = Class(...)` bindings: name → class name. Together with
    /// `class_str_attrs` these resolve `settings.X` where `settings = Settings()` lives in
    /// another file.
    pub module_instances: HashMap<String, String>,
    /// Classes defined once in this file that have string-literal class attributes or bases.
    pub class_str_attrs: HashMap<String, ClassStrAttrs>,
}

impl FileFacts {
    /// Does code in `scope` run at import time of this file: module level or a class body?
    pub fn runs_at_import(&self, scope: Option<&str>) -> bool {
        scope.is_none_or(|s| self.class_scopes.contains(s))
    }

    pub fn new(uri: Uri) -> Self {
        Self {
            uri,
            apps: vec![],
            routers: vec![],
            includes: vec![],
            routes: vec![],
            view_responses: vec![],
            dep_defs: vec![],
            dep_refs: vec![],
            templates: vec![],
            template_envs: vec![],
            models: vec![],
            client_calls: vec![],
            middlewares: vec![],
            mw_classes: vec![],
            override_sites: vec![],
            url_for_sites: vec![],
            env_lookups: vec![],
            env_file_decls: vec![],
            settings_classes: vec![],
            imported_names: vec![],
            imported_from: HashMap::new(),
            import_alias_originals: HashMap::new(),
            scoped_imports: HashMap::new(),
            scope_params: HashMap::new(),
            response_type_sites: vec![],
            pending_decls: vec![],
            ctor_defs: HashMap::new(),
            class_scopes: std::collections::HashSet::new(),
            annotated_params: vec![],
            dep_type_aliases: std::collections::HashMap::new(),
            dep_type_alias_ranges: std::collections::HashMap::new(),
            plain_typed_params: vec![],
            security_scheme_sites: vec![],
            derived_classes: vec![],
            module_consts: HashMap::new(),
            dunder_all: vec![],
            route_path_parts: HashMap::new(),
            module_instances: HashMap::new(),
            class_str_attrs: HashMap::new(),
        }
    }
}

/// Imports of one function/class body: the scoped counterpart of `FileFacts::imported_from`
/// and `FileFacts::import_alias_originals`.
#[derive(Debug, Clone, Default)]
pub struct ScopedImports {
    /// Every local name the scope's imports bind (the scoped `imported_names`).
    pub names: Vec<String>,
    pub from: HashMap<String, String>,
    pub aliases: HashMap<String, String>,
}

/// An app/router assignment whose callee is an imported name (see `FileFacts::pending_decls`).
/// `router` / `app` are the declarations as a constructor call would produce them.
#[derive(Debug, Clone)]
pub struct PendingDecl {
    /// Callee as written (`make_router`, `factories.make_router`).
    pub callee: String,
    pub scope: Option<String>,
    pub router: RouterDecl,
    pub app: AppDecl,
    /// The call passes `prefix=`.
    pub has_prefix_kw: bool,
}

/// Qualified name of the scope code lives in, given the enclosing definitions outermost
/// first as `(is_class, name)`: the innermost function with the classes directly around it
/// (`Class.method`), or the class chain for a class body at module level; `None` at module
/// level.
pub fn scope_of(frames: &[(bool, Option<&str>)]) -> Option<String> {
    let Some(at) = frames
        .iter()
        .rposition(|(class, name)| !class && name.is_some())
    else {
        let parts: Vec<&str> = frames.iter().filter_map(|(_, n)| *n).collect();
        return (!parts.is_empty()).then(|| parts.join("."));
    };
    let mut start = at;
    while start > 0 && frames[start - 1].0 {
        start -= 1;
    }
    let parts: Vec<&str> = frames[start..=at].iter().filter_map(|(_, n)| *n).collect();
    Some(parts.join("."))
}

/// Class-level string defaults of one class (`API_V1_STR: str = "/api/v1"`, or
/// `Field("/api/v1")` / `Field(default="/api/v1")`) and its direct base class names.
/// The value is the declared default; an environment override cannot be known statically.
#[derive(Debug, Clone, Default)]
pub struct ClassStrAttrs {
    pub bases: Vec<String>,
    pub attrs: HashMap<String, String>,
}

/// A recognized OAuth2 security scheme site — e.g. `OAuth2PasswordBearer(tokenUrl="token")`.
/// The `path` is normalized to start with `/` (FastAPI runtime behaviour).
#[derive(Debug, Clone)]
pub struct SecuritySchemeSite {
    /// Normalized URL path with leading `/`.
    pub path: String,
    /// Range of the string literal node (including quotes); used for goto hit-testing.
    pub range: Range,
    /// Range of string content (excluding quotes); used as completion replace range.
    pub replace_range: Range,
}

/// A function parameter with a plain (non-Annotated, non-Depends) type annotation.
/// Captured for dep-type-alias resolution: `project: CurrentProject` where
/// `CurrentProject = Annotated[T, Depends(fn)]` is a module-level alias.
#[derive(Debug, Clone)]
pub struct PlainTypedParam {
    pub containing_func: String,
    pub param_name: String,
    pub type_name: String,
    /// Range of the type annotation identifier in the source (e.g. `DbSession` in `db: DbSession`).
    /// Used to provide reference locations when clicking "N usages" code lenses.
    pub annotation_range: Range,
}

/// A function parameter that uses `Depends(...)` — either inline or `Annotated` style.
#[derive(Debug, Clone)]
pub struct AnnotatedParam {
    /// Used by "Extract dependency" (§3.3) to locate the enclosing function.
    pub containing_func: String,
    pub param_name: String,
    /// True = `Annotated[T, Depends(fn)]`, False = `T = Depends(fn)`
    pub is_annotated: bool,
    /// For inline: range of `T`; for annotated: range of the full `Annotated[...]` expression
    pub annotation_range: Range,
    /// For inline only: range of the `Depends(fn)` call expression
    pub default_range: Option<Range>,
    /// Inner type text, e.g. `"Session"`
    pub type_text: String,
    /// Depends expression text, e.g. `"Depends(get_db)"`
    pub depends_text: String,
    /// True when `Annotated` has extra args beyond `[T, Depends(fn)]`, e.g. `Field()`.
    /// The annotated→inline conversion is suppressed to avoid data loss.
    pub has_extra_args: bool,
}

#[derive(Debug, Clone, Default)]
pub struct AppDecl {
    pub name: String,
    pub dependencies: Vec<String>,
    pub tags: Vec<String>,
    pub scope: Option<String>,
    pub range: Range,
}

#[derive(Debug, Clone, Default)]
pub struct RouterDecl {
    pub name: String,
    pub prefix: PrefixValue,
    /// Range of the `prefix=` string literal content (excluding quotes), if literal.
    pub prefix_range: Option<Range>,
    pub tags: Vec<String>,
    /// Names from `dependencies=[Depends(x), ...]` on the router constructor.
    pub dependencies: Vec<String>,
    /// Enclosing function name when declared inside a function; `None` at module level.
    pub scope: Option<String>,
    /// Prefix expression naming imported constants / settings attributes; the linker folds it.
    pub prefix_parts: Option<Vec<PrefixPart>>,
    pub range: Range,
}

#[derive(Debug, Clone, Default)]
pub struct IncludeCall {
    pub target: String,
    pub prefix: PrefixValue,
    pub prefix_range: Option<Range>,
    pub app_name: String,
    pub dependencies: Vec<String>,
    pub tags: Vec<String>,
    /// True for `app.mount(path, target)` (Starlette mount) rather than `include_router`.
    pub is_mount: bool,
    /// `name=` of a named mount; route names under it are qualified `"{mount_name}:{route}"`.
    pub mount_name: Option<String>,
    /// Enclosing function name when the call is inside a function; `None` at module level.
    pub scope: Option<String>,
    /// Synthesized by the linker from a terminal `mount(path, factory())`; dropped silently
    /// when the factory cannot be pinned to a workspace app.
    pub from_factory_call: bool,
    /// Prefix expression the parser could not fold alone because it names imported constants
    /// (`f"{API}/v1"`, `API + "/v1"`); the linker resolves the names across files.
    pub prefix_parts: Option<Vec<PrefixPart>>,
    pub range: Range,
}

#[derive(Debug, Clone, Default)]
pub enum PrefixValue {
    Literal(String),
    #[default]
    Unresolved,
}

/// One piece of a not-yet-folded prefix expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrefixPart {
    Lit(String),
    /// An imported name (`API_PREFIX`, `consts.API_PREFIX`) holding a string constant.
    Name(String),
}

/// Edit that inserts a new handler parameter named by the caller: insert
/// `before + "<name>: <type>" + after` at `position` (in the negotiated encoding).
/// The extractor picks the position so the result is valid Python: before the first defaulted
/// parameter (or `*`), without producing `,,` when a trailing comma exists.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParamInsert {
    pub position: Position,
    pub before: String,
    pub after: String,
}

/// A handler param whose default is a non-path marker, e.g. `q: int = Query(...)`.
#[derive(Debug, Clone, Default)]
pub struct ParamMarker {
    pub name: String,
    /// `"Query"`, `"Body"`, `"Header"`, `"Cookie"`, `"Form"`, `"File"`.
    pub kind: String,
    pub range: Range,
}

/// See [`FileFacts::response_type_sites`].
#[derive(Debug, Clone)]
pub struct ResponseTypeSite {
    /// `RouteFact::handler_range` of the decorated function.
    pub handler_range: Range,
    pub names: Vec<ResponseTypeName>,
}

#[derive(Debug, Clone)]
pub struct ResponseTypeName {
    /// Last segment (`Book` of `schemas.Book`).
    pub name: String,
    /// Dotted module part of a qualified name (`schemas`), if any.
    pub qualifier: Option<String>,
    pub range: Range,
}

#[derive(Debug, Clone, Default)]
pub struct RouteFact {
    pub handler_name: String,
    pub handler_range: Range,
    pub object_name: String,
    pub methods: Vec<Method>,
    pub path: PrefixValue,
    pub path_range: Option<Range>,
    /// UTF-16 width of the string prefix + opening quote(s) in the path literal.
    /// e.g. `"` → 1, `r"` → 2, `"""` → 3. `None` when path came from a constant.
    pub path_quote_width: Option<u32>,
    pub response_model: Option<String>,
    pub response_model_range: Option<Range>,
    /// Return type annotation `-> T` from the handler function (bare identifier only).
    /// Used as a fallback response model when `response_model=` kwarg is absent.
    pub return_annotation: Option<String>,
    pub status_code: Option<u16>,
    pub dependencies: Vec<String>,
    pub route_name: Option<String>,
    /// For a terminal `mount(path, callee(...))`: the callee expression text. The linker
    /// binds it to a workspace factory's app so the mount prefix reaches its routes.
    pub mount_callee: Option<String>,
    /// Source range of the `name=` kwarg string literal in the route decorator.
    pub route_name_range: Option<Range>,
    pub handler_params: Vec<String>,
    /// Per-param source ranges, aligned with `handler_params` (same indices).
    /// Used by the `route/arg-missing-param` rename quick fix.
    pub handler_param_ranges: Vec<Range>,
    /// Edit to insert a new handler parameter (see [`ParamInsert`]); `None` when unknown.
    pub param_insert: Option<ParamInsert>,
    /// Full span of the decorated definition: first decorator line start .. end of body.
    pub block_range: Range,
    pub operation_id: Option<String>,
    pub operation_id_range: Option<Range>,
    /// `summary=` string literal of the route decorator.
    pub summary: Option<String>,
    /// What FastAPI shows as the description: the decorator's `description=` literal, or
    /// (when absent) the first paragraph of the handler docstring.
    pub description: Option<String>,
    /// `deprecated=True`.
    pub deprecated: bool,
    /// `include_in_schema=False`.
    pub hidden_from_schema: bool,
    pub tags: Vec<String>,
    /// Handler params whose default is `Query()/Body()/Header()/Cookie()/...`.
    pub param_markers: Vec<ParamMarker>,
    /// Enclosing function name when declared inside a function; `None` at module level.
    pub scope: Option<String>,
    pub handler_has_splat_args: bool,
    pub handler_params_known: bool,
}

#[derive(Debug, Clone)]
pub struct ViewResponseFact {
    pub has_no_content_status: bool,
    pub non_none_return_ranges: Vec<Range>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub enum Method {
    #[default]
    Get,
    Post,
    Put,
    Patch,
    Delete,
    Head,
    Options,
    Trace,
    WebSocket,
    Mount,
}

impl std::fmt::Display for Method {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Method::Get => write!(f, "GET"),
            Method::Post => write!(f, "POST"),
            Method::Put => write!(f, "PUT"),
            Method::Patch => write!(f, "PATCH"),
            Method::Delete => write!(f, "DELETE"),
            Method::Head => write!(f, "HEAD"),
            Method::Options => write!(f, "OPTIONS"),
            Method::Trace => write!(f, "TRACE"),
            Method::WebSocket => write!(f, "WEBSOCKET"),
            Method::Mount => write!(f, "MOUNT"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct DepDef {
    /// True when the dependency is a class (parameters = `__init__` params).
    pub is_class: bool,
    pub name: String,
    pub node_id: NodeId,
    pub has_yield: bool,
    pub param_names: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct DepRef {
    pub name: String,
    /// Range of the entire `Depends(...)` expression.
    pub range: Range,
    pub is_called: bool,
    /// When `is_called`, the range of the inner call expression (e.g. `get_db()`).
    /// The remove-call fix replaces this range with just `name`.
    pub callee_range: Option<Range>,
    /// Name of the function or class body that contains this Depends call.
    /// None when at module scope.
    pub containing_func: Option<String>,
    /// NodeId of the containing function's name node.
    /// Set by the parser; used in build_dep_graph to avoid name-based lookup.
    pub caller_node_id: Option<NodeId>,
}

#[derive(Debug, Clone)]
pub struct TemplateRef {
    pub path: String,
    pub range: Range,
    /// Name of the env variable (declared in the same file) the call is made on.
    pub env_var: Option<String>,
}

/// One loader directory of a template environment, as far as it can be known statically.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TemplateDir {
    /// A literal path, resolved against the workspace root unless absolute.
    Literal(String),
    /// A path relative to the declaring file's directory (may contain `..`).
    FileRelative(String),
    /// Computed at runtime, or not a filesystem lookup at all.
    Unresolved,
}

#[derive(Debug, Clone)]
pub struct TemplateEnvDecl {
    pub dir_exprs: Vec<TemplateDir>,
    pub var_name: String,
    pub range: Range,
}

impl TemplateEnvDecl {
    /// True when every loader directory is statically known, so a miss in all of them
    /// proves a template absent.
    pub fn dirs_resolved(&self) -> bool {
        !self.dir_exprs.is_empty() && !self.dir_exprs.contains(&TemplateDir::Unresolved)
    }
}

/// The template files one environment can load, resolved at link time.
#[derive(Debug, Clone, Default)]
pub struct TemplateEnvIndex {
    /// Absolute loader roots in precedence order (safe code-derived, then configured).
    pub roots: Vec<std::path::PathBuf>,
    /// True when every loader directory is statically known and safe to scan, so a miss
    /// in `index` proves a template absent.
    pub resolved: bool,
    /// Root-relative path → file URI.
    pub index: HashMap<String, Uri>,
}

#[derive(Debug, Clone)]
pub struct TemplateUrlForSite {
    pub name: String,
    /// Range of the route-name string literal (for diagnostics and completion).
    pub string_range: Range,
    /// Keyword argument names present in the call (values are opaque — only names checked).
    pub kwarg_names: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ModelFact {
    pub name: String,
    pub range: Range,
    pub is_settings: bool,
}

/// A top-level class with bases that does not directly inherit a known model base.
/// The linker decides whether it is a model by following its bases transitively.
#[derive(Debug, Clone)]
pub struct DerivedClassFact {
    pub name: String,
    pub range: Range,
    /// Simple base names as written (`pkg.Base` → `Base`, `Base[T]` → `Base`); aliases unresolved.
    pub bases: Vec<String>,
}

/// A segment in a parsed f-string path. Used for precise best-effort matching (REQ-TLINK-03).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FStringSegment {
    /// A literal path component such as `/api/books/` or `/authors/`.
    Literal(String),
    /// An interpolated expression `{...}` — matches any single `{param}` trie segment.
    Wildcard,
}

#[derive(Debug, Clone)]
pub struct ClientCall {
    pub fixture_name: String,
    pub method: Method,
    pub path: String,
    /// When true, `path` is a static prefix extracted from a dynamic string (f-string, format call, etc.)
    /// and route matching uses `starts_with` instead of exact equality.
    pub is_prefix: bool,
    /// Total number of path segments inferred from the full dynamic path (when `is_prefix` is true).
    /// Computed by counting slashes across all static content in the path template + 1.
    /// Used by `match_prefix` to filter candidates with the wrong depth.
    pub path_depth: Option<usize>,
    /// Parsed segments of an f-string path, for precise segment-by-segment matching (REQ-TLINK-03).
    /// `None` for non-f-string paths. When present, `linking.rs` uses this instead of `is_prefix`.
    pub fstring_segments: Option<Vec<FStringSegment>>,
    /// Range of the entire call expression (used for goto + diagnostics).
    pub range: Range,
    /// Range of the path string content only (excluding quotes), for completion textEdit.
    pub path_range: Range,
}

#[derive(Debug, Clone)]
pub struct MiddlewareCall {
    /// True for entries of the `FastAPI(middleware=[...])` / `Starlette(middleware=[...])`
    /// constructor list (kept in list order); false for `add_middleware`/decorator (prepended).
    pub from_constructor: bool,
    pub app_name: String,
    pub source: MwSource,
    pub range: Range,
    /// Position just after the class argument — kwarg completion only fires past this point.
    pub kwargs_start: Option<Position>,
    /// Kwarg names already written in this call, for filtering.
    pub present_kwargs: Vec<String>,
    /// Enclosing function (`Class.method` inside a class) when the call sits in a function.
    pub scope: Option<String>,
}

#[derive(Debug, Clone)]
pub enum MwSource {
    Class(String),
    DecoratorFn(String),
}

#[derive(Debug, Clone)]
pub struct MwKwarg {
    pub name: String,
    /// Type annotation + default, e.g. `list[str] = []` or `str`.
    pub detail: Option<String>,
}

#[derive(Debug, Clone)]
pub struct MwClassDecl {
    pub class_name: String,
    pub kwargs: Vec<MwKwarg>,
    pub range: Range,
}

#[derive(Debug, Clone)]
pub struct OverrideSite {
    pub name: String,
    pub range: Range,
}

/// A `request.url_for(name, **kwargs)` or `obj.url_path_for(name, **kwargs)` call site.
#[derive(Debug, Clone)]
pub struct UrlForSite {
    pub name: String,
    pub kwarg_names: Vec<String>,
    /// True when a `**splat` argument was present; param-mismatch is suppressed when set.
    pub has_splat_kwargs: bool,
    pub range: Range,
    /// Range of the string content (excluding quotes) in the name argument; used for completions.
    pub name_range: Option<Range>,
}

/// A recognized env key lookup site (os.environ["KEY"], config("KEY"), etc.)
#[derive(Debug, Clone)]
pub struct EnvLookupSite {
    pub key: String,
    pub has_default: bool,
    pub loader: EnvLoader,
    /// Range of the entire lookup expression.
    pub range: Range,
    /// Range of the key string literal (including quotes).
    pub key_range: Range,
    /// Range covering only the key content (excluding opening/closing quote chars),
    /// ready to use as the textEdit replace range.
    pub replace_range: Range,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvLoader {
    OsEnviron,
    StarletteConfig,
    Environs,
    DotenvValues,
}

/// A declaration of an env file path found in code (starlette Config, load_dotenv, etc.)
#[derive(Debug, Clone)]
pub struct EnvFileDecl {
    pub path: String,
    pub loader: LoaderKind,
    pub range: Range,
}

#[derive(Debug, Clone)]
pub enum LoaderKind {
    StarletteConfig,
    PydanticSettings,
    Dotenv,
    Environs,
}

/// A pydantic-settings BaseSettings field binding.
#[derive(Debug, Clone)]
pub struct SettingsField {
    pub field_name: String,
    /// Resolved env key (field_name uppercased + prefix, or explicit alias)
    pub env_key: Option<String>,
    pub has_default: bool,
    pub range: Range,
}

/// A pydantic BaseSettings subclass with its declared fields.
#[derive(Debug, Clone)]
pub struct SettingsClassDecl {
    pub class_name: String,
    /// Direct superclass names as written in source (e.g. `["BaseSettings", "SomeMixin"]`).
    /// Used by the linker to resolve inherited fields across files.
    pub superclass_names: Vec<String>,
    pub env_prefix: Option<String>,
    pub env_file: Option<String>,
    pub fields: Vec<SettingsField>,
    pub range: Range,
}

// ── Pass-2 Linked snapshot ────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RouteId(pub String);

impl RouteId {
    pub fn new(uri: &Uri, handler_name: &str, method: &Method) -> Self {
        RouteId(format!("{}:{}:{}", uri.as_str(), handler_name, method))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NodeId {
    pub uri: Uri,
    pub range: Range,
}

#[derive(Debug, Clone)]
pub struct Location {
    pub uri: Uri,
    pub range: Range,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub enum ResolvedPath {
    Resolved(String),
    #[default]
    Unresolved,
}

#[derive(Debug, Clone)]
pub struct PathParam {
    pub name: String,
    pub converter: PathConverter,
}

#[derive(Debug, Clone)]
pub enum PathConverter {
    Str,
    Int,
    Float,
    Uuid,
    Path,
}

/// One hop of a route's include chain. `prefix` is everything that hop adds to the path
/// (include/mount prefix plus the router's own prefix; empty for the root app).
#[derive(Debug, Clone)]
pub struct ChainLink {
    pub prefix: String,
    pub object_name: String,
}

#[derive(Debug, Clone)]
pub struct RouteRecord {
    pub id: RouteId,
    pub ordinal: u32,
    pub name: String,
    pub method: Method,
    pub resolved_path: ResolvedPath,
    pub decorator_path: String,
    /// Include chain, outermost first (root app, …, the route's router). For an unresolved
    /// route only the hops whose prefix is known (a suffix of the chain, REQ-ROUTE-05):
    /// `join(chain prefixes) + decorator_path` is the known part of the path.
    pub chain: Vec<ChainLink>,
    pub handler: Location,
    pub path_params: Vec<PathParam>,
    pub response_model: Option<String>,
    pub response_model_range: Option<Range>,
    /// Fallback: handler return annotation `-> T` when `response_model=` kwarg is absent.
    pub return_annotation: Option<String>,
    pub dependencies: Vec<String>,
    pub middleware: Vec<String>,
    pub path_range: Option<Range>,
    /// UTF-16 width of the string prefix + opening quote(s) in the path literal.
    pub path_quote_width: Option<u32>,
    pub handler_params: Vec<String>,
    /// Per-param source ranges, aligned with `handler_params`.
    pub handler_param_ranges: Vec<Range>,
    /// Edit to insert a new handler parameter (see [`ParamInsert`]); `None` when unknown.
    pub param_insert: Option<ParamInsert>,
    /// Full span of the decorated definition: first decorator line start .. end of body.
    pub block_range: Range,
    pub operation_id: Option<String>,
    pub operation_id_range: Option<Range>,
    pub tags: Vec<String>,
    /// Handler params whose default is `Query()/Body()/Header()/Cookie()/...`.
    pub param_markers: Vec<ParamMarker>,
    /// Key `"{uri}#{app_name}"` of the root app this route is reachable from; `None` when no
    /// app reaches it (orphan router). Duplicate/shadow checks compare only same-root records.
    pub root_app: Option<String>,
    pub handler_has_splat_args: bool,
    /// True for decorator routes (params extracted from source); false for table-style routes.
    pub handler_params_known: bool,
}

#[cfg(test)]
impl RouteRecord {
    /// Test-only baseline: use `RouteRecord { field: .., ..RouteRecord::test_default() }`.
    pub fn test_default() -> Self {
        let uri: Uri = "file:///test.py".parse().expect("static test uri");
        Self {
            id: RouteId::default(),
            ordinal: 0,
            name: String::new(),
            method: Method::Get,
            resolved_path: ResolvedPath::Unresolved,
            decorator_path: String::new(),
            chain: vec![],
            handler: Location {
                uri,
                range: Range::default(),
            },
            path_params: vec![],
            response_model: None,
            response_model_range: None,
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
            handler_params_known: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ModelRecord {
    pub name: String,
    pub location: Location,
    pub is_settings: bool,
}

#[derive(Debug, Clone)]
pub struct EnvEntry {
    pub value: String,
    pub locations: Vec<Location>,
    pub from_process_env: bool,
}

#[derive(Debug, Clone)]
pub struct MwInit {
    pub location: Location,
    pub kwargs: Vec<MwKwarg>,
}

#[derive(Debug, Clone)]
pub struct ClientCallSite {
    pub method: Method,
    pub path: String,
    pub location: Location,
}

#[derive(Default)]
pub struct DepGraph {
    pub uses: HashMap<NodeId, Vec<NodeId>>,
    pub used_by: HashMap<NodeId, Vec<NodeId>>,
    pub override_sites: HashMap<NodeId, Vec<Location>>,
}

#[derive(Default)]
pub struct PathTrie {
    pub root: TrieNode,
}

#[derive(Default)]
pub struct TrieNode {
    pub literal: HashMap<String, TrieNode>,
    pub param: Option<(String, Box<TrieNode>)>,
    pub path_param: Option<(String, Box<TrieNode>)>,
    pub routes: Vec<RouteId>,
}

/// Declarations the linker confirmed for one file (`FileFacts::pending_decls`): routers and
/// apps built by a workspace class or factory imported from another file.
#[derive(Debug, Clone, Default)]
pub struct PromotedDecls {
    pub routers: Vec<RouterDecl>,
    pub apps: Vec<AppDecl>,
}

#[derive(Default)]
pub struct Linked {
    pub generation: u64,
    pub route_index: HashMap<RouteId, Vec<RouteRecord>>,
    pub route_names: HashMap<String, Vec<RouteId>>,
    pub path_trie: PathTrie,
    pub dep_graph: DepGraph,
    /// Maps each cycle-member `NodeId` to the ordered cycle it belongs to (REQ-DI-04).
    pub dep_cycle_map: HashMap<NodeId, Vec<NodeId>>,
    pub template_index: HashMap<String, Uri>,
    /// Per template environment `(declaring file, variable name)`: the roots and files that
    /// env really loads from. A ref bound to an env is checked only against this.
    pub template_envs: HashMap<(Uri, String), TemplateEnvIndex>,
    /// Every effective template root (safe code-derived roots first, then configured).
    pub template_roots: Vec<std::path::PathBuf>,
    pub model_index: HashMap<String, Vec<ModelRecord>>,
    pub env_index: HashMap<String, EnvEntry>,
    /// Keys present in any of the configured `settings_env_files`.
    /// Used by `settings/env-key-missing` to check required BaseSettings fields.
    pub env_file_keys: std::collections::HashSet<String>,
    pub middleware_classes: HashMap<String, Vec<MwInit>>,
    pub test_refs: HashMap<RouteId, Vec<ClientCallSite>>,
    /// Inverted index: call-site location → matched RouteIds (REQ-NAV-01 O(1) goto).
    pub call_site_index: HashMap<(Uri, Range), Vec<RouteId>>,
    /// Client calls `(file, ClientCall.range)` whose path is too dynamic to match a route
    /// (f-string with a dynamic first segment, empty dynamic prefix, several candidate
    /// routes). `test_unknown_paths` must stay silent for them (REQ-TLINK-03).
    pub ambiguous_client_calls: std::collections::HashSet<(Uri, Range)>,
    /// Dependency function names that are "proven" (have a yield or are bare refs).
    /// Precomputed at link time to avoid scanning all file_facts on every diagnostic request.
    pub proven_dep_names: std::collections::HashSet<String>,
    /// dep_name → param_names, precomputed for route/param-missing-arg checks.
    pub dep_params: HashMap<String, Vec<String>>,
    /// containing_func → dep fn names from handler-signature `Depends(...)` (nested-dep BFS).
    pub sig_deps_map: HashMap<String, Vec<String>>,
    /// Workspace-wide `X = Annotated[T, Depends(fn)]` aliases: alias → dep fn name.
    pub dep_type_aliases: HashMap<String, String>,
    /// containing_func → plain identifier param types (resolved through `dep_type_aliases`).
    pub plain_typed_params: HashMap<String, Vec<String>>,
    /// `(declaring file, router variable name)` pairs bound by at least one include
    /// (`include_router`, `mount`, `routes=[...]`). Used by `route/router-not-included`.
    pub included_routers: std::collections::HashSet<(Uri, String)>,
    /// True when at least one include target could not be resolved to a workspace router/app
    /// (dynamic expression, loop variable, attribute chain with no known binding).
    /// Suppresses `route/router-not-included` workspace-wide (REQ-DIAG-08).
    pub has_unresolved_include: bool,
    /// Last dotted segment of every include target that could not be bound (the name a
    /// router must carry to be that target). Narrows the `route/router-not-included`
    /// suppression: only same-named routers (and class/function-local ones) are silenced.
    pub unresolved_include_names: std::collections::HashSet<String>,
    /// True when at least one `mount(...)` target is not a workspace-defined app/router
    /// (library app, imported ASGI app). Gates `url/unknown-name` (REQ-DIAG-06).
    pub unresolvable_mounts: bool,
    /// True when at least one route record is `Unresolved` for an app-reachable or undeclared
    /// receiver (not a test fixture/parameter receiver). Gates `oauth2/*` and `test/unknown-path`
    /// (REQ-DIAG-21): an unlinked route may be the one a reference points at.
    pub has_unresolved_routes: bool,
    /// True when an include's target expression names no identifiable candidate (loop variable,
    /// function parameter, subscript/call result, `for r in ROUTERS: include_router(r)`).
    /// Per REQ-DIAG-08 this suppresses `route/router-not-included` workspace-wide.
    pub has_dynamic_include: bool,
    /// Per file: declarations that exist only after linking. Consumers that read
    /// `FileFacts::routers`/`apps` also read these (see `Linked::routers_of`).
    pub promoted_decls: HashMap<Uri, PromotedDecls>,
    /// Include-binding index of this link (import chains, declarations by file). Lets
    /// go-to-definition on an include target bind without rebuilding the context per request.
    /// `None` for hand-built snapshots.
    pub link_ctx: Option<Arc<crate::linking::LinkContext>>,
}

impl Linked {
    /// Routers declared in `facts`' file: the extracted ones plus linker-confirmed ones.
    pub fn routers_of<'a>(&'a self, facts: &'a FileFacts) -> impl Iterator<Item = &'a RouterDecl> {
        facts.routers.iter().chain(
            self.promoted_decls
                .get(&facts.uri)
                .into_iter()
                .flat_map(|p| p.routers.iter()),
        )
    }

    /// Apps declared in `facts`' file: the extracted ones plus linker-confirmed ones.
    pub fn apps_of<'a>(&'a self, facts: &'a FileFacts) -> impl Iterator<Item = &'a AppDecl> {
        facts.apps.iter().chain(
            self.promoted_decls
                .get(&facts.uri)
                .into_iter()
                .flat_map(|p| p.apps.iter()),
        )
    }
}

// ── WorkspaceState ────────────────────────────────────────────────────────────

pub struct WorkspaceState {
    // Pass-1: per-file, concurrent writes
    pub file_facts: DashMap<Uri, FileFacts>,
    pub file_sources: DashMap<Uri, String>,
    pub parse_trees: DashMap<Uri, Tree>,
    pub template_facts: DashMap<Uri, Vec<TemplateUrlForSite>>,
    pub env_file_entries: DashMap<Uri, Vec<crate::parsing::dotenv::DotenvEntry>>,
    pub open_docs: DashSet<Uri>,
    /// Last-applied textDocument version per URI (from didChange).
    /// Used to reject out-of-order or duplicate notifications.
    pub doc_versions: DashMap<Uri, i64>,

    // Pass-2: one immutable snapshot, atomically swapped
    pub linked: ArcSwap<Linked>,

    // Per-URI mutex: serializes document notifications for the same file (REQ-ARCH-08)
    pub doc_locks: DashMap<Uri, Arc<Mutex<()>>>,

    // Debounce: sender bumped on every pass-1 change; pass-2 task watches it
    pub link_tx: tokio::sync::watch::Sender<u64>,
    pub link_rx: tokio::sync::watch::Receiver<u64>,

    pub config: RwLock<ResolvedConfig>,
    pub generation: std::sync::atomic::AtomicU64,
    pub encoding: std::sync::atomic::AtomicU8,
    pub show_document_supported: std::sync::atomic::AtomicBool,
    pub code_lens_refresh_supported: std::sync::atomic::AtomicBool,
    /// Client advertised `completionItem.snippetSupport`.
    pub snippet_support: std::sync::atomic::AtomicBool,
    pub file_watch_dynamic_registration: std::sync::atomic::AtomicBool,
    pub work_done_progress_supported: std::sync::atomic::AtomicBool,
    pub can_create_files: std::sync::atomic::AtomicBool,
}

impl WorkspaceState {
    pub fn new(config: ResolvedConfig) -> Arc<Self> {
        let (link_tx, link_rx) = tokio::sync::watch::channel(0u64);
        Arc::new(Self {
            file_facts: DashMap::new(),
            file_sources: DashMap::new(),
            parse_trees: DashMap::new(),
            template_facts: DashMap::new(),
            env_file_entries: DashMap::new(),
            open_docs: DashSet::new(),
            doc_versions: DashMap::new(),
            linked: ArcSwap::new(Arc::new(Linked::default())),
            doc_locks: DashMap::new(),
            link_tx,
            link_rx,
            config: RwLock::new(config),
            generation: std::sync::atomic::AtomicU64::new(0),
            encoding: std::sync::atomic::AtomicU8::new(1), // 0=utf8, 1=utf16
            show_document_supported: std::sync::atomic::AtomicBool::new(false),
            code_lens_refresh_supported: std::sync::atomic::AtomicBool::new(false),
            snippet_support: std::sync::atomic::AtomicBool::new(false),
            file_watch_dynamic_registration: std::sync::atomic::AtomicBool::new(false),
            work_done_progress_supported: std::sync::atomic::AtomicBool::new(false),
            can_create_files: std::sync::atomic::AtomicBool::new(false),
        })
    }

    pub fn bump_generation(&self) -> u64 {
        let next = self
            .generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let _ = self.link_tx.send(next);
        next
    }

    pub fn current_generation(&self) -> u64 {
        self.generation.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Get (or create) the per-URI mutex for serializing document notifications.
    pub fn doc_lock(&self, uri: &Uri) -> Arc<Mutex<()>> {
        self.doc_locks
            .entry(uri.clone())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    pub fn set_encoding(&self, enc: crate::offset::Encoding) {
        let v = match enc {
            crate::offset::Encoding::Utf8 => 0,
            crate::offset::Encoding::Utf16 => 1,
        };
        self.encoding.store(v, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn get_encoding(&self) -> crate::offset::Encoding {
        match self.encoding.load(std::sync::atomic::Ordering::Relaxed) {
            0 => crate::offset::Encoding::Utf8,
            _ => crate::offset::Encoding::Utf16,
        }
    }
}

// ── Positions ─────────────────────────────────────────────────────────────────

pub fn range_from_node(
    node: tree_sitter::Node<'_>,
    src: &[u8],
    enc: crate::offset::Encoding,
) -> Range {
    Range {
        start: crate::offset::offset_to_position(src, node.start_byte(), enc),
        end: crate::offset::offset_to_position(src, node.end_byte(), enc),
    }
}
