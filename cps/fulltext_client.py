"""Push index updates to the Rust backend, which owns the Manticore writer (`rust/backend/src/manticore.rs`).

The full-text index used to be written here (`cps/fulltext_store.py`, deleted 2026-11-30). The writer now lives in
Rust; this module is the small client Flask's OCR job and editor use after fresh text, a deleted book or a deleted
format. Calls are fire-and-forget on a daemon thread, as before: a request or an OCR job must never wait for Manticore,
and a failed push is logged and healed by the next full rebuild (the admin button).

The endpoint is loopback-only on the Rust side (a peer address of 127.0.0.1 proves a local caller), which is why the
URL is a fixed localhost address rather than a service name.
"""

from __future__ import annotations

import json
import os
import threading
import urllib.error
import urllib.request

from . import logger

log = logger.create()

# The formats the index knows (the Rust layout's `FORMATS`): only these have an id range to delete.
FORMATS = ("EPUB", "PDF")

# The Rust process listens beside Flask in the same container (docker/entrypoint.sh starts it on this address).
DEFAULT_BASE = "http://127.0.0.1:8084"
CONNECT_TIMEOUT = 2
PUSH_TIMEOUT = 120


def base_url() -> str:
    return (os.environ.get("RUST_BACKEND_URL") or DEFAULT_BASE).rstrip("/")


def configured() -> bool:
    """Whether the writer can be reached at all (`MANTICORE_URL` gates the writer's own work in Rust)."""
    return bool(base_url())


def _post(path: str, payload: dict[str, object]) -> bool:
    request = urllib.request.Request(
        f"{base_url()}{path}",
        data=json.dumps(payload).encode("utf-8"),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    try:
        with urllib.request.urlopen(request, timeout=PUSH_TIMEOUT) as response:
            return 200 <= response.status < 300
    except (urllib.error.URLError, OSError, ValueError) as error:
        log.warning("[fulltext] %s failed: %s", path, error)
        return False


def _later(path: str, payload: dict[str, object]) -> None:
    def run() -> None:
        _ = _post(path, payload)

    threading.Thread(target=run, daemon=True, name="fulltext-push").start()


def replace_format_later(book_id: int, book_format: str, markup: str | None = None) -> None:
    """Reindex one format after the OCR cache holds fresh text. `markup` is accepted for the old signature and unused:
    the Rust side reads the cache itself, so the two cannot disagree about what was indexed."""
    _ = markup
    _later("/internal/fulltext/replace", {"book": book_id, "format": book_format})


def delete_book_later(book_id: int) -> None:
    _later("/internal/fulltext/delete-book", {"book": book_id})


def delete_format_later(book_id: int, book_format: str) -> None:
    _later("/internal/fulltext/delete-format", {"book": book_id, "format": book_format})
