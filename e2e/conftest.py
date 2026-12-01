"""Dual-profile pytest-lsp fixtures (REQ-TST-02)."""
from __future__ import annotations

import asyncio
import inspect
import os
from pathlib import Path

import pytest
import pytest_lsp
from lsprotocol import types

# Path to the compiled binary (built by `cargo build` before running tests); FASTAPI_LSP_BIN
# points the suite at another build.
SERVER_BIN = Path(
    os.environ.get("FASTAPI_LSP_BIN")
    or Path(__file__).parent.parent / "target" / "debug" / "fastapi-lsp"
)

FIXTURES_DIR = Path(__file__).parent / "fixtures"


def _server_cmd() -> list[str]:
    return [str(SERVER_BIN)]


# ── Capability profiles ───────────────────────────────────────────────────────

MAXIMAL_CAPS = types.ClientCapabilities(
    general=types.GeneralClientCapabilities(
        position_encodings=[types.PositionEncodingKind.Utf8],
    ),
    text_document=types.TextDocumentClientCapabilities(
        publish_diagnostics=types.PublishDiagnosticsClientCapabilities(
            related_information=True,
            data_support=True,
        ),
        completion=types.CompletionClientCapabilities(
            completion_item=types.ClientCompletionItemOptions(
                snippet_support=False,
            ),
        ),
        code_lens=types.CodeLensClientCapabilities(
            dynamic_registration=True,
        ),
        inlay_hint=types.InlayHintClientCapabilities(
            dynamic_registration=True,
        ),
    ),
    workspace=types.WorkspaceClientCapabilities(
        did_change_watched_files=types.DidChangeWatchedFilesClientCapabilities(
            dynamic_registration=False,
        ),
        # Existing tests' clients do not answer refresh requests; `caps_with()` (used by
        # sessions that go through `init_session`) opts in and registers handlers.
        inlay_hint=types.InlayHintWorkspaceClientCapabilities(
            refresh_support=False,
        ),
        code_lens=types.CodeLensWorkspaceClientCapabilities(
            refresh_support=False,
        ),
        workspace_edit=types.WorkspaceEditClientCapabilities(
            resource_operations=["create", "rename", "delete"],
        ),
    ),
    window=types.WindowClientCapabilities(
        work_done_progress=True,
    ),
)

MINIMAL_CAPS = types.ClientCapabilities(
    text_document=types.TextDocumentClientCapabilities(
        publish_diagnostics=types.PublishDiagnosticsClientCapabilities(),
    ),
)


def ensure_refresh_handlers(client) -> None:
    """Answer server->client refresh requests (MAXIMAL_CAPS advertises refreshSupport)."""
    for method in (
        types.WORKSPACE_CODE_LENS_REFRESH,
        types.WORKSPACE_INLAY_HINT_REFRESH,
    ):
        if method in client.protocol.fm.features:
            continue

        @client.feature(method)
        def _refresh(*_args, **_kwargs):
            return None


# ── Client fixtures ───────────────────────────────────────────────────────────

@pytest_lsp.fixture(config=pytest_lsp.ClientServerConfig(server_command=_server_cmd()))
async def client_maximal(lsp_client: pytest_lsp.LanguageClient):
    """LSP client with full capabilities."""
    await lsp_client.initialize_session(
        types.InitializeParams(
            capabilities=MAXIMAL_CAPS,
            root_uri=FIXTURES_DIR.as_uri(),
            workspace_folders=[
                types.WorkspaceFolder(uri=FIXTURES_DIR.as_uri(), name="fixture")
            ],
        )
    )
    yield lsp_client
    await lsp_client.shutdown_session()


@pytest_lsp.fixture(config=pytest_lsp.ClientServerConfig(server_command=_server_cmd()))
async def client_minimal(lsp_client: pytest_lsp.LanguageClient):
    """LSP client with bare capabilities (tests degraded paths)."""
    await lsp_client.initialize_session(
        types.InitializeParams(
            capabilities=MINIMAL_CAPS,
            root_uri=FIXTURES_DIR.as_uri(),
            workspace_folders=[
                types.WorkspaceFolder(uri=FIXTURES_DIR.as_uri(), name="fixture")
            ],
        )
    )
    yield lsp_client
    await lsp_client.shutdown_session()


# ── Helper: wait for diagnostics (never sleep — REQ-TST signal) ──────────────

async def wait_for_diagnostics(
    client: pytest_lsp.LanguageClient,
    uri: str,
    timeout: float = 10.0,
) -> list[types.Diagnostic]:
    """Block until publishDiagnostics arrives for uri. The server always sends
    one after didOpen (possibly empty), so this never deadlocks on a clean file.
    """
    async def _wait():
        while True:
            if uri in client.diagnostics:
                return client.diagnostics[uri]
            await asyncio.sleep(0.05)

    return await asyncio.wait_for(_wait(), timeout=timeout)


# ── Mark all tests asyncio by default ────────────────────────────────────────

def pytest_collection_modifyitems(items):
    for item in items:
        if inspect.iscoroutinefunction(item.function):
            item.add_marker(pytest.mark.asyncio)


def apply_text_edit(source: str, edit) -> str:
    """Apply a single TextEdit (or OneOf/InsertReplaceEdit) to source and return modified text."""
    if hasattr(edit, 'value'):
        edit = edit.value  # unwrap OneOf
    if hasattr(edit, 'replace'):  # InsertReplaceEdit
        r, new_text = edit.replace, edit.new_text
    else:
        r, new_text = edit.range, edit.new_text
    lines = source.splitlines(keepends=True)
    before = lines[r.start.line][:r.start.character]
    after = lines[r.end.line][r.end.character:]
    new_lines = lines[:r.start.line] + [before + new_text + after] + lines[r.end.line + 1:]
    return ''.join(new_lines)


# ── Helpers for protocol-hardening / new-feature tests ───────────────────────

import copy  # noqa: E402
import time  # noqa: E402
from typing import Any, Awaitable, Callable  # noqa: E402

import asyncio as _asyncio  # noqa: E402


class RecordingDiagnostics(dict):
    """Drop-in for ``LanguageClient.diagnostics`` that logs every publish.

    pytest-lsp stores each ``publishDiagnostics`` with ``diagnostics[uri] = ...``,
    so intercepting ``__setitem__`` yields the full ordered notification log.
    """

    def __init__(self):
        super().__init__()
        self.log: list[tuple[str, list[types.Diagnostic]]] = []

    def __setitem__(self, uri, value):
        self.log.append((uri, list(value)))
        super().__setitem__(uri, value)


def recording_client() -> pytest_lsp.LanguageClient:
    """``client_factory`` for ClientServerConfig: a client that records publishes."""
    from pytest_lsp.client import make_test_lsp_client

    client = make_test_lsp_client()
    client.diagnostics = RecordingDiagnostics()
    ensure_refresh_handlers(client)
    return client


def caps_with(
    *,
    encodings: list[types.PositionEncodingKind] | None = None,
    snippets: bool = False,
    extra_workspace: dict[str, Any] | None = None,
) -> types.ClientCapabilities:
    """MAXIMAL_CAPS variant with chosen position encodings / snippet support."""
    caps = copy.deepcopy(MAXIMAL_CAPS)
    caps.workspace.inlay_hint = types.InlayHintWorkspaceClientCapabilities(refresh_support=True)
    caps.workspace.code_lens = types.CodeLensWorkspaceClientCapabilities(refresh_support=True)
    if encodings is not None:
        caps.general.position_encodings = encodings
    caps.text_document.completion.completion_item.snippet_support = snippets
    caps.text_document.linked_editing_range = types.LinkedEditingRangeClientCapabilities()
    caps.text_document.rename = types.RenameClientCapabilities(prepare_support=True)
    caps.text_document.call_hierarchy = types.CallHierarchyClientCapabilities()
    caps.text_document.document_highlight = types.DocumentHighlightClientCapabilities()
    caps.workspace.file_operations = types.FileOperationClientCapabilities(will_rename=True)
    for key, value in (extra_workspace or {}).items():
        setattr(caps.workspace, key, value)
    return caps


def write_project(root: Path, files: dict[str, str]) -> Path:
    """Write ``files`` (relative path -> text) under ``root``."""
    for rel, text in files.items():
        path = root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")
    return root


async def init_session(
    client: pytest_lsp.LanguageClient,
    root: Path,
    caps: types.ClientCapabilities | None = None,
    *,
    root_uri_only: bool = False,
    init_options: Any = None,
) -> types.InitializeResult:
    ensure_refresh_handlers(client)
    return await client.initialize_session(
        types.InitializeParams(
            capabilities=caps if caps is not None else MAXIMAL_CAPS,
            root_uri=root.as_uri(),
            workspace_folders=None
            if root_uri_only
            else [types.WorkspaceFolder(uri=root.as_uri(), name=root.name)],
            initialization_options=init_options,
        )
    )


def open_text(client, path: Path, text: str | None = None, version: int = 1) -> str:
    uri = path.as_uri()
    client.text_document_did_open(
        types.DidOpenTextDocumentParams(
            text_document=types.TextDocumentItem(
                uri=uri,
                language_id="python",
                version=version,
                text=path.read_text(encoding="utf-8") if text is None else text,
            )
        )
    )
    return uri


def change_text(client, uri: str, version: int, *changes) -> None:
    """Send didChange; each change is (text,) for full sync or (range, text)."""
    events = []
    for ch in changes:
        if len(ch) == 1:
            events.append(types.TextDocumentContentChangeWholeDocument(text=ch[0]))
        else:
            events.append(types.TextDocumentContentChangePartial(range=ch[0], text=ch[1]))
    client.text_document_did_change(
        types.DidChangeTextDocumentParams(
            text_document=types.VersionedTextDocumentIdentifier(uri=uri, version=version),
            content_changes=events,
        )
    )


def rng(l1: int, c1: int, l2: int, c2: int) -> types.Range:
    return types.Range(types.Position(l1, c1), types.Position(l2, c2))


async def eventually(
    probe: Callable[[], Any | Awaitable[Any]],
    pred: Callable[[Any], bool] = bool,
    timeout: float = 10.0,
    interval: float = 0.1,
):
    """Poll ``probe`` until ``pred(result)`` holds; return that result.

    On timeout raises AssertionError carrying the last observed value.
    """
    deadline = time.monotonic() + timeout
    last = None
    while True:
        last = probe()
        if _asyncio.iscoroutine(last) or isinstance(last, _asyncio.Future):
            last = await last
        if pred(last):
            return last
        if time.monotonic() > deadline:
            raise AssertionError(f"condition not met within {timeout}s; last value: {last!r}")
        await _asyncio.sleep(interval)


async def settle(client, quiet: float = 1.2, timeout: float = 20.0) -> None:
    """Wait until no new publishDiagnostics arrived for ``quiet`` seconds."""
    log = client.diagnostics.log
    deadline = time.monotonic() + timeout
    last_len, last_change = -1, time.monotonic()
    while time.monotonic() < deadline:
        if len(log) != last_len:
            last_len, last_change = len(log), time.monotonic()
        elif last_len > 0 and time.monotonic() - last_change >= quiet:
            return
        await _asyncio.sleep(0.05)
    raise AssertionError("publishDiagnostics never settled")


def codes(diags) -> list[str]:
    return [d.code for d in diags if isinstance(d.code, str)]


async def workspace_symbols(client, query: str = "") -> list[Any]:
    res = await client.workspace_symbol_async(types.WorkspaceSymbolParams(query=query))
    return list(res or [])


def symbol_uri(sym) -> str:
    loc = sym.location
    return loc.uri
