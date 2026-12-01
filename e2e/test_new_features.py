"""E2E tests for linked editing, rename, call hierarchy, highlight, willRenameFiles, snippets."""
from __future__ import annotations

import shutil

import pytest
from pathlib import Path

import pytest_lsp
from lsprotocol import types

from conftest import (
    FIXTURES_DIR,
    caps_with,
    eventually,
    init_session,
    open_text,
    recording_client,
    wait_for_diagnostics,
    write_project,
)

U8 = types.PositionEncodingKind.Utf8
U16 = types.PositionEncodingKind.Utf16

# Line 6 holds non-ASCII (é😀) before {item_id}; line 7 is the handler.
MAIN_SRC = (
    "from fastapi import FastAPI, Depends, Request\n"  # 0
    "app = FastAPI()\n"  # 1
    "\n"  # 2
    "def get_db():\n"  # 3
    "    return 1\n"  # 4
    "\n"  # 5
    '@app.get("/é😀/{item_id}", name="read_item")\n'  # 6
    "def read_item(item_id: int, db=Depends(get_db)):\n"  # 7
    "    return {}\n"  # 8
    "\n"  # 9
    '@app.get("/links")\n'  # 10
    "def links(request: Request):\n"  # 11
    '    return request.url_for("read_item", item_id=1)\n'  # 12
    "\n"  # 13
    "plain = 5\n"  # 14
    "\n"  # 15
)


@pytest_lsp.fixture(config=pytest_lsp.ClientServerConfig(
    server_command=["./target/debug/fastapi-lsp"],
    client_factory=recording_client,
))
async def client(lsp_client: pytest_lsp.LanguageClient):
    yield lsp_client
    await lsp_client.shutdown_session()


async def _start(client, tmp_path: Path, caps=None, src: str = MAIN_SRC):
    write_project(tmp_path, {"main.py": src, "pyproject.toml": ""})
    await init_session(client, tmp_path, caps)
    uri = open_text(client, tmp_path / "main.py")
    await wait_for_diagnostics(client, uri)
    return uri


def _col(line: str, needle: str, encoding: types.PositionEncodingKind, nth: int = 0) -> int:
    """Column of ``needle`` in ``line`` measured in ``encoding`` units."""
    idx = -1
    for _ in range(nth + 1):
        idx = line.index(needle, idx + 1)
    prefix = line[:idx]
    if encoding == U8:
        return len(prefix.encode("utf-8"))
    return len(prefix.encode("utf-16-le")) // 2


def _slice(line: str, rng: types.Range, encoding: types.PositionEncodingKind) -> str:
    """Text of a single-line range, interpreting columns in ``encoding``."""
    assert rng.start.line == rng.end.line
    if encoding == U8:
        raw = line.encode("utf-8")
        return raw[rng.start.character:rng.end.character].decode("utf-8")
    raw = line.encode("utf-16-le")
    return raw[rng.start.character * 2:rng.end.character * 2].decode("utf-16-le")


def _edits_by_line(edit: types.WorkspaceEdit | None) -> dict[str, dict[int, str]]:
    """uri -> {line: new_text} from changes or documentChanges."""
    out: dict[str, dict[int, str]] = {}
    if edit is None:
        return out
    for uri, edits in (edit.changes or {}).items():
        for e in edits:
            out.setdefault(uri, {})[e.range.start.line] = e.new_text
    for dc in edit.document_changes or []:
        if isinstance(dc, types.TextDocumentEdit):
            for e in dc.edits:
                out.setdefault(dc.text_document.uri, {})[e.range.start.line] = e.new_text
    return out


def _tdp(uri: str) -> types.TextDocumentIdentifier:
    return types.TextDocumentIdentifier(uri=uri)


# ── linkedEditingRange ────────────────────────────────────────────────────────

@pytest.mark.parametrize("enc", [U8, U16], ids=["utf8", "utf16"])
async def test_linked_editing_range_pairs_path_param_and_handler_arg(client, tmp_path, enc):
    uri = await _start(client, tmp_path, caps_with(encodings=[enc]))
    lines = MAIN_SRC.split("\n")
    col = _col(lines[6], "item_id", enc) + 2
    res = await client.text_document_linked_editing_range_async(
        types.LinkedEditingRangeParams(
            text_document=_tdp(uri), position=types.Position(6, col)
        )
    )
    assert res is not None and len(res.ranges) == 2
    assert sorted(r.start.line for r in res.ranges) == [6, 7]
    for r in res.ranges:
        assert "item_id" in _slice(lines[r.start.line], r, enc)


# ── rename / prepareRename ────────────────────────────────────────────────────

async def test_rename_route_name_updates_url_for_site(client, tmp_path):
    uri = await _start(client, tmp_path, caps_with(encodings=[U16]))
    lines = MAIN_SRC.split("\n")
    col = _col(lines[6], "read_item", U16) + 2
    edit = await client.text_document_rename_async(
        types.RenameParams(
            text_document=_tdp(uri), position=types.Position(6, col), new_name="read_thing"
        )
    )
    per_line = _edits_by_line(edit).get(uri, {})
    assert 12 in per_line, f"url_for site not renamed: {per_line}"
    assert 6 in per_line
    assert all("read_thing" in t for t in per_line.values())


async def test_prepare_rename_rejects_non_fastapi_symbol(client, tmp_path):
    uri = await _start(client, tmp_path, caps_with(encodings=[U16]))
    lines = MAIN_SRC.split("\n")
    res = await client.text_document_prepare_rename_async(
        types.PrepareRenameParams(text_document=_tdp(uri), position=types.Position(14, 2))
    )
    assert res is None
    ok = await client.text_document_prepare_rename_async(
        types.PrepareRenameParams(
            text_document=_tdp(uri),
            position=types.Position(6, _col(lines[6], "read_item", U16) + 2),
        )
    )
    assert ok is not None


# ── call hierarchy ────────────────────────────────────────────────────────────

async def test_call_hierarchy_incoming_on_dependency(client, tmp_path):
    uri = await _start(client, tmp_path)
    items = await client.text_document_prepare_call_hierarchy_async(
        types.CallHierarchyPrepareParams(text_document=_tdp(uri), position=types.Position(3, 5))
    )
    assert items, "prepareCallHierarchy on a dependency must return an item"
    assert "get_db" in items[0].name
    incoming = await client.call_hierarchy_incoming_calls_async(
        types.CallHierarchyIncomingCallsParams(item=items[0])
    )
    assert incoming and any("read_item" in c.from_.name for c in incoming)


# ── documentHighlight ─────────────────────────────────────────────────────────

async def test_document_highlight_on_path_param(client, tmp_path):
    uri = await _start(client, tmp_path, caps_with(encodings=[U16]))
    lines = MAIN_SRC.split("\n")
    col = _col(lines[6], "item_id", U16) + 2
    res = await client.text_document_document_highlight_async(
        types.DocumentHighlightParams(text_document=_tdp(uri), position=types.Position(6, col))
    )
    assert res, "highlight must return the path param and handler parameter"
    assert {h.range.start.line for h in res} >= {6, 7}


# ── workspace/willRenameFiles ─────────────────────────────────────────────────

async def test_will_rename_template_updates_references(client, tmp_path):
    root = tmp_path / "ws"
    shutil.copytree(FIXTURES_DIR / "tpl_workspace", root)
    await init_session(client, root, caps_with())
    app = root / "app.py"
    uri = open_text(client, app)
    await wait_for_diagnostics(client, uri)
    old = (root / "templates" / "books.html").as_uri()
    new = (root / "templates" / "library.html").as_uri()
    edit = await client.workspace_will_rename_files_async(
        types.RenameFilesParams(files=[types.FileRename(old_uri=old, new_uri=new)])
    )
    per_line = _edits_by_line(edit).get(uri, {})
    assert per_line, "renaming books.html must edit app.py references"
    assert all("library.html" in t for t in per_line.values())


# ── snippet completions ───────────────────────────────────────────────────────

async def _completions_at_blank_line(client, uri: str):
    res = await client.text_document_completion_async(
        types.CompletionParams(text_document=_tdp(uri), position=types.Position(15, 0))
    )
    return res.items if isinstance(res, types.CompletionList) else list(res or [])


async def test_snippet_completions_offered_with_snippet_support(client, tmp_path):
    uri = await _start(client, tmp_path, caps_with(snippets=True))
    items = await eventually(
        lambda: _completions_at_blank_line(client, uri),
        lambda i: any(x.insert_text_format == types.InsertTextFormat.Snippet for x in i),
        timeout=5.0,
    )
    assert items


async def test_no_snippet_completions_without_snippet_support(client, tmp_path):
    uri = await _start(client, tmp_path, caps_with(snippets=False))
    items = await _completions_at_blank_line(client, uri)
    assert not [x for x in items if x.insert_text_format == types.InsertTextFormat.Snippet]
