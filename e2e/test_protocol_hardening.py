"""Protocol-hardening e2e tests: encoding, sync, URIs, config, republish, noqa."""
from __future__ import annotations

from pathlib import Path
from urllib.parse import unquote

import pytest
import pytest_lsp
from lsprotocol import types

from conftest import (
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
    server_command=["./target/debug/fastapi-lsp"],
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
    venv = tmp_path / ".venv" / "lib" / "python3.12" / "site-packages" / "pkg" / "routing.py"
    lib_src = "from fastapi import APIRouter\nr = APIRouter()\n@r.get('/items/{x}')\ndef lib(): pass\n"
    write_project(tmp_path, {
        "main.py": APP_HEADER + '@app.get("/real")\ndef real():\n    pass\n',
        ".venv/lib/python3.12/site-packages/pkg/routing.py": lib_src,
    })
    await init_session(client, tmp_path)
    await eventually(
        lambda: workspace_symbols(client),
        lambda s: any(symbol_uri(x) == (tmp_path / "main.py").as_uri() for x in s),
    )
    open_text(client, venv)
    client.workspace_did_change_watched_files(
        types.DidChangeWatchedFilesParams(
            changes=[types.FileEvent(uri=venv.as_uri(), type=types.FileChangeType.Created)]
        )
    )
    await settle(client)
    syms = await workspace_symbols(client)
    leaked = [symbol_uri(x) for x in syms if ".venv" in symbol_uri(x) or "site-packages" in symbol_uri(x)]
    assert not leaked, leaked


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
