"""Protocol-hardening e2e tests: encoding, sync, URIs, config, republish, noqa, lifecycle."""
from __future__ import annotations

import asyncio
import time
from pathlib import Path
from urllib.parse import quote, unquote

import pytest
import pytest_lsp
from lsprotocol import types

from conftest import (
    SERVER_BIN,
    caps_with,
    change_text,
    codes,
    eventually,
    init_session,
    open_text,
    recording_client,
    rng,
    settle,
    symbol_uri,
    wait_for_diagnostics,
    workspace_symbols,
    write_project,
)

APP_HEADER = "from fastapi import FastAPI\napp = FastAPI()\n"
ROUTE_MISSING_ARG = APP_HEADER + '@app.get("/items/{item_id}")\ndef get_item():\n    pass\n'
ROUTE_FIXED = APP_HEADER + '@app.get("/items/{item_id}")\ndef get_item(item_id: int):\n    pass\n'


@pytest_lsp.fixture(config=pytest_lsp.ClientServerConfig(
    server_command=[str(SERVER_BIN)],
    client_factory=recording_client,
))
async def client(lsp_client: pytest_lsp.LanguageClient):
    """Un-initialized client; each test chooses its own root and capabilities."""
    yield lsp_client
    await lsp_client.shutdown_session()


def _has(diags, code: str) -> bool:
    return code in codes(diags)


# ── (1) position encoding ─────────────────────────────────────────────────────

async def test_position_encoding_is_advertised(client, tmp_path):
    write_project(tmp_path, {"main.py": ROUTE_FIXED})
    offered = [types.PositionEncodingKind.Utf8, types.PositionEncodingKind.Utf16]
    result = await init_session(client, tmp_path, caps_with(encodings=offered))
    chosen = result.capabilities.position_encoding
    assert chosen is not None, "server must advertise capabilities.positionEncoding"
    assert chosen in offered


# ── (2) push-only diagnostics ─────────────────────────────────────────────────

async def test_diagnostics_are_push_only(client, tmp_path):
    write_project(tmp_path, {"main.py": ROUTE_MISSING_ARG})
    result = await init_session(client, tmp_path)
    assert result.capabilities.diagnostic_provider is None
    uri = open_text(client, tmp_path / "main.py")
    diags = await wait_for_diagnostics(client, uri)
    assert _has(diags, "route/param-missing-arg")


# ── (3) close / reopen with reset version ─────────────────────────────────────

async def test_reopen_with_reset_version_applies_edits(client, tmp_path):
    main = tmp_path / "main.py"
    write_project(tmp_path, {"main.py": ROUTE_MISSING_ARG})
    await init_session(client, tmp_path)
    uri = open_text(client, main, version=1)
    await eventually(lambda: client.diagnostics.get(uri), lambda d: d is not None and _has(d, "route/param-missing-arg"))
    for v in range(2, 6):
        change_text(client, uri, v, (ROUTE_MISSING_ARG,))
    client.text_document_did_close(
        types.DidCloseTextDocumentParams(text_document=types.TextDocumentIdentifier(uri=uri))
    )
    open_text(client, main, ROUTE_MISSING_ARG, version=1)
    change_text(client, uri, 2, (ROUTE_FIXED,))
    await eventually(
        lambda: client.diagnostics.get(uri),
        lambda d: d is not None and not _has(d, "route/param-missing-arg"),
    )
    syms = await client.text_document_document_symbol_async(
        types.DocumentSymbolParams(text_document=types.TextDocumentIdentifier(uri=uri))
    )
    assert syms, "reopened document must still have symbols after the edit"


# ── (4) non-ASCII paths ───────────────────────────────────────────────────────

async def test_non_ascii_project_and_file_are_indexed(client, tmp_path):
    root = tmp_path / "é proj"
    write_project(root, {"café.py": APP_HEADER + '@app.get("/cafe")\ndef cafe():\n    pass\n'})
    await init_session(client, root)
    syms = await eventually(
        lambda: workspace_symbols(client),
        lambda s: any(unquote(symbol_uri(x)).endswith("café.py") for x in s),
    )
    assert syms


# ── (5) rootUri only ──────────────────────────────────────────────────────────

async def test_root_uri_only_initialize_indexes_project(client, tmp_path):
    write_project(tmp_path, {"main.py": APP_HEADER + '@app.get("/only")\ndef only():\n    pass\n'})
    await init_session(client, tmp_path, root_uri_only=True)
    await eventually(
        lambda: workspace_symbols(client),
        lambda s: any(symbol_uri(x) == (tmp_path / "main.py").as_uri() for x in s),
    )


# ── (6) over-long character ───────────────────────────────────────────────────

async def test_over_long_character_does_not_delete_following_lines(client, tmp_path):
    main = tmp_path / "main.py"
    write_project(tmp_path, {"main.py": ROUTE_MISSING_ARG})
    await init_session(client, tmp_path)
    uri = open_text(client, main)
    await eventually(lambda: client.diagnostics.get(uri), lambda d: d is not None and _has(d, "route/param-missing-arg"))
    # Line 1 is "app = FastAPI()" (15 chars): end character 200 means end of line.
    change_text(client, uri, 2, (rng(1, 15, 1, 200), "  # x"))
    # A ranged edit on a later line only lands correctly if lines 2.. survived.
    change_text(client, uri, 3, (rng(3, 0, 3, len("def get_item():")), "def get_item(item_id: int):"))
    await eventually(
        lambda: client.diagnostics.get(uri),
        lambda d: d is not None and not _has(d, "route/param-missing-arg"),
    )
    syms = await client.text_document_document_symbol_async(
        types.DocumentSymbolParams(text_document=types.TextDocumentIdentifier(uri=uri))
    )
    assert syms, "route symbol must survive an over-long range end"


# ── (7) completion right after didChange ──────────────────────────────────────

async def test_completion_after_did_change_sees_new_text(client, tmp_path):
    src = 'import os\nfrom fastapi import FastAPI\napp = FastAPI()\nv = os.environ["F"]\n'
    main = tmp_path / "main.py"
    write_project(tmp_path, {"main.py": src, ".env": "FOO=1\nFOX=2\n", "pyproject.toml": ""})
    await init_session(client, tmp_path)
    uri = open_text(client, main)
    await wait_for_diagnostics(client, uri)
    change_text(client, uri, 2, (rng(3, 17, 3, 17), "O"))
    res = await client.text_document_completion_async(
        types.CompletionParams(
            text_document=types.TextDocumentIdentifier(uri=uri),
            position=types.Position(3, 18),
        )
    )
    items = res.items if isinstance(res, types.CompletionList) else (res or [])
    assert "FOO" in [i.label for i in items], f"got {[i.label for i in items]}"


# ── (8) executeCommand ────────────────────────────────────────────────────────

async def test_unknown_command_errors_and_known_commands_listed(client, tmp_path):
    write_project(tmp_path, {"main.py": ROUTE_FIXED})
    result = await init_session(client, tmp_path)
    commands = result.capabilities.execute_command_provider.commands
    for name in (
        "fastapi-lsp.routerRoutes",
        "fastapi-lsp.depCycle",
        "fastapi-lsp.modelRoutes",
        "fastapi-lsp.depOverrides",
        "fastapi-lsp.showTestRefs",
        "fastapi-lsp.openFileAt",
        "fastapi-lsp.showLocations",
    ):
        assert name in commands
    with pytest.raises(Exception):
        await client.workspace_execute_command_async(
            types.ExecuteCommandParams(command="fastapi-lsp.noSuchCommand", arguments=[])
        )


# ── (9) ignored directories ───────────────────────────────────────────────────

async def test_venv_files_are_not_indexed(client, tmp_path):
    """M8: a library file opened in the editor is read-only text: no route facts, no
    diagnostics, no lenses, nothing in workspace symbols."""
    venv = tmp_path / ".venv" / "lib" / "python3.12" / "site-packages" / "pkg" / "routing.py"
    lib_src = "from fastapi import APIRouter\nr = APIRouter()\n@r.get('/items/{x}')\ndef lib(): pass\n"
    write_project(tmp_path, {
        "main.py": ROUTE_MISSING_ARG,
        ".venv/lib/python3.12/site-packages/pkg/routing.py": lib_src,
    })
    await init_session(client, tmp_path)
    main_uri = (tmp_path / "main.py").as_uri()
    await eventually(
        lambda: client.diagnostics.get(main_uri),
        lambda d: d is not None and _has(d, "route/param-missing-arg"),
    )
    lib_uri = open_text(client, venv)
    client.workspace_did_change_watched_files(
        types.DidChangeWatchedFilesParams(
            changes=[types.FileEvent(uri=venv.as_uri(), type=types.FileChangeType.Created)]
        )
    )
    change_text(client, lib_uri, 2, (rng(3, 0, 3, 0), "# edited\n"))
    await settle(client)
    syms = await workspace_symbols(client)
    leaked = [symbol_uri(x) for x in syms if ".venv" in symbol_uri(x) or "site-packages" in symbol_uri(x)]
    assert not leaked, leaked
    lib_pubs = [d for uri, d in client.diagnostics.log if uri == lib_uri and d]
    assert not lib_pubs, f"library file diagnosed: {lib_pubs}"
    lenses = await client.text_document_code_lens_async(
        types.CodeLensParams(text_document=types.TextDocumentIdentifier(uri=lib_uri))
    )
    assert not lenses, lenses
    doc_syms = await client.text_document_document_symbol_async(
        types.DocumentSymbolParams(text_document=types.TextDocumentIdentifier(uri=lib_uri))
    )
    assert not doc_syms, doc_syms
    # The workspace file keeps its own finding.
    assert _has(client.diagnostics[main_uri], "route/param-missing-arg")


# ── (10) republish only on change ─────────────────────────────────────────────

def _sig(diags):
    return sorted((d.code, d.message, d.range.start.line, d.range.start.character) for d in diags)


async def test_relink_does_not_republish_unchanged_files(client, tmp_path):
    files = {
        f"mod{i}.py": APP_HEADER + f'@app.get("/m{i}")\ndef m{i}():\n    pass\n' for i in range(1, 6)
    }
    files["bad.py"] = ROUTE_MISSING_ARG
    write_project(tmp_path, files)
    await init_session(client, tmp_path)
    await settle(client)
    last = {uri: _sig(d) for uri, d in client.diagnostics.items()}
    mark = len(client.diagnostics.log)
    edited = tmp_path / "mod1.py"
    uri = open_text(client, edited)
    change_text(client, uri, 2, (rng(2, 0, 2, 0), '@app.get("/extra/{extra_id}")\ndef extra():\n    pass\n'))
    await eventually(lambda: client.diagnostics.get(uri), lambda d: d is not None and _has(d, "route/param-missing-arg"))
    await settle(client)
    for pub_uri, diags in client.diagnostics.log[mark:]:
        if pub_uri == uri:
            last[pub_uri] = _sig(diags)
            continue
        assert pub_uri in last and _sig(diags) != last[pub_uri], f"redundant republish for {pub_uri}"
        last[pub_uri] = _sig(diags)


# ── (11) didChangeConfiguration keeps initialization options ──────────────────

async def test_did_change_configuration_keeps_init_option_env_ignore(client, tmp_path):
    src = (
        APP_HEADER
        + 'from starlette.config import Config\nenv = Config(env_file=".env")\n'
        + 'Y = env("FOO")\nZ = env("BAZ")\n'
    )
    main = tmp_path / "main.py"
    write_project(tmp_path, {"main.py": src, ".env": "BAR=1\n", "pyproject.toml": ""})
    await init_session(client, tmp_path, init_options={"env": {"ignore": ["FOO"]}})
    uri = open_text(client, main)

    def undefined(d):
        return [x.message for x in d if x.code == "env/undefined-key"]

    diags = await eventually(
        lambda: client.diagnostics.get(uri),
        lambda d: d is not None and any("BAZ" in m for m in undefined(d)),
    )
    assert not any("FOO" in m for m in undefined(diags))
    client.workspace_did_change_configuration(
        types.DidChangeConfigurationParams(settings={})
    )
    change_text(client, uri, 2, (src + "\n",))
    await settle(client)
    final = client.diagnostics[uri]
    assert any("BAZ" in m for m in undefined(final))
    assert not any("FOO" in m for m in undefined(final)), "ignored key resurrected"


# ── (12) noqa after close ─────────────────────────────────────────────────────

async def test_noqa_survives_close_and_edit_elsewhere(client, tmp_path):
    main_src = APP_HEADER + "@app.get('/items/{item_id}')  # noqa\ndef h(): pass\n"
    other_src = "from fastapi import APIRouter\nr = APIRouter()\n"
    main, other = tmp_path / "main.py", tmp_path / "other.py"
    write_project(tmp_path, {"main.py": main_src, "other.py": other_src, "pyproject.toml": ""})
    await init_session(client, tmp_path)
    await settle(client)
    muri = main.as_uri()
    assert not _has(client.diagnostics.get(muri, []), "route/param-missing-arg")
    open_text(client, main)
    await settle(client)
    client.text_document_did_close(
        types.DidCloseTextDocumentParams(text_document=types.TextDocumentIdentifier(uri=muri))
    )
    ouri = open_text(client, other)
    change_text(client, ouri, 2, (other_src + "\n",))
    await settle(client)
    assert not _has(client.diagnostics.get(muri, []), "route/param-missing-arg")


# ── helpers for the lifecycle / URI tests below ───────────────────────────────

# Bytes `path_to_uri` leaves unescaped besides alphanumerics and `/` (RFC 3986 pchar).
_SERVER_SAFE = "/-._~!$&'()*+,;=:@"


def _server_uri(path: Path) -> str:
    """The spelling the server itself uses for ``path`` (what a scan publishes under)."""
    return "file://" + quote(str(path), safe=_SERVER_SAFE)


def _open_uri(client, uri: str, text: str, version: int = 1) -> str:
    client.text_document_did_open(
        types.DidOpenTextDocumentParams(
            text_document=types.TextDocumentItem(
                uri=uri, language_id="python", version=version, text=text
            )
        )
    )
    return uri


def _write_router_files(root: Path, files: int, routes: int, *, missing_arg: bool = False) -> None:
    """``files`` router modules with ``routes`` path-parameter routes each."""
    for i in range(files):
        lines = ["from fastapi import APIRouter", "router = APIRouter()"]
        for j in range(routes):
            sig = "" if missing_arg else "item_id: int"
            lines += [f"@router.get('/f{i}/r{j}/{{item_id}}')", f"def h{i}_{j}({sig}):", "    pass"]
        path = root / f"pkg{i % 50}" / f"m{i // 50}.py"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("\n".join(lines) + "\n", encoding="utf-8")


def _last_published(client) -> dict[str, list]:
    last: dict[str, list] = {}
    for uri, diags in client.diagnostics.log:
        last[uri] = diags
    return last


async def _lens_lines(client, uri: str) -> list[int]:
    lenses = await client.text_document_code_lens_async(
        types.CodeLensParams(text_document=types.TextDocumentIdentifier(uri=uri))
    )
    return sorted(lens.range.start.line for lens in lenses or [])


# ── (13) same-length edits that join lines (stale line index, H2) ─────────────

async def test_same_length_line_join_keeps_ranges_fresh(client, tmp_path):
    head = APP_HEADER + "# " + "h" * 70 + "\n"
    mid = "x = 1\ny = 2\n" * 3
    tail = (
        "@app.get('/items/{item_id}')\ndef read(item_id: int):\n    return item_id\n# "
        + "t" * 70
        + "\n"
    )
    src = head + mid + tail
    main = tmp_path / "main.py"
    write_project(tmp_path, {"main.py": src, "pyproject.toml": ""})
    await init_session(client, tmp_path, caps_with(encodings=[types.PositionEncodingKind.Utf8]))
    uri = open_text(client, main)
    await wait_for_diagnostics(client, uri)

    def route_line(text: str) -> int:
        return next(i for i, line in enumerate(text.split("\n")) if line.startswith("@app.get"))

    async def highlight(line: int):
        return await client.text_document_document_highlight_async(
            types.DocumentHighlightParams(
                text_document=types.TextDocumentIdentifier(uri=uri),
                position=types.Position(line, 19),  # inside `{item_id}`
            )
        )

    for _ in range(8):  # warm every conversion path on the original buffer
        assert await highlight(route_line(src))
    # Join "x = 1" and "y = 2" with ";": same length, one newline fewer, same edges.
    off = src.find("x = 1\ny") + len("x = 1")
    line, col = src[:off].count("\n"), len(src[:off].split("\n")[-1])
    change_text(client, uri, 2, (rng(line, col, line + 1, 0), ";"))
    joined = src[:off] + ";" + src[off + 1:]
    assert len(joined) == len(src)
    li = route_line(joined)
    hl = await eventually(lambda: highlight(li), bool)
    lines = {h.range.start.line for h in hl}
    assert li in lines and li + 1 in lines, (li, lines)
    assert all(li <= x <= li + 2 for x in lines), (li, lines)
    decorator = [h for h in hl if h.range.start.line == li]
    assert decorator[0].range.start.character == joined.split("\n")[li].index("item_id")


# ── (14) client URI spellings (H4) ────────────────────────────────────────────

async def test_client_uri_spellings_map_to_one_document(client, tmp_path):
    root = tmp_path / "w (copy)@x"
    main = root / "main.py"
    other = root / "s[1]^|b" / "r.py"
    other_missing = APP_HEADER + '@app.get("/other/{oid}")\ndef other():\n    pass\n'
    other_fixed = APP_HEADER + '@app.get("/other/{oid}")\ndef other(oid: int):\n    pass\n'
    write_project(root, {"main.py": ROUTE_MISSING_ARG, "s[1]^|b/r.py": other_missing, "pyproject.toml": ""})
    await init_session(client, root)  # pathlib form: `(`, `)`, `@` percent-encoded
    canonical_main, canonical_other = _server_uri(main), _server_uri(other)
    await eventually(
        lambda: client.diagnostics.get(canonical_main),
        lambda d: d is not None and _has(d, "route/param-missing-arg"),
    )

    # VS Code / pathlib spelling of the same file, with the finding fixed in the buffer.
    vscode_main = main.as_uri()
    assert vscode_main != canonical_main
    _open_uri(client, vscode_main, ROUTE_FIXED)
    # Helix / Zed (`url` crate) spelling: `[ ] ^ |` stay raw.
    raw_other = "file://" + quote(str(other), safe="/()@[]^|")
    assert "[" in raw_other and "|" in raw_other
    _open_uri(client, raw_other, other_fixed)

    def clean(uri):
        return lambda: client.diagnostics.get(uri)

    for uri in (vscode_main, canonical_main, raw_other, canonical_other):
        await eventually(clean(uri), lambda d: d is not None and not d)

    syms = await workspace_symbols(client)
    routes = sorted((s.name.split(" · ")[0], symbol_uri(s)) for s in syms)
    assert routes == sorted([
        ("GET /items/{item_id}", vscode_main),
        ("GET /other/{oid}", raw_other),
    ]), routes

    # Closing reloads the disk text under the same identity: one symbol, the client's spelling.
    client.text_document_did_close(
        types.DidCloseTextDocumentParams(text_document=types.TextDocumentIdentifier(uri=vscode_main))
    )
    await eventually(
        clean(vscode_main), lambda d: d is not None and _has(d, "route/param-missing-arg")
    )
    syms = await workspace_symbols(client)
    assert [symbol_uri(s) for s in syms if s.name.startswith("GET /items")] == [vscode_main]
    assert not client.diagnostics.get(canonical_main)


# ── (15) shutdown / exit during the initial scan (M2, M3) ─────────────────────

async def test_shutdown_and_exit_are_prompt_during_a_scan(client, tmp_path):
    _write_router_files(tmp_path, 1500, 20)
    (tmp_path / "pyproject.toml").write_text("", encoding="utf-8")
    await init_session(client, tmp_path)
    for i in range(6):
        open_text(client, tmp_path / f"pkg{i}" / "m0.py")
    hovers = [
        asyncio.ensure_future(client.text_document_hover_async(types.HoverParams(
            text_document=types.TextDocumentIdentifier(uri=(tmp_path / "pkg0" / "m0.py").as_uri()),
            position=types.Position(2, 5),
        )))
        for _ in range(6)
    ]
    started = time.monotonic()
    await asyncio.wait_for(client.shutdown_async(None), 10)
    shutdown_s = time.monotonic() - started
    scan_ended = any(
        isinstance(v, types.WorkDoneProgressEnd)
        for reports in client.progress_reports.values()
        for v in reports
    )
    await asyncio.gather(*hovers, return_exceptions=True)
    client.exit(None)
    started = time.monotonic()
    server = client._server
    rc = await asyncio.wait_for(server.wait(), 10)
    exit_s = time.monotonic() - started
    client.capabilities = None  # already shut down: the fixture must not do it again
    assert not scan_ended, "the scan finished before shutdown; the test needs a bigger workspace"
    assert shutdown_s < 1.0, f"shutdown answered after {shutdown_s:.2f}s during the scan"
    assert exit_s < 3.0, f"process lived {exit_s:.2f}s after exit"
    assert rc == 0


# ── (16) workspace folder changes during the scan (M4) ────────────────────────

async def test_added_folder_does_not_end_the_initial_scan_early(client, tmp_path):
    big, small = tmp_path / "big", tmp_path / "small"
    _write_router_files(big, 400, 5)
    write_project(small, {"main.py": APP_HEADER + '@app.get("/small")\ndef small_route():\n    pass\n'})
    await init_session(client, big)
    client.workspace_did_change_workspace_folders(types.DidChangeWorkspaceFoldersParams(
        event=types.WorkspaceFoldersChangeEvent(
            added=[types.WorkspaceFolder(uri=small.as_uri(), name="small")], removed=[]
        )
    ))
    syms = await workspace_symbols(client)
    in_big = [s for s in syms if "/big/" in symbol_uri(s)]
    assert len(in_big) == 400 * 5, "answered before the initial scan finished"
    assert any(s.name.startswith("GET /small") for s in syms)


async def test_removed_folder_mid_scan_leaves_no_facts_or_diagnostics(client, tmp_path):
    big, small = tmp_path / "big", tmp_path / "small"
    _write_router_files(big, 400, 5, missing_arg=True)
    write_project(small, {"main.py": ROUTE_MISSING_ARG})
    await init_session(client, big)
    client.workspace_did_change_workspace_folders(types.DidChangeWorkspaceFoldersParams(
        event=types.WorkspaceFoldersChangeEvent(
            added=[types.WorkspaceFolder(uri=small.as_uri(), name="small")],
            removed=[types.WorkspaceFolder(uri=big.as_uri(), name="big")],
        )
    ))
    small_uri = (small / "main.py").as_uri()
    await eventually(
        lambda: client.diagnostics.get(small_uri),
        lambda d: d is not None and _has(d, "route/param-missing-arg"),
        timeout=30,
    )
    await settle(client)
    syms = await workspace_symbols(client)
    assert not [symbol_uri(s) for s in syms if "/big/" in symbol_uri(s)]
    shown = [u for u, d in _last_published(client).items() if "/big/" in u and d]
    assert not shown, f"{len(shown)} removed files still show diagnostics"


# ── (17) lens positions after an edit (M5) ────────────────────────────────────

async def test_lens_refresh_follows_shifted_lines(client, tmp_path):
    files = {
        "pyproject.toml": "",
        "main.py": ROUTE_FIXED,
        "tests/test_main.py": "from main import app\n\ndef test_x(client):\n    client.get('/items/1')\n",
    }
    write_project(tmp_path, files)
    refreshes: list[float] = []

    def on_refresh(*_args, **_kwargs):
        refreshes.append(time.monotonic())

    await init_session(client, tmp_path, caps_with())
    client.protocol.fm.features[types.WORKSPACE_CODE_LENS_REFRESH] = on_refresh
    uri = open_text(client, tmp_path / "main.py")
    await wait_for_diagnostics(client, uri)
    before = await eventually(lambda: _lens_lines(client, uri), bool)
    seen = len(refreshes)
    change_text(client, uri, 2, (rng(0, 0, 0, 0), "# a\n# b\n"))
    await eventually(lambda: len(refreshes), lambda n: n > seen)
    assert await _lens_lines(client, uri) == [line + 2 for line in before]


# ── (18) native watcher and new directories (M6) ──────────────────────────────

async def test_native_watcher_reports_files_in_new_directories(client, tmp_path):
    write_project(tmp_path, {"main.py": APP_HEADER + "@app.get('/a')\ndef a(): pass\n", "pyproject.toml": ""})
    await init_session(client, tmp_path)  # no dynamic registration: the server watches itself
    await eventually(lambda: workspace_symbols(client), lambda s: any(x.name.startswith("GET /a") for x in s))
    sub = tmp_path / "pkg" / "sub"
    sub.mkdir(parents=True)
    (sub / "c.py").write_text("from main import app\n@app.get('/c')\ndef c(): pass\n", encoding="utf-8")
    await eventually(
        lambda: workspace_symbols(client), lambda s: any(x.name.startswith("GET /c") for x in s)
    )


# ── (19) a closed file named in another spelling keeps its findings (R3S-1) ───

async def test_watched_event_in_client_spelling_keeps_diagnostics(client, tmp_path):
    root = tmp_path / "w (copy)@x"
    main = root / "app" / "main.py"
    write_project(root, {"app/main.py": ROUTE_MISSING_ARG, "pyproject.toml": ""})
    await init_session(client, root)
    canonical, client_spelling = _server_uri(main), main.as_uri()
    assert canonical != client_spelling
    await eventually(
        lambda: client.diagnostics.get(canonical),
        lambda d: d is not None and _has(d, "route/param-missing-arg"),
    )
    # The client's file watcher reports the unchanged closed file (git checkout, touch).
    client.workspace_did_change_watched_files(types.DidChangeWatchedFilesParams(
        changes=[types.FileEvent(uri=client_spelling, type=types.FileChangeType.Changed)]
    ))
    await eventually(
        lambda: client.diagnostics.get(client_spelling),
        lambda d: d is not None and _has(d, "route/param-missing-arg"),
    )
    await eventually(lambda: client.diagnostics.get(canonical), lambda d: d is not None and not d)
    await settle(client)
    last = _last_published(client)
    assert _has(last[client_spelling], "route/param-missing-arg")
    assert not last[canonical]


# ── (20) `.env-<name>` files feed env completion and diagnostics ──────────────

async def test_dash_suffixed_env_files_are_indexed(client, tmp_path):
    src = (
        'import os\nfrom fastapi import FastAPI\napp = FastAPI()\n'
        'v = os.environ["BAR"]\nw = os.environ["F"]\n'
    )
    write_project(tmp_path, {
        "main.py": src,
        ".env-fastapi": "FOO=1\n",
        ".env-sample-fastapi": "FOO=\n",
        "pyproject.toml": "",
    })
    await init_session(client, tmp_path)
    uri = open_text(client, tmp_path / "main.py")
    diags = await eventually(
        lambda: client.diagnostics.get(uri),
        lambda d: d is not None and _has(d, "env/undefined-key"),
    )
    assert [d.message for d in diags if d.code == "env/undefined-key" and "FOO" in d.message] == []
    res = await client.text_document_completion_async(types.CompletionParams(
        text_document=types.TextDocumentIdentifier(uri=uri),
        position=types.Position(4, 17),
    ))
    items = res.items if isinstance(res, types.CompletionList) else (res or [])
    assert "FOO" in [i.label for i in items], [i.label for i in items]

    # Editing the open env buffer defines BAR: that finding clears.
    env = tmp_path / ".env-fastapi"
    env_uri = open_text(client, env, "FOO=1\n")
    change_text(client, env_uri, 2, ("FOO=1\nBAR=2\n",))
    await eventually(
        lambda: client.diagnostics.get(uri),
        lambda d: d is not None
        and not [x for x in d if x.code == "env/undefined-key" and "BAR" in x.message],
    )


# ── (21) requests stay prompt while large files reindex (F4S-1) ───────────────

# Routes per big buffer: each reindex must outlast the hovers below.
BIG_ROUTES = 20000


def _big_app(routes: int) -> str:
    return APP_HEADER + "".join(
        f"@app.get('/r{i}/{{x}}')\nasync def h{i}(x: int):\n    return {{'a': [1, 2, 3], 'b': {i}}}\n\n"
        for i in range(routes)
    )


async def test_requests_answer_promptly_while_large_files_reindex(client, tmp_path):
    small = tmp_path / "small.py"
    write_project(tmp_path, {"small.py": ROUTE_FIXED, "pyproject.toml": ""})
    await init_session(client, tmp_path)
    small_uri = open_text(client, small)
    await wait_for_diagnostics(client, small_uri)
    big = _big_app(BIG_ROUTES)
    # Buffers only: nothing on disk, so the scan never reads them.
    uris = [_open_uri(client, (tmp_path / f"b{i}.py").as_uri(), big) for i in range(3)]
    await eventually(
        lambda: [client.diagnostics.get(u) for u in uris],
        lambda ds: all(d is not None for d in ds),
        timeout=120,
    )

    async def hover_seconds() -> float:
        started = time.monotonic()
        await client.text_document_hover_async(types.HoverParams(
            text_document=types.TextDocumentIdentifier(uri=small_uri),
            position=types.Position(2, 5),
        ))
        return time.monotonic() - started

    # Each edit adds a finding, so a buffer's reindex is visible once it is published.
    broken = big + "@app.get('/zz/{q}')\ndef zz():\n    pass\n"
    for u in uris:
        change_text(client, u, 2, (broken,))
    latencies = [await hover_seconds() for _ in range(6)]
    reindexed = [u for u in uris if _has(client.diagnostics.get(u) or [], "route/param-missing-arg")]
    assert not reindexed, "the reindexes finished before the hovers; the test needs bigger buffers"
    assert max(latencies) < 1.0, f"hover latencies during 3 reindexes: {latencies}"


# ── (22) a bogus Content-Length ends the session instead of aborting (F4S-5) ──

async def test_oversized_content_length_ends_the_session_cleanly():
    proc = await asyncio.create_subprocess_exec(
        str(SERVER_BIN),
        stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
    )
    assert proc.stdin is not None and proc.stderr is not None
    proc.stdin.write(b"Content-Length: 1099511627776\r\n\r\n{")
    await proc.stdin.drain()
    rc = await asyncio.wait_for(proc.wait(), 10)
    err = await proc.stderr.read()
    # Before: SIGABRT on the 1 TiB allocation (rc -6).
    assert rc == 1, (rc, err[-500:])
    assert b"exceeds" in err, err[-500:]


# ── (23) a ?query view of a file is not the file (F4S-6) ──────────────────────

async def test_query_uri_views_do_not_replace_the_open_document(client, tmp_path):
    def route(path: str) -> str:
        return APP_HEADER + f"@app.get('/{path}')\ndef handler():\n    pass\n"

    main = tmp_path / "m.py"
    write_project(tmp_path, {"m.py": route("disk"), "pyproject.toml": ""})
    await init_session(client, tmp_path)
    uri = open_text(client, main, route("new"))  # unsaved buffer
    await wait_for_diagnostics(client, uri)
    view = uri + "?ref=HEAD~1"  # a diff / history view of the same file
    _open_uri(client, view, route("old"))
    client.text_document_did_close(
        types.DidCloseTextDocumentParams(text_document=types.TextDocumentIdentifier(uri=view))
    )
    # The buffer is still open: an incremental edit applies to its text, not the disk's.
    change_text(client, uri, 2, (rng(2, 14, 2, 14), "er"))

    async def route_paths() -> list[str]:
        syms = await workspace_symbols(client)
        return sorted(s.name.split(" · ")[0] for s in syms if symbol_uri(s).startswith(uri))

    await eventually(route_paths, lambda r: r == ["GET /newer"])


# ── (24) watched events for files the scan skips (F4S-7) ──────────────────────

async def test_watched_events_for_unindexed_files_are_ignored(client, tmp_path):
    router = APP_HEADER + "@app.get('/txt')\ndef txt():\n    pass\n"
    write_project(tmp_path, {
        "main.py": ROUTE_FIXED,
        "notes.txt": router,
        ".envrc": router,
        "pyproject.toml": "",
    })
    await init_session(client, tmp_path)
    await eventually(lambda: workspace_symbols(client), lambda s: any("/items" in x.name for x in s))
    write_project(tmp_path, {"extra.py": APP_HEADER + "@app.get('/extra')\ndef extra():\n    pass\n"})
    client.workspace_did_change_watched_files(types.DidChangeWatchedFilesParams(changes=[
        types.FileEvent(uri=(tmp_path / "notes.txt").as_uri(), type=types.FileChangeType.Changed),
        types.FileEvent(uri=(tmp_path / ".envrc").as_uri(), type=types.FileChangeType.Created),
        # Handled after the two above: once it is indexed, they were processed.
        types.FileEvent(uri=(tmp_path / "extra.py").as_uri(), type=types.FileChangeType.Created),
    ]))
    syms = await eventually(
        lambda: workspace_symbols(client), lambda s: any("/extra" in x.name for x in s)
    )
    assert not [symbol_uri(s) for s in syms if "/txt" in s.name]


# ── (25) didChange for a document that was never opened (F4S-12) ──────────────

async def test_change_for_unopened_document_is_ignored(client, tmp_path):
    write_project(tmp_path, {"main.py": ROUTE_MISSING_ARG, "other.py": ROUTE_FIXED, "pyproject.toml": ""})
    await init_session(client, tmp_path)
    main_uri = (tmp_path / "main.py").as_uri()
    await eventually(
        lambda: client.diagnostics.get(main_uri),
        lambda d: d is not None and _has(d, "route/param-missing-arg"),
    )
    change_text(client, main_uri, 2, (ROUTE_FIXED,))
    other_uri = open_text(client, tmp_path / "other.py")
    await wait_for_diagnostics(client, other_uri)
    await settle(client)
    assert _has(_last_published(client)[main_uri], "route/param-missing-arg")


# ── (26) native watcher and directory renames (F4S-4) ─────────────────────────

async def test_native_watcher_follows_directory_renames(client, tmp_path):
    write_project(tmp_path, {
        "main.py": APP_HEADER,
        "pkg/routes.py": "from main import app\n@app.get('/moved')\ndef moved(): pass\n",
        "pyproject.toml": "",
    })
    await init_session(client, tmp_path)  # no dynamic registration: the server watches itself

    async def moved_in() -> list[str]:
        syms = await workspace_symbols(client)
        return [unquote(symbol_uri(s)) for s in syms if "/moved" in s.name]

    old, new = tmp_path / "pkg", tmp_path / "pkg2"
    await eventually(moved_in, lambda u: u == [unquote((old / "routes.py").as_uri())])
    old.rename(new)
    await eventually(moved_in, lambda u: u == [unquote((new / "routes.py").as_uri())])


# ── (27) a swapped workspace folder brings its own config (F4S-3) ─────────────

async def test_swapped_workspace_folder_uses_its_own_config(client, tmp_path):
    a, b = tmp_path / "a", tmp_path / "b"
    write_project(a, {"main.py": ROUTE_MISSING_ARG})
    write_project(b, {"main.py": ROUTE_MISSING_ARG, "fastapi-lsp.toml": "[features]\ndiagnostics = false\n"})
    await init_session(client, a)
    a_uri = open_text(client, a / "main.py")
    await eventually(
        lambda: client.diagnostics.get(a_uri),
        lambda d: d is not None and _has(d, "route/param-missing-arg"),
    )
    client.workspace_did_change_workspace_folders(types.DidChangeWorkspaceFoldersParams(
        event=types.WorkspaceFoldersChangeEvent(
            added=[types.WorkspaceFolder(uri=b.as_uri(), name="b")],
            removed=[types.WorkspaceFolder(uri=a.as_uri(), name="a")],
        )
    ))
    b_uri = (b / "main.py").as_uri()
    await eventually(
        lambda: workspace_symbols(client), lambda s: any(symbol_uri(x) == b_uri for x in s)
    )
    open_text(client, b / "main.py")
    await eventually(lambda: client.diagnostics.get(b_uri), lambda d: d is not None)
    await settle(client)
    assert not _last_published(client)[b_uri], "b's config turns diagnostics off"
