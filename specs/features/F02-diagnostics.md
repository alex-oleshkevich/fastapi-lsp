# F02 — Diagnostics

> **Status:** Draft
>
> **Version:** 0.5   ·   **Last updated:** 2026-08-04
>
> **Purpose:** The framework-semantic checks the server publishes: path-parameter mismatches, duplicate and shadowed routes, and `Depends` misuse — each with a stable code.
>
> **Depends on:** [F01-route-index](F01-route-index.md), [constitution](../constitution.md)   ·   **Related:** [F03-dependency-graph](F03-dependency-graph.md), [F05-templates](F05-templates.md)

> Requirement tag: **DIAG**

---

## 1. Purpose & Scope

These are the bugs a type checker can't see because they live in string literals and cross-file wiring. Every diagnostic here is *positively provable* from the index — constitution P4 is the gate each check must pass.

This spec covers the diagnostic catalog, severities, ranges, and the publishing rules. Template diagnostics live in [F05](F05-templates.md); dependency-cycle detection lives in [F03](F03-dependency-graph.md) — both follow the catalog conventions defined here.

## 2. Non-Goals / Out of Scope

- Type errors of any kind — Pylance/ty's job (P5).
- Style opinions (route naming, REST conventions). We diagnose *wrong*, not *ugly*.
- Quick fixes — owned by [F08](F08-code-actions.md).

## 3. Detailed Specification

### 3.1 Publishing rules

**REQ-DIAG-01 — Diagnostics are workspace-scoped and publish after pass 2.**

Cross-route checks (duplicates, shadows) can implicate a file the user isn't editing; after each relink the server re-publishes diagnostics for every file whose diagnostic set changed. Each diagnostic carries `source: "fastapi-lsp"` and its stable `code` from the catalog below.

The scope is the workspace, not the open document set. Closing a file clears nothing — a finding disappears only when a relink removes it or the file is deleted. And the server always publishes a (possibly empty) set for a newly opened file — a guarantee the e2e harness leans on as its "pass 2 ran" signal ([E17](../foundations/E17-testing.md)).

**REQ-DIAG-02 — Unresolved means silent.**

A route with an unresolved path participates in no cross-route check, and an unresolvable `Depends` target raises nothing. Silence over speculation (P4).

**REQ-DIAG-09 — Every diagnostic carries its related code.**

Whenever a check involves a second location, the diagnostic's `relatedInformation` points there with a one-line label — the colliding route (`duplicate`, `shadowed`, `duplicate-name`), the shadowing route, each cycle member (`di/cycle`), the route a `url_for` resolved to (`param-mismatch` names the handler whose params didn't match), the `.env.example` line for a copyable env key. Unreachable-code checks (`route/shadowed`, `route/router-not-included`) additionally set `DiagnosticTag.Unnecessary`, so editors fade the dead code. Each diagnostic's `data` field carries the machine-readable payload its paired quick fix needs ([F08](F08-code-actions.md)). That round-trip only happens when the client advertises `publishDiagnostics.dataSupport`; when it doesn't, the action handler recomputes the same inputs from the snapshot — a cheap pure lookup. `data` is an optimization, never a dependency.

### 3.2 The catalog

| Code | Severity | Fires when |
|---|---|---|
| `route/param-missing-arg` | Warning | A resolved path declares `{param}` but neither the handler signature nor any of its dependencies' signatures binds that name. |
| `route/arg-missing-param` | Hint | A path param goes unbound by handler and dependencies, *and* an unbound handler argument's name is within edit distance ≤ 2 of it — a likely rename near-miss. |
| `route/duplicate` | Warning | Two resolved routes share method + identical path pattern (param *names* may differ — `/books/{id}` duplicates `/books/{book_id}`). Trailing slashes are distinct patterns: `/books` and `/books/` never collide. |
| `route/shadowed` | Warning | A param-segment route is registered before a literal-segment route whose text its converter accepts (`/books/{id}` before `/books/featured`). Both ends are reported: the shadowing route, and the shadowed literal route, which is also tagged UNNECESSARY. `/books/{id:int}` shadows nothing non-numeric. |
| `route/router-not-included` | Warning | An `APIRouter` is defined but no `include_router`/`Mount` anywhere references it — its routes are unreachable. |
| `route/no-content-return` | Error | A route with literal decorator `status_code=204`, or a direct top-level `response.status_code = 204` assignment, returns a value other than `None`. |
| `di/depends-called` | Error | `Depends(fn())` where `fn` is provably a dependency, not a factory (the gate is REQ-DIAG-10) — the call's *return value*, produced once at import time, is passed where FastAPI expects the callable itself. The classic footgun. |
| `di/cycle` | Error | The dependency graph contains a cycle (detail in [F03 §3.4](F03-dependency-graph.md)). |
| `di/override-unused` | Information | An `app.dependency_overrides` entry whose key is not in the dependency graph — provably stale, typically after a rename (detail in [F03](F03-dependency-graph.md)). |
| `model/unknown-response-model` | Hint | The response model — `response_model=`, or the bare return annotation (`-> Book`) when the kwarg is absent — names a symbol that is neither in `model_index` nor imported from outside the workspace. Subscripted generics (`list[Book]`, `Optional[Book]`) check the inner symbol(s) and never fire when all of them resolve. Hint-severity because the index is deliberately shallow (P5). |
| `model/unknown-body-model` | Hint | A handler body-param annotation names an unknown CamelCase symbol — same gates as the create-model action ([F08 §3.4](F08-code-actions.md)), which it pairs with. |
| `route/duplicate-name` | Warning | Two routes with *different handlers* share a route name in the same namespace, and some `url_for` / `url_path_for` call uses that name. The later route is Warning; the earlier route is Hint and tagged UNNECESSARY. |
| `url/unknown-name` | Warning | A `url_for` string literal names no indexed route ([F01 §5.3](F01-route-index.md)). Starlette raises `NoMatchFound` at runtime on these. |
| `url/param-mismatch` | Warning | A `url_for` call's keyword arguments don't exactly cover the named route's path params — missing or extra names. |
| `tpl/missing-template` | Warning | A template reference matches no file under any template root ([F05](F05-templates.md)); suppressed when no roots exist (P4), includes the nearest-name suggestion at edit distance ≤ 2. |
| `env/undefined-key` | Information | An env lookup without a default names a key defined in no workspace env file (detail in [F09 §3.3](F09-env-settings.md)). Silent unless at least one env file is indexed. Suppressed for a built-in allowlist of well-known OS/CI vars (`HOME`, `PATH`, `PORT`, …), extensible via `env.ignore` ([E15](../foundations/E15-app-config.md)). |
| `test/unknown-path` | Warning | A test-client call's path matches no route in the index. **Opt-in** — disabled by default via `[features] test_unknown_paths = false` ([E15](../foundations/E15-app-config.md)) because 404-tests are legitimate. When enabled, fires on literal and unambiguously matched f-string paths ([F04 REQ-TLINK-04](F04-test-linking.md)); ambiguous f-string calls never fire. Message names the unmatched path and suggests nearest alternatives (edit-distance ≤ 1). |
| `oauth2/unknown-token-url` | Warning | A `tokenUrl` or `authorizationUrl` string in an OAuth2 security scheme call (`OAuth2PasswordBearer`, `OAuth2AuthorizationCodeBearer`, etc.) references a path that matches no route in the index. The URL is normalized before matching (relative paths get a leading `/`). Suppressed when the route set is incomplete (same gate as `url/unknown-name`). |
| `settings/env-key-missing` | Warning | A key declared by settings is absent from every indexed env file. Fires only when at least one env file is indexed; key comparison is case-insensitive. Not tagged UNNECESSARY. |
| `route/include-before-routes` | Warning | `include_router({router})` runs before routes are added to `{router}`, so those routes are not served. |
| `route/prefix-no-leading-slash` | Warning | A literal, non-empty router or include `prefix` does not start with `/`. |
| `route/prefix-trailing-slash` | Warning | A literal, non-empty router or include `prefix` ends with `/`. |
| `route/path-param-marker` | Warning | A path parameter is declared with a marker other than `Path()`. |
| `route/duplicate-operation-id` | Warning | Two routes in the same root app share an `operation_id`. Both ends are reported. |

### 3.3 The checks in detail

**REQ-DIAG-03 — `route/param-missing-arg` anchors to the path string.**

The squiggle covers the `{param}` segment inside the decorator's path literal — not the whole decorator — with message `path parameter '{book_id}' has no matching function parameter`. The check compares the *resolved* path's params against the handler signature, so prefix-contributed params (rare, but legal via router prefixes) count too.

Dependencies can consume path params, so the check searches them before firing: `def get_book(user=Depends(verify_owner))` is clean when `verify_owner(book_id: int)` binds the name — the dependency graph ([F03](F03-dependency-graph.md)) already knows the answer. Severity is Warning, not Error: FastAPI starts and serves such a route; the value is simply never injected.

**REQ-DIAG-04 — `route/arg-missing-param` is a rename near-miss heuristic.**

A handler parameter with no default isn't a path-binding mistake. In FastAPI it's a *required query parameter* — perfectly idiomatic, never wrong on its own. So an unmatched argument alone proves nothing, and we never flag it alone (P4).

The check fires only when two signals line up: the route has a path param that no handler or dependency argument binds, *and* the unbound argument's name is within edit distance ≤ 2 of that param. That pairing is the fingerprint of a half-finished rename. Severity is Hint — a nudge, not an accusation.

**REQ-DIAG-05 — `route/duplicate` and `route/shadowed` report both ends.**

Each diagnostic carries `relatedInformation` pointing at the other route's decorator, so the user can jump between the two collision sites.

The shadow check is converter-aware: a param segment shadows a literal segment only if its converter accepts the literal text. `str` and `path` accept anything; `int`, `float`, and `uuid` are checked syntactically — `/books/{id:int}` does **not** shadow `/books/featured`, because `featured` is no integer. Registration order follows chain order — includes in source order, then decorator source order within a router — read from the registration ordinal pass 2 stamps on each `RouteRecord` ([E07](../foundations/E07-data-model.md)).

Converter rules for shadowing: `str` accepts any non-empty segment; `path` accepts anything; `int` accepts digits; `float` accepts digits with an optional fraction; `uuid` accepts UUID-format text. A converter outside this set never shadows.

**REQ-DIAG-06 — The `url/*` checks suppress when the route set is incomplete.**

Both checks run on every `url_for` site — Python code *and* template files ([F05 REQ-TPL-06](F05-templates.md)). `url/unknown-name` fires only when every route source in the workspace is indexable. Named terminal mounts don't spoil that: their names are indexed with a synthetic `{path:path}` param ([F06](F06-starlette-routing.md) REQ-STAR-04), so `url_for('static', …)` resolves like any other name. Only an *unnamed or unresolvable* mounted app — a third-party ASGI app we can't see into — could register names invisibly; when one exists, absence is unprovable and the check stays silent (P4). `url/param-mismatch` has no such gate — once the name *does* match an indexed route, its path params are known exactly. The mismatch message lists both sides: `url_for('get_book') missing path param 'book_id'`. Kwargs with non-literal names (`**params`) suppress the check for that call.

**REQ-DIAG-07 — `route/duplicate-name` keys on handlers, not records.**

The name index maps one name to many route records legitimately: stacked method decorators, a router mounted twice, a multi-method `api_route` all produce several records for *one* handler and *one* honest name. The check therefore fires only when a name's records span **two or more distinct handlers within the same namespace** — names under different named Mounts are fully qualified (`admin:dashboard`, per [F01](F01-route-index.md) REQ-ROUTE-10) and never collide across namespaces. That same-namespace, distinct-handler case is where `url_for("name")` silently picks whichever registered first. The diagnostic anchors on each colliding route's `name=` kwarg (or the handler's `def` line when the name was defaulted from the function name), with `relatedInformation` pointing at the other holder(s). Like the other name-based checks, it needs no unresolved-path gate: names are prefix-independent (REQ-ROUTE-10).

**REQ-DIAG-08 — `route/router-not-included` fires on orphan routers, with escape hatches.**

The check anchors on the `APIRouter(...)` assignment when, after a complete scan, no include or mount edge (alias-aware, [E07 REQ-IDX-06](../foundations/E07-data-model.md)) resolves to it. Two suppressions keep it honest: the router's name appearing in an `__all__` literal (a deliberate library export), and any `Unresolved` include target existing in the workspace (the orphan might be *that* target — absence isn't proven). This diagnostic is the *explanation* for the router's routes showing `⟨unresolved⟩` paths; one squiggle at the cause beats one per route.

**REQ-DIAG-21 — `oauth2/unknown-token-url` checks security-scheme URL strings against the route index.**

The check fires on `tokenUrl` and `authorizationUrl` kwargs inside recognized OAuth2 class calls when the normalized path matches no resolved route. Normalization mirrors FastAPI's runtime: relative URLs (`"token"`) become absolute (`"/token"`) by prepending `/`. The check is gated on route-set completeness — suppressed while any `Unresolved` route exists in the workspace (same gate as `url/unknown-name`, REQ-DIAG-06) — so a scan in progress or a partially-known codebase never produces false positives. Squiggle covers the string literal node (including quotes).

**REQ-DIAG-10 — `di/depends-called` requires proof the callee is a dependency, not a factory.**

A call inside `Depends(...)` proves nothing by itself. `Depends(require_role("admin"))` — a factory returning the actual dependency — is correct, documented FastAPI, and it's how most real apps parameterize permission checks. Flagging every `Depends(<call>)` would squiggle them all.

So the check fires only when the called name resolves to a workspace function that is provably a dependency itself: it contains `yield` (a generator dependency's return value can never stand in for the callable), or it appears elsewhere in the workspace as a bare `Depends(name)` (the codebase itself treats it as the dependency). Unresolvable callees and factory-shaped functions stay silent (P4).

**REQ-DIAG-22 — `route/no-content-return` rejects response content for statically-known 204 views.**

The check fires once per non-`None` return expression when a recognized route decorator has literal `status_code=204`, including `api_route`, or the view body directly assigns literal `204` to `response.status_code`. Bare `return`, `return None`, implicit fallthrough, raises, and returns inside nested functions are clean. A status assignment nested under `if`, loops, `try`, `with`, or another compound statement is flow-dependent and produces no finding. Stacked route decorators share one view-response fact, so a return receives one diagnostic even when several decorators use 204. The squiggle covers the returned expression.

**REQ-DIAG-23 — `route/include-before-routes` flags routers included too early.**

When `include_router(router)` runs before routes are added to `router`, those routes are not served. Message: ``include_router({router}) runs before routes are added to {router}; those routes are not served.``. Warning.

**REQ-DIAG-24 — prefix checks apply only to literal prefixes.**

`route/prefix-no-leading-slash` and `route/prefix-trailing-slash` inspect only literal, non-empty `prefix=` strings on `APIRouter` and `include_router`. Both are Warning.

**REQ-DIAG-25 — `route/path-param-marker` rejects non-`Path` markers on path parameters.**

A path parameter declared with a marker other than `Path()` fires a Warning. Message: ``Path parameter {name} cannot be declared with {kind}().``.

**REQ-DIAG-26 — `route/duplicate-operation-id` reports both ends.**

Two routes in the same root app that share an `operation_id` each get a Warning. Message: ``Duplicate operation_id: {op}.``.

**REQ-DIAG-27 — env-key gates.**

`env/undefined-key` is silent unless at least one env file is indexed. `settings/env-key-missing` fires only under the same condition, compares keys case-insensitively, and is never tagged UNNECESSARY.

## 4. Examples & Use Cases

One worked example per code. The `~~~` marker shows where the squiggle lands; the comment is the message.

```python
# route/param-missing-arg — squiggle on the {param} segment
@router.get("/{book_id}")
#            ~~~~~~~~~  path parameter 'book_id' has no matching function parameter
def get_book(book: int): ...

# route/arg-missing-param — squiggle on the near-miss parameter (Hint severity)
@router.get("/{book_id}")
def get_book(book_idd: int): ...
#            ~~~~~~~~  'book_idd' matches no path parameter — did you mean 'book_id'?

# route/duplicate — both decorators squiggled, relatedInformation links them
@router.get("/{book_id}")
def get_book(book_id: int): ...
@router.get("/{id}")
#            ~~~~~  duplicate of GET /api/books/{book_id} (param names differ, pattern is the same)
def get_book_again(id: int): ...

# route/shadowed — the unreachable literal route is squiggled
@router.get("/{book_id}")
def get_book(book_id: int): ...
@router.get("/featured")
#            ~~~~~~~~~  Shadowed route: /api/books/featured. Shadowed by /api/books/{book_id}.
def featured(): ...

# route/duplicate-name — name kwarg (or def line) squiggled on both holders
@router.get("/old", name="get_book")
#                        ~~~~~~~~~~  route name 'get_book' also used by get_book in books.py:12
def legacy(): ...

# route/router-not-included — the assignment is squiggled
admin_router = APIRouter(prefix="/admin")
# ~~~~~~~~~~~~  router is never included: no include_router or Mount references it

# route/no-content-return — the returned response content is squiggled
@router.delete("/{book_id}", status_code=204)
def delete_book(book_id: int):
    return {"deleted": book_id}
#          ~~~~~~~~~~~~~~~~~~~~  HTTP 204 No Content route must return None

# di/depends-called — the call is squiggled
def list_books(db = Depends(get_db())):
#                           ~~~~~~~~  get_db is called here; its return value, created once
#                                     at import, is passed where FastAPI expects the callable
    ...

# di/cycle — the Depends argument continuing the cycle, per member
def get_a(b = Depends(get_b)): ...
#                     ~~~~~  dependency cycle: get_a → get_b → get_a

# model/unknown-response-model — the kwarg value (Hint severity)
@router.get("/", response_model=BookOut)
#                               ~~~~~~~  'BookOut' is not a known model in this workspace

# url/unknown-name — the name string
request.url_for("get_bok")
#                ~~~~~~~  no route is named 'get_bok' (did you mean 'get_book'?)

# url/param-mismatch — the call's argument list
request.url_for("get_book")
#               ~~~~~~~~~~  url_for('get_book') missing path param 'book_id'

# tpl/missing-template — the template string
templates.TemplateResponse(request, "book_lst.html", ctx)
#                                    ~~~~~~~~~~~~~~  template 'book_lst.html' not found under
#                                                    any template root (did you mean 'book_list.html'?)

# env/undefined-key — the key string (Information severity)
timeout = os.getenv("APP_TIMEOUT")
#                    ~~~~~~~~~~~  'APP_TIMEOUT' is not defined in workspace env files (.env, .env.example)

# model/unknown-body-model — the annotation (Hint severity)
@router.post("/")
def create_book(book: BookCreate): ...
#                     ~~~~~~~~~~  'BookCreate' is not a known model in this workspace
```

## 5. Edge Cases & Failure Modes

- Param mismatch in an *unresolved* route → the param check still runs (it only needs decorator path + signature); only cross-route checks are skipped.
- `*args`/`**kwargs` in a handler → suppresses `route/param-missing-arg` for that handler (the param may bind dynamically).
- Two mounts of the same router under different prefixes → not duplicates; patterns differ.
- Same path, different methods → never a duplicate.
- `# noqa` comments are case-insensitive. A bare `# noqa` suppresses every diagnostic on its line; `# noqa: codes` suppresses only the listed codes, compared case-insensitively.

## 6. Open Questions & Decisions

- ~~**OQ-DIAG-1**~~ — **Decision:** Warning. Shadowed routes are almost always bugs. Downgrade to Information only if dogfooding surfaces intentional shadowing patterns.
- **Decision (resolves OQ-DIAG-2)** — Code actions are specified in [F08-code-actions](F08-code-actions.md); quick fixes for `di/depends-called`, `route/param-missing-arg`, and `route/arg-missing-param` ship with M2 alongside their checks.

## Data Shapes & Code Map

Every check is a pure function with one shape; the code enum keeps the catalog and the CLI's `--only`/`--ignore` honest:

```rust
// src/cli.rs
pub struct DiagCode(pub String);   // FromStr validates against KNOWN_CODES; every code is listed in §3.2

pub struct Finding { pub uri: Uri, pub range: Range, pub code: DiagCode, pub severity: Severity,
                     pub message: String, pub related: Vec<(Location, String)>,
                     pub tags: Vec<DiagnosticTag>, pub data: Option<serde_json::Value> }

pub fn compute(state: &WorkspaceState, uri: &Uri, env_ignore: &[String]) -> Vec<Diagnostic>;
```

Files: `features/diagnostics.rs` (dispatch, `Finding → lsp_types::Diagnostic`), one private module per check family (`checks/routes.rs`, `checks/di.rs`, `checks/url.rs`, …). `Finding` is also the `check` subcommand's unit of output ([F17](F17-cli.md) REQ-CLI-04).

## 7. Cross-References

- **Depends on:** [F01](F01-route-index.md) — resolved paths and the trie; [constitution](../constitution.md) — P4/P5 gates.
- **Related:** [F03](F03-dependency-graph.md) — `di/cycle`; [F05](F05-templates.md) — `tpl/missing-template`; [E17](../foundations/E17-testing.md) — broken fixtures asserting these positions.

## 8. Changelog

- **2026-08-04** — v0.5 code-alignment pass: catalog adds `settings/env-key-missing`, `route/include-before-routes`, `route/prefix-no-leading-slash`, `route/prefix-trailing-slash`, `route/path-param-marker`, `route/duplicate-operation-id` (REQ-DIAG-23–27); `route/shadowed` documented as two-ended with converter rules; `route/duplicate-name` gated on `url_for` use, earlier route as Hint; `DiagCode` shape follows `KNOWN_CODES` in `src/cli.rs`.
- **2026-08-04** — Added `route/no-content-return` (REQ-DIAG-22): literal decorator and unconditional response assignments require `None`; conditional assignments stay silent.
- **2026-06-12** — v0.3 review pass (P4 compliance): `route/arg-missing-param` narrowed to a rename near-miss heuristic at Hint severity (a required no-default param is an idiomatic query parameter); `di/depends-called` gated on proof the callee is a dependency (REQ-DIAG-10) — factories stay silent; `route/param-missing-arg` searches dependency signatures and drops to Warning; `route/shadowed` converter-aware with the E07 registration ordinal; `route/duplicate` treats trailing slashes as distinct patterns; `model/unknown-response-model` handles subscripted generics and bare return annotations; `env/undefined-key` OS/CI allowlist; REQ-DIAG-06 gate narrowed to unnamed/unresolvable mounts; new `di/override-unused`; diagnostics workspace-scoped with always-publish-on-open; `data` payloads downgraded to optimization (REQ-DIAG-09).
- **2026-06-12** — Added `route/router-not-included` (REQ-DIAG-08, with `__all__` and unresolved-include suppressions); §4 expanded into a worked example per code with squiggle positions and messages.
- **2026-06-12** — Doc-verification fixes: precise `di/depends-called` failure mode; `route/duplicate-name` scoped to same-namespace collisions (named Mounts qualify names).
- **2026-06-12** — Added `route/duplicate-name` (REQ-DIAG-07): fires across distinct handlers only, so stacked decorators and double mounts stay clean.
- **2026-06-12** — Added `env/undefined-key` row → [F09](F09-env-settings.md).
- **2026-06-12** — Added `url/unknown-name` and `url/param-mismatch` with the incomplete-route-set gate (REQ-DIAG-06); resolved OQ-DIAG-2 → [F08](F08-code-actions.md).
- **2026-06-12** — Initial draft: catalog of eight codes, publishing rules, conservatism gates.
