"""Extended lifecycle tests: did_save, did_close (REQ-ARCH-08..12)."""
from __future__ import annotations

import asyncio
from pathlib import Path

import pytest_lsp
from lsprotocol import types

from conftest import MAXIMAL_CAPS, wait_for_diagnostics

BOOKSHOP = Path(__file__).parent / "fixtures" / "bookshop"
BOOKS_PY = BOOKSHOP / "app" / "routers" / "books.py"
BROKEN_PY = BOOKSHOP / "app" / "routers" / "broken_routes.py"
DEPS_PY = BOOKSHOP / "app" / "deps.py"


@pytest_lsp.fixture(config=pytest_lsp.ClientServerConfig(
    server_command=["./target/debug/fastapi-lsp"],
))
async def client(lsp_client: pytest_lsp.LanguageClient):
    await lsp_client.initialize_session(
        types.InitializeParams(
            capabilities=MAXIMAL_CAPS,
            root_uri=BOOKSHOP.as_uri(),
            workspace_folders=[types.WorkspaceFolder(uri=BOOKSHOP.as_uri(), name="bookshop")],
        )
    )
    yield lsp_client
    await lsp_client.shutdown_session()


def _open(client: pytest_lsp.LanguageClient, path: Path, version: int = 1) -> str:
    uri = path.as_uri()
    client.text_document_did_open(
        types.DidOpenTextDocumentParams(
            text_document=types.TextDocumentItem(
                uri=uri,
                language_id="python",
                version=version,
                text=path.read_text(),
            )
        )
    )
    return uri


async def test_did_save_does_not_crash_server(client: pytest_lsp.LanguageClient):
    """did_save notification must be accepted without error (REQ-ARCH-08)."""
    uri = _open(client, BOOKS_PY)
    await wait_for_diagnostics(client, uri)

    # Send did_save — server should not crash or return an error
    client.text_document_did_save(
        types.DidSaveTextDocumentParams(
            text_document=types.TextDocumentIdentifier(uri=uri),
            text=BOOKS_PY.read_text(),
        )
    )
    # Allow the server to process the notification
    await asyncio.sleep(0.1)

    # Server must still respond to subsequent requests
    await client.text_document_hover_async(
        types.HoverParams(
            text_document=types.TextDocumentIdentifier(uri=uri),
            position=types.Position(line=13, character=6),
        )
    )
    # Result may be None or hover card — just verifying the server didn't crash
    # (a crash would raise an exception before we get here)


@pytest_lsp.fixture(config=pytest_lsp.ClientServerConfig(
    server_command=["./target/debug/fastapi-lsp"],
))
async def raw_client(lsp_client: pytest_lsp.LanguageClient):
    """Un-initialized client; the test picks its own (temporary) root."""
    yield lsp_client
    await lsp_client.shutdown_session()


async def test_did_save_with_changed_diagnostics_publishes_new_set(
    raw_client: pytest_lsp.LanguageClient, tmp_path: Path
):
    """Saving an edit that changes the diagnostic set publishes the new set."""
    client = raw_client
    app = tmp_path / "main.py"
    broken = (
        "from fastapi import FastAPI\napp = FastAPI()\n"
        '@app.get("/items/{item_id}")\ndef get_item():\n    pass\n'
    )
    fixed = broken.replace("def get_item():", "def get_item(item_id: int):")
    app.write_text(broken)
    await client.initialize_session(
        types.InitializeParams(
            capabilities=MAXIMAL_CAPS,
            root_uri=tmp_path.as_uri(),
            workspace_folders=[types.WorkspaceFolder(uri=tmp_path.as_uri(), name="p")],
        )
    )
    uri = _open(client, app)
    diags = await wait_for_diagnostics(client, uri)
    assert any(d.code == "route/param-missing-arg" for d in diags)
    # Editor writes the buffer to disk, then notifies didSave with the text.
    app.write_text(fixed)
    client.text_document_did_save(
        types.DidSaveTextDocumentParams(
            text_document=types.TextDocumentIdentifier(uri=uri), text=fixed
        )
    )

    async def _wait():
        while True:
            ds = client.diagnostics.get(uri, [])
            if not any(d.code == "route/param-missing-arg" for d in ds):
                return ds
            await asyncio.sleep(0.05)

    await asyncio.wait_for(_wait(), timeout=8.0)


async def test_did_close_does_not_crash_server(client: pytest_lsp.LanguageClient):
    """did_close notification must be accepted without error (REQ-ARCH-08)."""
    uri = _open(client, BOOKS_PY)
    await wait_for_diagnostics(client, uri)

    client.text_document_did_close(
        types.DidCloseTextDocumentParams(
            text_document=types.TextDocumentIdentifier(uri=uri),
        )
    )
    await asyncio.sleep(0.1)

    # Open a different FastAPI file to verify the server still processes requests
    uri2 = _open(client, BOOKSHOP / "app" / "main.py")
    diags = await wait_for_diagnostics(client, uri2)
    assert diags is not None, "server must still publish diagnostics after did_close"


async def test_did_close_then_reopen_works(client: pytest_lsp.LanguageClient):
    """A file can be closed and re-opened; the server must republish diagnostics."""
    uri = _open(client, BOOKS_PY, version=1)
    await wait_for_diagnostics(client, uri)

    client.text_document_did_close(
        types.DidCloseTextDocumentParams(
            text_document=types.TextDocumentIdentifier(uri=uri),
        )
    )
    await asyncio.sleep(0.05)

    # Clear stale diagnostics
    client.diagnostics.pop(uri, None)

    # Re-open
    client.text_document_did_open(
        types.DidOpenTextDocumentParams(
            text_document=types.TextDocumentItem(
                uri=uri,
                language_id="python",
                version=2,
                text=BOOKS_PY.read_text(),
            )
        )
    )
    diags = await wait_for_diagnostics(client, uri, timeout=10.0)
    assert diags is not None, "publishDiagnostics must arrive after re-opening a closed file"
