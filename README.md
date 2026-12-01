# fastapi-lsp

[![CI](https://github.com/alex-oleshkevich/fastapi-lsp/actions/workflows/ci.yml/badge.svg)](https://github.com/alex-oleshkevich/fastapi-lsp/actions/workflows/ci.yml)
[![Release](https://github.com/alex-oleshkevich/fastapi-lsp/actions/workflows/release.yml/badge.svg)](https://github.com/alex-oleshkevich/fastapi-lsp/releases)

Language server for FastAPI and Starlette — routes, `Depends()` graph, `url_for`, Jinja templates, env/settings. One Rust binary, any LSP-capable editor. Static analysis only.

## Features

| | |
|---|---|
| **Diagnostics** | param mismatches, shadowed routes, unincluded routers, `Depends(fn())`, dep cycles, broken `url_for`, missing templates, undefined env keys, include before routes, prefix without or with trailing slash, path param marker, duplicate operation IDs, missing settings env keys |
| **Navigation** | test call → handler, `Depends()` chains both ways, template files, `.env` lines |
| **Hover** | route card: resolved path, router chain, response model, deps, middleware |
| **Completions** | route paths, `url_for` names, template paths, env keys; snippet stubs for routes, `Depends()` and `url_for` when the client supports snippets |
| **Symbols** | `GET /api/books/{book_id}` in the symbol picker |
| **Code lenses** | test count, dep usage, override count per handler |
| **Linked editing** | `{item_id}` in a path and the handler's `item_id` parameter are edited together |
| **Rename** | route `name=` (updates `url_for` and template references), path parameters, dependency functions; other symbols return no rename so pyright handles them |
| **Call hierarchy** | incoming and outgoing calls over the `Depends()` graph |
| **Highlight** | route name and `url_for` sites; path parameter and handler parameter, within one file |
| **Implementation** | dependency → its `dependency_overrides` sites |
| **File renames** | template renames rewrite `TemplateResponse("x.html")` and `{% extends %}` / `{% include %}` references (`workspace/willRenameFiles`) |
| **`check` CLI** | same diagnostics as a linter — `fastapi-lsp check .` |

Diagnostics are push-only: the server publishes them with `textDocument/publishDiagnostics` and does not offer pull diagnostics. They are republished only when their content changes. When the client does not support dynamic file-watch registration, the server watches project files itself.

## Installation

```bash
uv tool install fastapi-lsp
```

Or with pip:

```bash
pip install fastapi-lsp
```

Or download a pre-built binary from the [releases page](https://github.com/alex-oleshkevich/fastapi-lsp/releases).

## Editor setup

### Neovim

```lua
vim.lsp.config('fastapi_lsp', {
  cmd = { 'fastapi-lsp', 'lsp' },
  filetypes = { 'python', 'html', 'htmldjango' },
  root_markers = { 'pyproject.toml', 'fastapi-lsp.toml', '.git' },
  -- init_options = { entrypoint = 'app/main.py', source_roots = { 'src' }, features = { code_lens = false } },
})
vim.lsp.enable('fastapi_lsp')

-- Code lenses and inlay hints are opt-in in Neovim.
vim.lsp.codelens.enable(true)
vim.lsp.inlay_hint.enable(true)
```

Neovim 0.12 has no document link UI, so the document-link feature is not visible there.

### Helix

```toml
# ~/.config/helix/languages.toml
[language-server.fastapi-lsp]
command = "fastapi-lsp"
args = ["lsp"]

[[language]]
name = "python"
language-servers = ["pyright", "fastapi-lsp"]

[[language]]
name = "html"
language-servers = ["vscode-html-language-server", "fastapi-lsp"]

[[language]]
name = "jinja"
language-servers = ["fastapi-lsp"]
```

Pyright is listed first, so its hover and goto stay primary for Python files and fastapi-lsp's hover and goto are not used there. Helix has no code lens or document link UI, so those features are not visible.

### Zed

Install from the Zed extensions panel (`Cmd+Shift+X`) — search for **fastapi-lsp** and click Install. The extension only declares the server; Zed starts a non-default language server only for languages that list it. Add the server to each language you want it on in `~/.config/zed/settings.json` (the `"..."` entry keeps Zed's default servers running):

```jsonc
{
  "languages": {
    "Python": { "language_servers": ["pyright", "fastapi-lsp", "..."] },
    "HTML": { "language_servers": ["fastapi-lsp", "..."] },
    "Jinja2": { "language_servers": ["fastapi-lsp", "..."] }
  }
}
```

Without this, the server never starts.

For Python, list your regular language server (`pyright` above; use `basedpyright`, `pylsp`, `ty`, … if that is what you run) **before** `fastapi-lsp`. Zed sends rename, document highlight and linked editing requests only to the first server in the list that advertises them, so putting `fastapi-lsp` first would hide your Python server's symbol rename and highlights. With the order above, fastapi-lsp still serves the features other servers lack (diagnostics, completion of route names and paths, code lens, code actions, and so on). Keep `fastapi-lsp` first for `HTML` and `Jinja2`, where no other server competes for these features.

To turn off fastapi-lsp's own handling of the symbol-level features (rename, highlight, linked editing, call hierarchy, implementation, go to definition and references), set `"features": { "navigation": false }` in the initialization options. This also disables route and dependency navigation, so prefer the language-server ordering above.

The `HTML` and `Jinja2` entries let the server index template files, so `url_for` sites and template references in them resolve; the server does not filter by language itself.

Configure the server under `lsp.fastapi-lsp.initialization_options`. This is the supported configuration path; the `settings` key is not a supported configuration path for this server:

```jsonc
{
  "lsp": {
    "fastapi-lsp": {
      "initialization_options": { "templates": ["app/templates"] }
    }
  }
}
```

Zed turns code lenses and inlay hints off by default. To see the lenses and hints, enable them:

```jsonc
{
  "code_lens": "on",
  "inlay_hints": { "enabled": true }
}
```

## Configuration

Zero config for standard projects. Priority: `InitializationOptions` › `fastapi-lsp.toml` › `[tool.fastapi-lsp]` in `pyproject.toml`.

| Option | Default | |
|---|---|---|
| `entrypoint` | _(auto-detected)_ | main app file |
| `templates` | `[]` | Jinja template directories |
| `source_roots` | `[]` | extra import resolution roots |
| `env_files` | `[".env", ".env.example"]` | env key definitions |
| `settings_env_files` | `[".env", ".env.example", ".env.unittest"]` | env files checked for `BaseSettings` coverage |
| `process_env` | `false` | include server process env |
| `process_env_show_values` | `false` | show process-env values in hover |
| `client_fixtures` | `["client", "async_client"]` | pytest HTTP client fixture names |
| `env.ignore` | `[]` | env keys to suppress from diagnostics |
| `scan.ignore` | `[".beads", ".claude", ".codegraph", ".git", ".mypy_cache", ".nox", ".playwright-mcp", ".pytest_cache", ".ruff_cache", ".tox", ".venv", "__pycache__", "build", "dist", "env", "node_modules", "site-packages", "target", "venv"]` | directory names excluded from workspace scans (replaces, not extends, the default) |

Feature toggles — all `true` by default except `test_unknown_paths`:

| Toggle | Default |
|---|---|
| `diagnostics` | `true` |
| `completion` | `true` |
| `hover` | `true` |
| `navigation` | `true` |
| `code_actions` | `true` |
| `code_lens` | `true` |
| `symbols` | `true` |
| `inlay_hints` | `true` |
| `document_links` | `true` |
| `test_unknown_paths` | `false` |

Initialization options use the same keys. For example, `features = { code_lens = false }` turns code lenses off.

```toml
# fastapi-lsp.toml
entrypoint = "app/main.py"
templates = ["app/templates"]

[features]
code_lens = false

[check]
only = []
ignore = ["env/undefined-key"]

[scan]
ignore = [".beads", ".claude", ".codegraph", ".git", ".mypy_cache", ".nox", ".playwright-mcp", ".pytest_cache", ".ruff_cache", ".tox", ".venv", "__pycache__", "build", "dist", "env", "node_modules", "site-packages", "target", "venv", ".worktrees"]
```

## CLI

```
fastapi-lsp lsp [--tcp --address 127.0.0.1 --port 9257]
fastapi-lsp check [PATH ...] [--only CODES] [--ignore CODES] [--format text|json] [--fix]
fastapi-lsp routes [PATH] [--format text|json]
```

`fastapi-lsp lsp` serves over stdio by default; `--tcp` switches to TCP.

## Development

```bash
cargo build
cargo test
uv run --group dev pytest e2e/ -v
```

## License

MIT
