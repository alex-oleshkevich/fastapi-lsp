# F17 — CLI

> **Status:** Draft
>
> **Version:** 0.3   ·   **Last updated:** 2026-08-04
>
> **Purpose:** The binary's command-line surface: the `lsp` subcommand (stdio or TCP transport), the `check` subcommand (the same diagnostics engine running as a standalone linter), and the `routes` subcommand (the resolved route index).
>
> **Depends on:** [E01-architecture](../foundations/E01-architecture.md), [F02-diagnostics](F02-diagnostics.md)   ·   **Related:** [E15-app-config](../foundations/E15-app-config.md)

> Requirement tag: **CLI**

---

## 1. Purpose & Scope

One binary, three subcommands. `lsp` is the long-running server an editor spawns; `check` runs the identical scan-link-diagnose pipeline once over a path and prints what it found — CI and pre-commit get the same findings the editor shows, by construction, because both modes call the same `features::diagnostics` code; `routes` prints the resolved route index.

## 2. Non-Goals / Out of Scope

- Watch mode for `check` — run it again; the editor is the watch mode.
- A dry-run mode for `check --fix` — fixes are applied in place (see REQ-CLI-05).

## 3. Detailed Specification

### 3.1 `fastapi-lsp lsp`

**REQ-CLI-01 — The server subcommand selects a transport.**

```
fastapi-lsp lsp                                  # default; stdio; what editors spawn
fastapi-lsp lsp --tcp --address 127.0.0.1 --port 9257
```

Stdio is the default when `--tcp` is absent. `--tcp` serves the LSP JSON-RPC stream over a TCP socket for debugging and remote-editor setups; `--address` defaults to `127.0.0.1` and `--port` to `9257`. `--address` and `--port` require `--tcp`. `lsp` has no `--stdio` flag; passing it is a usage error. (LSP defines no HTTP transport, so there is none here.)

For compatibility with editor configs that assume the older shape, the top-level `--stdio` flag (hidden from `--help`) is accepted without a subcommand and runs the `lsp` server over stdio. Running the binary with no subcommand and no `--stdio` also runs `lsp` over stdio.

### 3.2 `fastapi-lsp check`

**REQ-CLI-02 — `check` runs the diagnostics pipeline once and reports.**

```
fastapi-lsp check [PATH] [--only CODES] [--ignore CODES] [--format text|json] [--fix]
```

`PATH` defaults to `.`. It is canonicalized first; a nonexistent path is a usage error (`error: path does not exist: …`, exit `2`).

- **Workspace root.** A directory `PATH` is its own workspace root; the search does not climb. A file `PATH` resolves the workspace by climbing to the nearest ancestor containing `pyproject.toml` or `.git`; if neither exists, the file's own parent directory is the root. Cross-file linking always uses that workspace root.
- **Scope.** The run is scan → link → every [F02](F02-diagnostics.md) check → `# noqa` filtering → code filters → print → exit. When `PATH` is a single file, only findings located in that file are printed.
- `--only route/duplicate,di/cycle` — run only these codes. `--ignore env/undefined-key` — run all but these. Codes are validated against the known code list; an unknown code is a usage error (`error: unknown diagnostic code '…'; valid codes are: …`, exit `2`).
- `--only` and `--ignore` together is a usage error (`error: --only and --ignore are mutually exclusive`, exit `2`).
- Findings are sorted by file URI, line, character, then code.
- Exit code `1` when any diagnostic of severity Warning or Error remains, `0` otherwise (Hint and Information never fail a build).

> **Not yet wired:** [E15](../foundations/E15-app-config.md) describes a `[check]` config table that supplies default `only`/`ignore`. The config layer parses and merges it, but `check::run` does not read it yet. Until it does, only the command-line flags filter codes (see OQ-CLI-3).

**REQ-CLI-03 — Output formats.**

`text` (default) prints one finding per line on stdout, in the form `{path}:{line}:{col}: {code} {message}`. Line and column are 1-based. `path` is relative to the current directory when the file is under it. When a finding has related information, each related location follows on its own line as `  --> {path}:{line}:{col}`:

```
app/routers/books.py:14:13: route/duplicate Duplicate route: GET /api/books/{book_id}.
  --> app/routers/books.py:9:13
```

A summary goes to stderr:

- `All checks passed.` when nothing is found.
- `Found N error(s) and M warning(s).` when both are present; otherwise `Found N error(s).`, `Found N warning(s).`, or `Found N notice(s).` for the Hint/Information-only case.

`json` emits one JSON object per finding, one per line, with keys `file` (the file's `file://` URI, not a path), `range` (LSP range), `severity` (`error`, `warning`, `info`, `hint`, or `note`), `code`, `message`, and `related` (an array of `{uri, range, message}`). In `--fix` mode each object also carries `"applied": false`.

### 3.3 `fastapi-lsp check --fix`

**REQ-CLI-05 — `--fix` applies deterministic quick fixes in-place.**

```
fastapi-lsp check PATH --fix [--only CODES] [--ignore CODES]
```

Only quick fixes with a single right answer are applied. Fixes are collected from the findings that survive the code filters, grouped by file, and written bottom-up:

- `di/depends-called` — rewrite `Depends(fn())` to `Depends(fn)`.
- `route/arg-missing-param` — rename a handler parameter to an unbound path parameter, when the two names are within edit distance 2 and the rename is provably safe (signature and body). When it is not safe, no rename is applied.
- `route/param-missing-arg` — add a handler parameter `name: str` for the unbound path parameter, at the route's parameter insertion point. It does not add a path segment.

Fixes that require a choice are not applied.

When at least one fix is applied, stderr gets `Applied N fix(es).` and the diagnostics are re-analyzed once. The exit code reflects the findings that remain after that re-analysis, using the same rules as `check` (`0` clean or only Hint/Information, `1` Warning/Error remains, `2` usage error). There is no dry run: the edits are written to disk.

The fix logic lives in a shared layer (`src/fixes.rs`) that produces plain file edits (`FileFix { uri, diag_range, path, edits: Vec<(Range, String)> }`), not a `WorkspaceEdit`. `collect_fixes` builds them from the workspace state, and `apply_fixes_to_file` applies them. The rename logic is shared with the LSP code-action path (`src/features/code_actions.rs`). In `--format json` fix mode, each object carries `"applied": false`; the field is reserved and is always `false`.

### 3.4 `fastapi-lsp routes`

**REQ-CLI-06 — `routes` prints the resolved route table.**

```
fastapi-lsp routes [PATH] [--format text|json]
```

`PATH` defaults to `.` and is resolved to a workspace root the same way as `check` (REQ-CLI-02). For each route in the index, one row: HTTP method, fully-resolved path, handler function name, and source location (`file:line`). Records are sorted by ordinal, then name. Unresolved routes show `⟨unresolved⟩` as the path, with the decorator's literal path shown alongside. `text` (default) is a fixed-width table; `json` emits one object per route per line with keys `method`, `path`, `name`, `handler` (display path), and `line`.

```
GET     /api/books               list_books       app/routers/books.py:8
GET     /api/books/{book_id}     get_book         app/routers/books.py:14
POST    /api/books               create_book      app/routers/books.py:22
```

Exit `0` after printing, including when there are no routes. Exit `2` when `PATH` does not exist (`error: path does not exist: …`).

### 3.5 Shared engine

**REQ-CLI-04 — `check`, `check --fix`, and the LSP server share one diagnostics implementation.**

`check` constructs the same `WorkspaceState`, runs the same pass 1/pass 2, and calls the same pure diagnostic functions. No check may exist in one mode and not the other; the e2e suite asserts the parity on the broken fixtures ([E17](../foundations/E17-testing.md)). Fix logic lives in `src/fixes.rs` and is shared between `check --fix` and the LSP code-action path.

## 4. Examples & Use Cases

CI runs `fastapi-lsp check . --ignore env/undefined-key` — the env hints are noise in CI where no `.env` is checked out, but the route and dependency checks gate the merge. Locally you run `fastapi-lsp check app/routers/books.py` after a refactor and get the same findings your editor was showing for that file, while cross-file links still resolve against the enclosing project.

## 5. Edge Cases & Failure Modes

- `PATH` is a single file inside a larger project → the *workspace* is the nearest enclosing `pyproject.toml`/`.git` directory, so cross-file linking works; only findings located in `PATH` are printed.
- `PATH` is a single file with no `pyproject.toml` or `.git` above it → the file's parent directory is the workspace root.
- Unknown code in `--only`/`--ignore` → exit 2 with the list of valid codes; silent typos would silently skip checks.
- `--only` with `--ignore` → exit 2.
- `PATH` does not exist → exit 2 (`check` and `routes`).
- No findings → `All checks passed.` on stderr and exit 0. A path with no FastAPI or Starlette code is not a special case; it simply produces no findings.

## 6. Open Questions & Decisions

- ~~**OQ-CLI-1**~~ — **Decision:** Implement `check --fix` (REQ-CLI-05, shared engine REQ-CLI-04). Fix logic extracted to `src/fixes.rs` shared with the LSP code-action path.
- ~~**OQ-CLI-2**~~ — **Decision:** Implement `fastapi-lsp routes` (REQ-CLI-06). Near-zero marginal cost over the existing route index.
- **OQ-CLI-3** — Wire the `[check]` config table (default `only`/`ignore`) into `check::run`, so E15's description holds. Open until it lands; REQ-CLI-02 states the current behavior.

## Data Shapes & Code Map

```rust
// src/cli.rs — clap derive
pub struct Cli { pub command: Option<Command>, pub stdio: bool /* hidden alias for `lsp` */ }
pub enum Command { Lsp(LspArgs), Check(CheckArgs), Routes(RoutesArgs) }
pub struct LspArgs    { pub tcp: bool, pub address: IpAddr /* default 127.0.0.1; requires tcp */, pub port: u16 /* default 9257; requires tcp */ }
pub struct CheckArgs  { pub path: PathBuf /* default "." */, pub format: OutputFormat,
                        pub only: Vec<DiagCode>, pub ignore: Vec<DiagCode> /* comma-delimited */, pub fix: bool }
pub struct RoutesArgs { pub path: PathBuf /* default "." */, pub format: OutputFormat }
pub enum OutputFormat { Text, Json }
pub struct DiagCode(pub String);                        // FromStr validates against KNOWN_CODES

// src/main.rs — dispatch
// Command::Check → check::run(args) -> i32 ; Command::Routes → routes::run(args) -> i32

// src/check.rs
pub fn run(args: CheckArgs) -> i32;                     // 0 clean · 1 findings ≥ Warning · 2 usage error

// src/routes.rs
pub fn run(args: RoutesArgs) -> i32;                    // 0 · 2 usage error

// src/fixes.rs
pub struct FileFix { pub uri: Uri, pub diag_range: Range, pub path: PathBuf, pub edits: Vec<(Range, String)> }
pub fn collect_fixes(state: &WorkspaceState) -> Vec<FileFix>;
pub fn apply_fixes_to_file(…);                          // bottom-up edits, writes the file
```

Files: `main.rs` (entry and dispatch), `cli.rs` (clap structs; `DiagCode` implements `FromStr` over `KNOWN_CODES`, which rejects unknown codes at argument-parse time, per [F02](F02-diagnostics.md)'s code list), `check.rs` (one-shot pipeline and printers), `routes.rs` (route table printer), `fixes.rs` (fix collection and application). `find_workspace_root` is shared between `check` and `routes`.

## 7. Cross-References

- **Depends on:** [E01](../foundations/E01-architecture.md) — the shared pipeline; [F02](F02-diagnostics.md) — the codes and severities.
- **Related:** [E15](../foundations/E15-app-config.md) — the `[check]` config table (not yet read by `check`, see OQ-CLI-3); [E17](../foundations/E17-testing.md) — parity tests.

## 8. Changelog

- **2026-08-04** — v0.3: resynced with the shipped CLI. `lsp` has no `--stdio` flag (stdio is the default; top-level `--stdio` kept as a hidden alias). `check` path defaults to `.`, canonicalizes, and climbs from files to `pyproject.toml`/`.git`. Text and JSON output formats, summary lines, and exit rules documented as implemented. `check --fix` documented as applying edits in place (no dry run) with the real fix set; the path-segment fix was removed. `routes` documented: exit 2 on a missing path, sort order, JSON keys. `[check]` config wiring recorded as open (OQ-CLI-3).
- **2026-06-12** — v0.2: renamed `--http` to `--tcp` — LSP JSON-RPC over a TCP socket; there is no HTTP transport. Added OQ-CLI-2: a `fastapi-lsp routes` route-table subcommand.
- **2026-06-12** — Initial draft: `lsp` transports, `check` with code filters and text/json output, shared-engine rule.
