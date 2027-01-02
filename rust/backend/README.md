# taratsa_backend

Rust (axum) backend of the Pustaka site (branch `taratsa`).

## Status

Rust is the only backend: no Flask/Python application exists in the runtime image or the repository (`cps/` is gone).
Everything below is current. Where a port section compares against "Flask", says a case is "proxied to Flask" or
mentions a Flask fallback, that describes the parity work at port time: today the case is an explicit Rust status
response (404/405/501) unless the route is listed as supported.

## Design

 - **Shared databases, explicit Rust writers.** Rust owns the app.db initialization and ported writes: anonymous download counters,
   authentication state, book-manager delete/merge state, metadata backup marks and webhook-upload book/files. Calibre metadata.db
   remains Calibre-owned. Settings are re-read from app.db at most once per second.
 - **Same signing key.** `flask_settings.flask_session_key` (or `SECRET_KEY`) signs the `/files` URLs; `src/signing.rs` and
   `frontend/scripts/seed.ts` stay byte-identical.

## Metadata and OCR torrents

Build each independently at `/admin/torrent`, or as the app user with `taratsa_backend torrent metadata`
and `taratsa_backend torrent ocr`. `/torrent/` links their separate magnets and downloads.
The metadata torrent contains only the complete Calibre catalogue (`metadata.db`). The OCR torrent contains only
`ocr.zip`, with available current UTF-8 `<book id>/pdf.txt` and `<book id>/epub.txt` text. Neither includes book
files or advances the book magnet, RSS feed or batch list. OCR is not run during publication.
Only publish libraries intended to be public in their entirety.
## Ported routes

| Route | Rust | Notes |
|---|---|---|
| `/health`, `/healthz`, `/readyz`, `/healthz/live`, `/healthz/ready` | `src/health.rs` | same paths and payload keys as `cps/health.py`; `process` names the Rust runtime |
| `/metrics` | `src/metrics.rs` | valid Prometheus text with Rust and `calibre_*` families; database/query/cover counters are computed in Rust. No Flask fallback. `taratsa_mcp_tool_calls_total{tool,status}` counts public MCP tool calls |
| `/mcp`, `/mcp/` | `src/mcp.rs` | public read-only MCP server (Streamable HTTP, JSON-RPC, stateless): `initialize`/`ping`/`tools/list`/`tools/call`; tools `search_catalog`, `search_book_text`, `get_book`, `get_book_text`, `list_sections`; guest visibility, 120 tool calls/min per IP, `private, no-store`; one Umami `mcp-tool` event per call (no query text/body) |
| `/files/<id>/<fmt>/<version>/<sig>[/<name>]` | `src/files.rs` | signed, immutable, never counts a download; `Range`/`ETag`/`Last-Modified` from `tower-http` |
| `/cover/<id>[/<resolution>]`, `/cover_thumb/<id>[/<resolution>]` | `src/cover.rs` | Rust serves cached files, generates missing thumbnails/placeholders and converts WebP; inactive ACL/Drive branches are explicit 501 responses |
| `/series_cover/<id>[/<resolution>]` | `src/cover.rs` | Rust serves the first cover with a cached/generated thumbnail; a configured series-thumbnail task is an explicit 501 |
| `/download/<id>/<fmt>[/<name>]` | `src/download.rs` | anonymous only: counts the download in `app.db` and 302s to the signed `/files` URL; identity and failure cases return explicit Rust status responses |
| `/opds/download/<id>/<fmt>/` | `src/opds_download.rs` | Streams a private download, sharing native PDF/EPUB metadata exports with signed downloads when enabled. Counts successful acquisitions. |
| `/login`, `/login/2fa` | `src/login.rs`, `src/auth_page.rs` | the password step (Flask-WTF CSRF, Turnstile, werkzeug scrypt) and the second step (TOTP or a recovery code); mints Flask's `session`/`remember_token` cookies and the `user_session` row; LDAP/OAuth and `forgot` return explicit Rust unsupported/not-found responses |
| `/me/2fa[/start|/confirm|/disable]` | `src/twofa.rs` | enrolment (QR + secret), the one-time recovery codes, and disabling with a current code; `src/secretbox.rs` seals the secret with the app's `.key` |
| `/opds`, `/opds/…` | `src/opds.rs`, `src/opds_guard.rs` | public anonymous OPDS; optional Basic identity, 2FA Basic refusal (403), explicit Rust 404/400/500/501 responses for unsupported shapes/settings, and one Umami `opds-feed` event per rendered feed |
| `/opds/cover/<id>`, `/opds/thumb_240_240/<id>`, `/opds/cover_240_240/<id>`, `/opds/cover_90_90/<id>` | `src/cover.rs` | original JPEG shape, Rust-owned |
| `/oai`, `/oai/` | `src/oai.rs` | OAI-PMH 2.0 with `oai_dc`: Identify, ListMetadataFormats, ListSets (`noSetHierarchy`), GetRecord, ListIdentifiers, ListRecords; guest visibility, `from`/`until`, 100 per page, stateless tokens, `deletedRecord=no` |
| `/fulltext/run`, `/admin/fulltext/status` | `src/fulltext_index.rs` (chunker `src/fulltext.rs`, writer `src/luxir.rs`) | the full-text index rebuild the dashboard button queues: walks every PDF/EPUB `data` row and every book description (`comments`, indexed as pseudo-format `DESC`), indexes the formats with cached text, removes books that left the library and stale description chunks; one job at a time, `status` returns its progress. Chunker output and the written rows for OCR/EPUB are identical to the deleted `cps/fulltext.py`/`fulltext_store.py` (2,961 chunks of book 19235, hash equal). `taratsa_backend fulltext-reindex` runs the same rebuild from the shell; `taratsa_backend fulltext-descriptions` indexes only descriptions. Description changes in the editor, agent approvals and uploads update `DESC` chunks in the background; `/internal/fulltext/replace` with `format: "DESC"` re-reads `comments` |
| `/internal/fulltext/{replace,delete-book,delete-format}` | `src/fulltext_index.rs` | loopback-only pushes from Flask after fresh OCR text, a deleted book or a deleted format (403 for any other peer) |
| `/admin/clippings[/…]` | `src/clippings_admin.rs` (store: `src/clippings.rs`) | the clippings dashboard: list with search/status/publication filters and paging, the editor, `raw`, `delete` (to `.trash`), the multipart import, and the admin role check; the files it writes are byte-identical to Flask's (PyYAML-shaped frontmatter, checked by `tests/data/clippings.json`). `POST /admin/clippings/preview` renders locally with pulldown-cmark + ammonia; its CommonMark/fence whitespace differs from markdown2. Images (`src/clipping_media.rs`): the editor's `POST /admin/clippings/media` (max 10 MiB, 40 MP) re-encodes to WebP (long edge ≤3000 px, EXIF dropped) as `<clippings>/media/<sha256>.webp`, shown publicly as `/kliping/media/<sha256>.webp`. Agents upload with `POST /api/admin/v1/clippings/media` (private in `media/.pending/`) and propose an entry with `POST /api/admin/v1/clippings`; approval at `/admin/agent-changes` publishes the images and creates it |
| `/admin/pdf-audit`, `POST /admin/pdf-audit/run`, `POST /admin/pdf-audit/book/audit`, `POST /admin/pdf-audit/book/compress`, `GET /admin/pdf-audit/compressed/{id}` | `src/pdf_audit.rs` | PDF compression audit: parses the largest N PDFs (default 500, `0` = all; checkpoints every 10 books) into `analysis/pdf_audit.json`, audits one book on demand, and compresses one book with Ghostscript into `processed_books/pdf_compression/<id>/` (download via the last route); no library file is modified |

### `/admin/books/bulk` and `/api/webhook/upload`

`src/books_bulk.rs` handles archive/unarchive, set-one-field, delete and merge. Merge validates a selected keep-book and
confirmation, copies only missing formats to the kept folder, inserts the target format rows, then deletes each source
through `src/books_delete.rs`. A missing/unreadable source format leaves that source intact and removes any files copied
for it. Read/unread are retired (account-only state, no Rust equivalent).

`src/webhook_upload.rs` sets a route-local 180 MiB multipart body limit for `/api/webhook/upload`; the proxy allows
500 MB. This avoids Axum's default small body cap while keeping the larger allowance off unrelated routes.

All routes are answered by Rust. Unsupported inactive integrations and compatibility shapes return explicit no-store
responses; there is no Flask fallback. The security headers of `src/security.rs` apply to every response.

### Cover cards and compatibility

A coverless book gets a generated card from `src/cover_render.rs`, using the same cache-name recipe as the former
placeholder implementation. Rust writes JPEG/WebP cards atomically and generates thumbnail/WebP cache misses locally.
The rendering is visually equivalent to the former Pillow card; WebP bytes are intentionally lossless and therefore not
byte-identical to Pillow's lossy encoder. Existing source and cache files preserve the tested headers and range behavior.

Series covers use the first linked book with a cover. A configured series-thumbnail task is explicitly unsupported.

### OPDS feeds and 2.0 (`src/opds.rs`)

Atom feeds and OPDS 2.0 share every URL. OPDS is public even when `config_anonbrowse` is off; optional Basic auth
identifies a user (invalid credentials 401, valid credentials for a 2FA account 403). Unsupported settings (Drive,
restricted/custom columns, reverse-proxy login), a locale outside `en`/`id`, `/opds/hot`, `/opds/discover` and
`/opds/shelfindex` are explicit no-store responses; there is no Flask fallback. Search uses the Rust trigram index and
the `limit+1` estimate (~15 ms warm). OPDS 2.0 answers when `Accept` ranks `application/opds+json` above Atom and
validates against `specs.opds.io/schema/feed.schema.json`. Every rendered feed sends one Umami `opds-feed` event
(`feed`, `format` atom/opds2, `entries`, country/UA; the URL is `/opds/<kind>`, never the search term) through
`src/analytics.rs`; `/opds/download` already sends the shared `file-download` event.

### OAI-PMH (`src/oai.rs`)

`GET` and `POST /oai` (and `/oai/`) serve the mandatory `oai_dc` format from `metadata.db`; no OAI state is stored.
Datestamps are Calibre's `last_modified` (second granularity), identifiers are `oai:pustaka.taratsa.id:<book id>`,
and deletions are not tracked (`deletedRecord=no`): a book deleted from Calibre simply stops being listed.

Records are the books the anonymous guest may see (guest language and tag filters); a configured restricted column
answers 503 because that visibility rule is not modelled. `dc:*` carries title, authors, tags, plain-text comment,
publisher, a reliable publication date (the 31-day Calibre import-date placeholder is dropped), `Text`, the format
MIME types, the canonical book URL, ISBN/ISSN/DOI identifiers, languages and series + index.

`ListRecords`/`ListIdentifiers` page at 100 records with a stateless `v1.<offset>.<from>.<until>` resumption token.
`OAI_BASE_URL` overrides the advertised base URL (otherwise `X-Forwarded-Proto` + `Host`), and `OAI_ADMIN_EMAIL`
defaults to `redaksi@taratsa.id`. Responses are `text/xml; charset=utf-8` and `private, no-store`; XML-illegal control
characters are removed. nginx must route `/oai` and `/oai/*` to `calibre-web-automated:8084` before the Astro
catch-all. Tests: `tests/oai.rs`.

### MCP server (`POST /mcp`)

`src/mcp.rs` serves a public, read-only MCP server over Streamable HTTP (JSON-RPC 2.0, `POST` only, no SSE).
`initialize` negotiates `2025-11-25` / `2025-06-18` / `2025-03-26` / `2024-11-05` and returns an optional `Mcp-Session-Id`
used only to associate the client name from `clientInfo` with later analytics; requests do not need a session. Five
tools run as the anonymous guest with the same language/tag/archive visibility filters as public routes:
`search_catalog` (query syntax, field filters, format/language/year filters, sort, paging), `search_book_text`
(Luxir `search_passages`, same query/fuzzy rules and 500-book window as `/search/text/`), `get_book`,
`get_book_text` (cached OCR/EPUB text only, paged by characters; never starts OCR) and `list_sections`. No account,
upload, admin or write tool exists.

Responses are `private, no-store`; tool calls are limited to 120/min per client IP. Each `tools/call` increments
`taratsa_mcp_tool_calls_total{tool,status}` on `/metrics`, logs one `MCP tool call` line (no query text or book
content) and sends one Umami `mcp-tool` event through `src/analytics.rs` (same `/api/send` endpoint and website id as
`file-download`; properties `tool`, `status`, `client`, `client_version`, `country`, `results`; `DNT: 1` skips it and
`UMAMI_URL=off` disables it). nginx must route `/mcp` and `/mcp/*` to Rust.
`/.well-known/ard.json` lists the MCP server as an entry and `llms.txt` links `/mcp`. Tests: `tests/mcp.rs`.

### Photo scan

`taratsa_backend gallery-scan [book id] [page limit]` resumes from `gallery.db` beside `app.db`. `taratsa_backend
fulltext-reindex` rebuilds Luxir's `text_chunks` from the OCR cache plus book descriptions and `video_chunks` from
the video catalogue, for migrations and repairs without a browser session; `taratsa_backend fulltext-descriptions`
indexes only the descriptions (`DESC` pseudo-format).
Each completed page and its photos are saved together. Do not run a CLI scan and a dashboard scan
at the same time. `PHOTO_THREADS` controls CPU inference threads (default a quarter of the available cores, capped at
2, so request handling keeps most of the machine; an explicit setting can use all cores). The queue job runs at Linux
nice +10 (restored when the job ends), so its ONNX threads and `pdf_render` children yield to request threads. The public
gallery API (`/api/gallery`, `/sitemap`, `/books`, `/decades`) keeps serialized JSON for 60 s in a bounded in-process
cache (256 entries / 64 MiB, keyed by query, library and guest filter), matching its `Cache-Control: max-age=60`.
Uncached queries are bounded (2 `?q=` searches and 4 other queries at once, identical ones share one run); a request
still waiting after 2 s gets `503` with `Retry-After: 5` and `no-store`.
`/api/gallery/sitemap` serializes typed structs in one pass; Astro's sitemap route caches rendered XML per page (full
pages 1 h, filling page 60 s).

Backend replicas (`calibre-web-backend`) are deployed through the stable `calibre-web-automated` TCP gateway
(`taratsa_backend gateway`, target in `./docker/gateway/backend-target`) with `scripts/deploy-backend.sh`. SIGTERM drains in-flight
HTTP connections before exit, so a rolling deploy keeps long downloads and uploads alive on the old replica.

Engines (`gallery_engines.rs`): the in-process RF-DETR model and any number of remote `rfdetr_server`s
(`rust/rfdetr_photo/src/bin/rfdetr_server.rs`) share ONE queue of pages, each on its own thread, so faster hardware
simply takes more pages and nothing is split in advance. `PHOTO_URL` lists the servers (comma separated, e.g.
`http://100.73.167.16:8091`); `PHOTO_LOCAL=1|0` adds or removes the in-process model (unset: used only when `PHOTO_URL`
is empty, so a one-engine install behaves as before; `PHOTO_THREADS` sizes it). PDFium renders ahead while pages are in
flight (one per engine, plus one), and results are committed in page order, so `scans.done` still means "pages 1..=done
are finished" and a cancel loses at most the pages in flight. A remote page goes over as a fast-compressed PNG (lossless,
so boxes match the local detector); a request with no answer is retried three times (5 s, 15 s, 30 s); an engine that
still does not answer hands its page to another engine and is probed every 5 s until it is back. Only when EVERY engine
is down does the scan end, with what was committed kept. A start where no engine answers fails like a missing model.
The score threshold is 0.45 (`THRESHOLD`); pages already scanned at the earlier 0.65 are not rescanned. The remote
server is CPU-only and serves one page at a time.

Cost (`gallery_stats.rs`): like OCR, every file the scan works on appends one line to
`<OCR cache dir>/../analysis/gallery_attempts.jsonl` (outcome, units, photos, wall, render and encode time, this
process's CPU time from `/proc/self/stat`, and per engine kind `local`/`remote` the units, busy time, request bytes and
retries) and the corpus rebuild attaches a `gallery` summary to `corpus.json`, shown on `/data` ("Sumber daya pemindaian
foto"). A remote engine's time is the caller's view (network and the server's queue included); the load on that host is
not visible and is not estimated. No titles or host names are logged.

### Operator and agent API

`GET /api/admin/v1/{health,tasks,queue,users,audit,ocr,entities,gallery,fixity,library}` (`src/admin_api.rs`) answer
JSON for an operator or an agent that cannot hold a browser session. Authenticate with `Authorization: Bearer <key>`
where the key is created by a signed-in administrator at `/admin/agent-access` (`src/agent_keys.rs`; only a SHA-256
hash is stored in `app.db` `agent_api_key`, revocable at once, `last_used_at` refreshed at most once a minute). The
static `ADMIN_API_TOKEN` environment variable (32+ characters) also works as an ops fallback. With neither a key nor
the variable every route is 404. Reads are GET only (other methods on read routes: 405 once authenticated), every
database is opened read-only, no secret is returned (no hashes, 2FA data, sessions, keys or token hashes), 60 failed
attempts a minute per client address lock that address out (429; `Cf-Connecting-Ip`/`X-Forwarded-For`, else the socket
peer). nginx routes `/api/admin/v1` and `/api/admin/v1/*` to the backend; lists take
`?limit=` (cap 500). While editing, call it on the Docker network or with `docker compose exec calibre-web-backend curl -H
"Authorization: Bearer $ADMIN_API_TOKEN" http://127.0.0.1:8084/api/admin/v1/tasks?status=running`.

Agents can also read and propose metadata changes (`src/agent_changes.rs`): `GET /api/admin/v1/books?q=` and
`GET /api/admin/v1/books/<id>` return the editable metadata (title, authors, tags, series, series_index, publisher,
languages as ISO 639-2 codes, pubdate, rating, comments, plus formats/identifiers); `POST /api/admin/v1/books/<id>/changes`
takes `{"changes": {"field": value, ...}, "note": "optional"}` and stores a PENDING proposal (`agent_change` in
`app.db`); `GET /api/admin/v1/changes[?status=&book_id=]` and `/changes/<id>` follow it. There is no delete endpoint and
a proposal cannot clear a field (empty string/list, empty authors/tags/languages, rating 0, pubdate 0101-01-01 are
refused); the allowed fields and bounds are in `agent_changes::canonicalize`. Nothing touches `metadata.db` until a
signed-in superadmin approves it at `/admin/agent-changes` (`src/agent_admin.rs` serves the session JSON
`GET /api/admin/agent-changes?page=N` and the CSRF-protected form posts `POST /admin/agent-changes/<id>/approve|reject`;
review 50 pending proposals per page, newest first. Bulk actions never replace files.
`POST /admin/agent-changes/apply` approves the ticked `ids` (`scope=selected`) or all pending metadata proposals (`scope=all`) in
one request, applying each through the same `agent_changes::approve` path and redirecting with
`?done=applied&count=N[&skipped=M]` or the single-decision error codes).
Approval applies the edit through `bookedit::save_full` (one transaction, folder move for title/author edits, duplicate
scan pending) and writes an `agent_change` audit row; the agent token cannot approve, and a non-admin session gets 403.
The table is created by `authdb::ensure_schema`; a row caught in `applying` by a restart becomes `failed`.

#### Propose a file replacement

Set `AGENT_KEY` from `/admin/agent-access`. Send the file itself, not multipart or base64. For example:

```bash
api=https://pustaka.taratsa.id/api/admin/v1
book=123
auth="Authorization: Bearer $AGENT_KEY"
curl -fsS -H "$auth" "$api/books/$book"
curl --fail-with-body -H "$auth" -H 'Content-Type: application/pdf' \
  --data-binary @corrected.pdf "$api/books/$book/replacements/pdf?note=Missing%20pages"
# Replace 456 with the proposal id returned above (not the book id).
curl -fsS -H "$auth" "$api/changes/456"
```

For EPUB use `/replacements/epub`, `application/epub+zip` and the `.epub` file. The JSON response has
`id`, `book_id`, `status`, `note` and `changes.replacement` with `format`, `size`, `sha256`, `previous_size`
and `previous_sha256`. Sizes are bytes. A `pending` proposal has not changed the book.

`400` means invalid input or identical bytes; `404` can mean the book or format is missing. Notes allow up to
500 characters without control characters. `413` means the body is too large (a proxy may impose a lower limit).
`429` can mean both upload slots are busy or the shared 1,200 proposals/hour per client address limit was reached.
`507` means pending storage is full; have an administrator review the backlog before retrying.

For an existing format, `POST /api/admin/v1/books/<id>/replacements/pdf` (or `epub`) with the same bearer key,
raw bytes (`curl --data-binary @book.pdf`), and optional URL-encoded `?note=...`. Limit 180 MiB per file, 2 GiB
pending. A 201 returns the pending change ID, both sizes and SHA-256 digests. Only a signed-in administrator can
download the pending attachment at `/admin/agent-changes/<id>/file`. Treat it as untrusted. Approval requires
confirmation (`replace=yes`), one at a time or in bulk (`POST /admin/agent-changes/apply`; with `scope=all` only
proposals up to id `until`, the newest the review page listed), and refuses changed bytes or a fixity mismatch. The previous file stays in
`agent-files/<id>.original.<format>` beside `app.db` until manually removed. Rejection discards the staged upload.
Run OCR and gallery scans to repopulate derived results for the new file.

#### Manage keys
Keys are managed at `/admin/agent-access` (Astro page `frontend/src/pages/admin/agent-access.astro`; `src/agent_keys.rs`
owns the table): `GET /api/admin/agent-access` (session JSON: keys, `max_active`, `env_token`; never a token or hash),
`POST /admin/agent-access/create` (form `name`, admin + CSRF) and `POST /admin/agent-access/<id>/revoke`. A created
token is shown once: the create redirect carries it in a 120 s HttpOnly `pustaka_agent_key` cookie that the Astro page
prints and clears; the database stores only SHA-256 (`token_hash`), max 50 active keys, names 1–64 characters without
control characters, `last_used_at` refreshed at most once a minute; audit rows `agent_api_key` record create/revoke
without any token material.

### Administration dashboard

Route `/admin`, `/admin/` and `/admin/view` to Astro, not Rust. Astro forwards the session cookie to
`GET /api/admin/dashboard` on `BACKEND_URL`. Anonymous requests return 401 to Astro; signed-in non-admins
receive only their own navigation details. The private administrator response includes users, the newest torrent,
queue limits, the session CSRF token and `pending_changes`. Keep `/admin/alive`, `/admin/queue-workers` and other
actions on Rust. The agent review page `/admin/agent-changes` is Astro too (`frontend/src/pages/admin/agent-changes.astro`)
and so is the key page `/admin/agent-access` (`frontend/src/pages/admin/agent-access.astro`):
route it to Astro and keep only the approve/reject POSTs on Rust. The worker limit defaults to one; only different
kinds of parallel-safe jobs can overlap.

### Static files

Public static files (CSS, JS, fonts, icons) live in `frontend/public/static`, served by Astro; pdf.js comes from the
`pdfjs-dist` npm package. The backend keeps only `assets/` (`ASSETS_DIR`): `translations/`, `generic_cover.jpg` and `sentiment_model/`.

### `GET /api/read/<id>/pdf`

The viewer data for the Astro page `/read/<id>/pdf` (`src/reader.rs`): the signed `/files` URL (`/show/<id>/pdf` when the
book has no PDF), title, catalogue details and the download flag, as JSON, `private, no-store`. Gates: library settings,
login, archived books, then visibility with the guest's (or verified session's) language and tag filters, read fresh on
every request. Requests it cannot answer exactly (reverse-proxy login, a restricted column, Google Drive, anonymous
browsing off, an invisible book, an unknown or non-numeric id) answer explicit no-store errors. The HTML shell, its
template and the translated "PDF Reader" label are gone with the move of pdf.js to the frontend.

### `/api/read/<id>/ocr[/<fmt>]` and `.../ocr/status[/<fmt>]`

A precompute scan checks the cache separately for each book format. On a miss, EPUB text is extracted locally;
PDFs go to TurboOCR at 200 dpi, reduced for oversized pages. A PDF stream has one resolution for the entire file.
The OCR cache key includes the book id, format, file name, size, modification time and cache and format versions
(`src/ocr_status.rs`). Resolution and `TURBOOCR_MODE` are deliberately absent: changing either does not reprocess
cached files. Replacing a PDF changes the source fingerprint, so the next scan extracts its text again.

For sparse newspaper scans, run `docker compose exec -T calibre-web-backend curl -fsS --data '43994' http://127.0.0.1:8084/internal/ocr/recover`.
Select 1–100 comma-separated book IDs in priority order. This loopback-only job retries cached PDFs below 100
alphabetic words (at least three letters) per page using TurboOCR only. It requires the same page count, at least
100 words per page, 100 distinct words and twice the old word count. These checks measure density, not accuracy.
Accepted replacements refresh Luxir and queue one text analysis. Follow or cancel on `/tasks` between files;
OpenObserve: `taratsa_task_progress{task="Sparse OCR recovery"}`. A failed index write needs a full-text rebuild.

If TurboOCR fails (including outages), Compose tries local Tesseract with `TESSERACT_LANGS=ind+eng+nld`.
Set `TESSERACT_LANGS=` to disable it. Outside Compose, opt in by setting the languages and installing
Poppler utilities (`pdfinfo`), the `pdf_render` binary (tests: `cargo build --release --bin pdf_render` first) with `libpdfium.so` (`PDFIUM_LIB`), GNU timeout, Tesseract and trained data. Each process handles one local
book at a time, one CPU thread per page. Local text lacks TurboOCR's layout analysis and remains cached
when the GPU returns. Failed or entirely blank local runs leave the original error and retry policy intact.

PDF compression targets 300 dpi or, for oversized scans, a 3000 px long edge. Both modes raise the resolution when
needed to preserve 2500 px on the long edge or the original size if smaller. This is not an OCR accuracy check.
Use **Make a copy only** for review. **Compress and replace PDF** permanently replaces the original after checksum,
page-count and savings checks (at least 1 MiB and 5%).

`GET /api/analysis/corpus` serves a stored corpus snapshot whose integral version is within
`MIN_SUPPORTED_ANALYSIS_VERSION` (13)..`ANALYSIS_VERSION` (15), including optional `word_trends`
(publication-decade word over/under-representation; only reliable dates 1800..2029) and `ocr` plus `entities`
summaries; older compatible snapshots need not carry v14/v15 optional fields. `202 {"state":"pending"}` when the
version is unsupported or the file is missing. The admin button
"Compute Text Analysis Now" and `taratsa_backend text-analysis` both rebuild it from the OCR cache. `/data` reads it
server-side.

The rebuild keeps a per-book binary tokenization cache in `<OCR_CACHE_DIR>/../analysis/token-cache/<OCR source
stem>.tok`, keyed by the exact OCR cache source identity (`ocr_status::CacheKey`/`cache_file_name`: book id, format,
name, size, mtime and `CACHE_VERSION`) with `TOKEN_CACHE_VERSION` in the payload. Both passes reuse valid caches
instead of parsing OCR JSON or re-tokenizing; misses (missing/corrupt/truncated/version-mismatched, or a new source)
are tokenized on the Builder pool in batches and written atomically before aggregation, and write failures are
non-fatal. A successful build writes `<analysis>/corpus_inputs.json` after the three outputs with
`analysis_version`, `token_cache_version`, `documents` and the ordered entries (`id`, `format`, `path`, `name`,
`authors`, `languages`, reliable `year`, `ocr_source` filename or null); if the manifest still matches and all three
outputs are readable at the current `ANALYSIS_VERSION`, the rebuild is skipped and returns the stored document count.
Metadata/author/language/year/source changes, version changes and missing/corrupt manifests or outputs rebuild, and
stale token caches are pruned best effort. Bump `TOKEN_CACHE_VERSION` when `text::tokenize`, `text_html` splitting or
the binary layout changes; bump `ANALYSIS_VERSION` too when stored statistics change (the manifest/output gate forces
the rebuild). The token cache duplicates tokenized text beside the OCR JSON: a 200-book ready-OCR sample measured 36%
of the OCR JSON size (10.5 KB/book average, ~0.3 GB scaled to 29,309 books). Global aggregation still reads every
cached input; incremental only skips retokenization and unchanged no-op rebuilds (synthetic release check: 400 books,
20.8M chars: cold 0.65-0.68 s, cache hit 0.46-0.48 s, unchanged skip 9 ms).

Measured against live Flask (2026-11-27), Rust on a copy of `app.db` with the real OCR cache read-only: 1,200 random
book/format pairs, 1,186 answered by Rust and identical to Flask in status, every header except `Date` and body; the 14
Rust did not answer are Flask's (`available:false` for 11 PDFs not yet OCR'd, 404 for 3 books whose PDF is not a PDF).
Edge shapes (`PDF`, `Pdf`, `00004644`, `%34644`, `?x=1`, `%70df`) match Flask; a trailing slash, `txt` and an unknown book
reach Flask. 800 books of `/read/<id>/pdf` were rechecked on the refactored binary: 0 differences. Traffic that justifies
it: 195 requests in 71 s from `pustaka-astro` (the book page asks per format), 28 ms each in Flask's single gevent loop.
Astro sends no cookie from the server-side fetch unless the visitor has one, so the visitor's own requests hit this route.

Live: `@rust_ocrstatus` in the production Caddyfile (`path_regexp ^/api/read/[0-9]+/ocr(/status)?(/(pdf|epub))?$`, Rust
first and Flask as failover, inside `@flask` so the `@reader` no-store headers apply; backup
`Caddyfile.pre-ocr-document.2026-11-27`), the image rebuilt from `6319bbf8c`, and the Astro service's
`BACKEND_URL=http://calibre-web-automated:8084` (compose), so the book page and the text reader call Rust directly.
Verified live: the cached document and status answer from Rust, unknown books and EPUB misses reach Flask (which
extracts and caches, so the next call is a hit), and both Astro text pages (`/read/<id>/ocr/<fmt>/`) answer 200.

The document route (`GET /api/read/<id>/ocr[/<fmt>]`) adds Flask's `jsonify` body on the same cache hit:
`{"book":{"id":N,"title":"…"},"document":{"markdown_html":"…","page_count":N,"pages_routed_to_ocr":N,
"processing_time_ms":N}}\n` with keys sorted, `ensure_ascii` string escaping (`pyjson.rs`) and `Cache-Control:
private, no-store`; every miss (202 with the job state, or a 404) stays Flask's. Compared with live Flask on the same
1,200 pairs: 1,186 answered by Rust, 0 differences, the largest (3.4 MB) in 4-10 ms.

Ordering trap worth remembering: pointing Astro at `:8084` BEFORE this route existed made Rust answer its own 404 for
`/api/read/<id>/ocr/<fmt>` (no catch-all exists), so both OCR text pages returned 404 for about 15 minutes
(2026-11-27 22:2x WIB). Add the Rust route first, then switch `BACKEND_URL`; a 404 from Rust is not proxied.

### `/show/readium/<id>/…`

Port of `cps/readium.py`: `manifest.json`, `positions.json` and every zip member, for the ANONYMOUS visitor
(`src/readium.rs`). The manifest and position list are built as ordered [`pyjson::Py`] values and written with Python
`json.dumps` shape (key order, `", "`/`": "` separators, `ensure_ascii`, `repr` floats), so the bytes equal Flask's.
The XML side is a small namespace-aware DOM over quick-xml with lxml's parser settings modelled: entity references are
expanded (`&amp;`, `&#233;`), line endings normalised (CRLF inside a paragraph was one real off-by-one), attribute
values normalised, comments kept as text-bearing nodes, `posixpath`/`urllib` path and URL rules reproduced.

Members that WOULD need rewriting (`<script>`, `on*`, `srcdoc`, `javascript:` URLs) are sanitised in Rust; an
unparsable member and every `text/html` member are 404s. A clean member is served with its exact bytes, which is every
member of the real library (~6,000 checked, none modified). Cookies are decoded in Rust and the guest gates (viewer
role, archived books, restricted column, reverse-proxy login, Google Drive) answer explicit statuses: 401/501, never
a Flask hand-back.

Measured against live Flask (2026-11-27): 300 EPUBs × (manifest, positions) = 600 bodies identical in status, headers
(except `Date`) and bytes, plus `304` on a matching `If-None-Match`; 558 resource members (XHTML, CSS, WebP, PNG, JPEG,
SVG) identical, the only proxied ones the 8 `text/html` members. Live: `@rust_readium` (`path_regexp
^/show/readium/[0-9]+/`, backup `Caddyfile.pre-readium.2026-11-27`), the EPUB reader renders and turns pages in
Chromium with zero console errors, and Flask's access log shows only the cookie-bearing requests.

### Session cookie (`src/session.rs`)

The last Flask-served load was identity traffic: `/read/<id>/epub` 159, `/api/read/*` 112, readium 42 and `/download` 29
requests in three minutes, all carrying a Flask `session` cookie. Rust now verifies that cookie itself instead of handing
every cookie to Flask. It reproduces Flask's stock `SecureCookieSessionInterface`: `URLSafeTimedSerializer(secret,
salt="cookie-session", serializer=TaggedJSONSerializer(), key_derivation="hmac", digest_method=sha1)`,
i.e. `base64url(payload).base64url(timestamp).base64url(signature)` with the signature over the first two segments
using `HMAC-SHA1(HMAC-SHA1(secret, salt), …)`, a 4-byte big-endian timestamp checked against Flask's 31-day
`permanent_session_lifetime`, and a JSON payload that is zlib-compressed (marked by a leading `.` on the base64 TEXT)
when that is shorter. Being named by the cookie is not being logged in: `cps.usermanagement.load_user` also needs a
`user_session` row matching `(_id, _random)` and belonging to that user, and `session_row_matches` reproduces it
(expiry is not checked there, so not here either).

Rules: no `session` cookie, or a verified session without `_user_id` → the anonymous guest (Flask's empty session);
a verified user with the revocation row → that user's own role, language and tag filters (`settings::load_access`);
a cookie that does not verify, or any case this code cannot resolve → Flask. That last rule is deliberate: a user whose
session Rust misreads must never receive the guest view of a book their own filters hide. `SECRET_KEY` overrides the
stored key, `SECRET_KEY_FALLBACKS` is not modelled (unset in production), so an old-key cookie returns an explicit Rust response.

Readium and both OCR routes now take `session::identify` instead of proxying every cookie. Verified against the app
image's itsdangerous (byte-identical cookie decodes, a compressed and an uncompressed payload), a tampered cookie, an
expired one, a revoked `user_session` row, and a user whose denied tag hides the book. Live: the EPUB reader renders
with a real browser session, and only an unverifiable `session=garbage` still reaches Flask.

### `/read/<id>/epub` (`src/epub_page.rs`)

The EPUB reader shell for the ANONYMOUS visitor, a port of `cps/templates/read.html` (the public site has no reader
accounts; only the admin logs in). Rust now MINTS state, not only reads it: Flask's page calls `csrf_token()`, which stores
a value in the session and so always answers with a `Set-Cookie`. Both are reproduced in `session.rs`:

* the session cookie: `{"csrf_token":"<40 hex>"}` (compact JSON, `TaggedJSONSerializer`), zlib only when shorter, signed with
  `hmac` key derivation and salt `cookie-session`, the timestamp as minimal big-endian bytes (4 until 2106);
* the CSRF token: `URLSafeTimedSerializer(secret, salt="wtf-csrf-token")` left on itsdangerous' DEFAULTS, i.e.
  `django-concat` key derivation, not the session's `hmac`. The first version signed it with `hmac`, and Flask's own
  `validate_csrf` rejected it: that was the one real bug of this port, found only by feeding the token to Flask's validator.

Verified: byte-identical to Flask in six locales (`en id de ar zh-TW pt-BR`) for the page body (token aside); 400 random
EPUB books plus 150 whose titles carry HTML/JSON-special or non-ASCII punctuation, all identical in status, body and
whether `Set-Cookie` is sent; Flask's `URLSafeTimedSerializer.loads` and `flask_wtf.csrf.validate_csrf` accept the cookie
and token Rust minted; a returning visitor's valid cookie is reused (no new `Set-Cookie`). Labels come from
`src/reader_strings.json`, generated from the app image's catalogs by `tools/gen_reader_strings.py` (regenerate when
`read.html` or the catalogs change). A logged-in session, a cookie that does not verify, `kepub`, a trailing slash and
every ACL switch go to Flask, because there the page carries a bookmark and `useBookmarks: true`.

Live: `@rust_reader` widened to `^/read/[0-9]+/(pdf|epub)$` (backup `Caddyfile.pre-epubshell.2026-11-28`); 21 requests in
70 s at p50 6.3 ms / p95 20.3 ms with none reaching Flask, a fresh Chromium profile renders three chapter frames and sets
one `HttpOnly; SameSite=Lax` cookie. A new template embedded by Rust must be copied in the Dockerfile's builder stage
too (`read.html` was missed once, the same trap as `readpdf.html`).

### `/book/<id>[/…]` and `/author/<id>[/<page>]` (`src/legacy.rs`)

The legacy numeric URLs of the main host, which Flask answers with a `301` to the canonical slug page and Caddy sends to
Flask (`@legacy_book`, `@legacy_author`). Rust answers the same `301` for the visitor with no cookie or credential:

* **Book**: `book-slugs.json` (`BOOK_SLUGS_PATH`, the file `seed.ts` writes) maps id to slug; the map is re-read when
  the file's mtime changes, like `_get_book_slugs`. `/book/<id>` and `/book/<id>/` give `/book/<slug>/`;
  `/book/<id>/<slug>[/<extra>]` gives `/book/<id>/`. An id missing from the map, a slug that fails Flask's
  `[a-z0-9]+(-[a-z0-9]+)*` pattern, an unreadable map, a library that needs a login and the `old-pustaka` host (which
  renders the real page) are proxied.
* **Author**: the slug is computed from `authors.name` with Flask's `_author_slug` (NFKD, combining marks dropped, a
  table of letters NFKD leaves alone, runs of non-`[a-z0-9]` to one hyphen, `-<id>` when two names collapse to the same
  slug, when the base is all digits or longer than 96). `unicode-normalization` does the NFKD; Python's `unicodedata`
  and the crate both implement Unicode, so a Unicode version gap could differ on a name using a very new character
  (none of the 7,961 authors does: 44 have non-ASCII names, all compared). Pages: `/<n>` and `/page/<n>`, `>1` adds
  `page/<n>/`.
* Everything else is Rust's explicit response: a `%`-containing path, a shape the router does not match
  (`/author/1/page`, `/book/1/a/b/`), an unknown book or author (404), other methods (405).

Checked against Flask on a copy of `app.db` (no counters are written by these routes): 3,873 requests (the 270 authors
with a non-ASCII name, a collision, an all-digit slug, a name over 96 characters or the `author` fallback, 389 more random
authors, page variants, 3,000 book ids, aliases, 14 odd shapes, HEAD, a cookie and the legacy host): 3,870 identical in
status, headers and body. Two differences were Flask's own refreshed `Set-Cookie` on requests it answered; the third
(`/book/<id>/%2e`) came from the old proxy collapsing the segment, which no longer exists. One redirect: Flask
0.6-1.1 s, Rust 0.5-12 ms. `/book/<id>`, `/book/<id>/`, `/author/<id>` and `/author/<id>/2` answer the slug redirect;
an unknown id answers Rust's 404.

### `/download/<id>/<fmt>[/<name>]` (the one route that writes)

Port of `download_link` + `get_download_redirect`, for the ANONYMOUS visitor only. It checks the guest's
`download` role, language and tag filters, that the file exists, then does what `ub.update_download` does (the same
`INSERT ... ON CONFLICT DO UPDATE` on `downloads`, user 0, a connection with `PRAGMA foreign_keys=ON`, 30 s busy
timeout; a failed write is logged, never fails the download), sends the Umami `file-download` event in the
background (`UMAMI_URL=off` disables it; `DNT: 1` skips it) and answers werkzeug's 302 to the signed `/files` URL:
same `Location`, body, `Cache-Control: private, no-store` and `Vary: Cookie` as Flask.

Everything else answers an explicit Rust status (401/404/405/500 as appropriate), and nothing is counted on that path,
so no download is counted twice: a cookie/`Authorization`, reverse-proxy login, hidden anonymous browsing, Google
Drive, a restricted column, a guest without the download role, a Kindle User-Agent, a missing User-Agent (500), a
non-numeric id, and any book/format/file that is missing, hidden or has an unusable name or timestamp.


Measured (2026-11-27, against copies of the live `app.db`, never the live file):

- Redirect: headers and the 513-byte body identical to Flask for book 4644; the file name and percent-encoding
  matched Flask's `get_valid_filename` + werkzeug quoting for 1,800 real books (1,500 random, 300 with special
  characters), 0 mismatches.
- Concurrency: 1,500 Rust `/download` requests (4 clients) next to 1,500 Flask-style writers (3 threads, same SQL, 30 s
  busy timeout, foreign keys on) on one WAL database: 0 failures and 0 lost counts (expected +3,000, got +3,000);
  Rust latency p50 10 ms, p99 336 ms, max 851 ms while sharing the write lock.
- Umami: the `file-download` payload and `User-Agent` equal what `_track_download_analytics` sends (`file` is
  `data.name` + format); `DNT: 1` sends nothing in both.

Deployment: `.env` sets `RUST_BACKEND_LISTEN=0.0.0.0:8084` (reachable only over `caddy_net` as
`calibre-web-automated:8084`; never publish it, it has no authentication). nginx sends `/download/*`, `/cover*`,
`/series_cover/*` and `/files/*` there; the cover `handle_response` blocks (2xx cached for a day, errors `no-store`)
stay in Caddy. The entrypoint restarts Rust 2 s after it exits. A request Rust cannot answer is an explicit error,
never a fallback.

Checked live through https://pustaka.taratsa.id: anonymous `/download/4644/pdf` → 302 with the expected headers, the
followed link downloads 4,808,966 bytes, an unknown id is 404, and the counter moved exactly once per request. First
495 requests: 471 × 302, 24 × 404, no 502, p50 8 ms / p95 19 ms. Covers: 4,510 comparisons against Flask found 0
differences. Baseline before the switch: `/download` ~292 requests per 22 minutes, covers ~12/minute (Flask p50
89 ms, p95 13.6 s).

Rollback: restore the previous Caddyfile (`/home/devuser/backups/Caddyfile.pre-rust-files-v2.2026-11-27` is the
state before `/files`, `Caddyfile.pre-rust-covers.2026-11-27` the `/download`-only state, `Caddyfile.pre-rust-download.2026-11-27` the original) and `caddy reload`; or set
`RUST_BACKEND_ENABLED=false` and `docker compose up -d calibre-web-backend`. Previous images: `calibre-web:pre-rust-files3`, `calibre-web:pre-rust-covers`,
`calibre-web:pre-rust-download`. Rust logs to `/config/rust-backend.log` (errors only unless `RUST_LOG=info`).

### Native exports

`taratsa_backend export <library-dir> <book-id> <pdf|epub> <new-output-file> [books-dir]` embeds catalogue metadata in one copy outside the library. `library-dir` holds `metadata.db`; give `books-dir` only when the book folders are elsewhere (Calibre "separate book files"). The destination must not exist. No OPF sidecar, cover sidecar, template engine or Calibre plugins are involved.

With `config_embed_metadata` enabled, signed downloads and OPDS share these exports. `src/export.rs` reads a checked metadata/format snapshot through [`Taratsa/calibre`](https://github.com/Taratsa/calibre/tree/main), pinned at `781ae7743402c1676c8283013dc7ccf05461dcaa`; our writers (`src/export/epub.rs`, `src/export/pdf.rs`) produce the embedded copy. The crate has no metadata-embedding API, so the format writers stay in this backend. The backend and the crate share one `rusqlite`/`sqlite3` version (`0.41.1`).

The snapshot is read before rendering and compared after it (metadata, stored size, source/cover file identity). The `-r1` version suffix separates the new representation from Calibre exports already cached at the edge. The stable `/files/<id>/<format>` route and crawler policy are unchanged. A busy database during export returns 503; other embedding failures serve stored bytes privately without caching.

EPUB output requires a readable ZIP with matching CRCs, the `application/epub+zip` mimetype, a namespace-valid OPF and at least one resolvable spine resource; encrypted resources are refused. Duplicate manifest hrefs and stale spine itemrefs are tolerated and preserved (books 1404/1405). PDF output requires a terminal `%%EOF` and present page-content references. An owner-password-only PDF (empty user password) is decrypted in memory, updated and re-encrypted with its original handler; a PDF that needs a user password is refused. A damaged cross-reference table is repaired into a rewritten copy only when the output reloads with the same page count (book 646); a stray dictionary among page content streams is ignored (book 40778). `malloc_trim(0)` runs after each fresh export on glibc to release the parsed-document heap; the compose service has `mem_limit: 4g`.

### Rust Calibre crates

- **`Taratsa/calibre`** (fork of `kteal/calibre`, `MIT OR Apache-2.0`, commit `781ae774`): adopted read-only for schema-27/28 validation, catalogue metadata and checked format paths. The crate itself does not embed metadata and exposes SQLite errors as text. Its README asks for provenance/licensing review before publishing the crate.
- **`libcalibre`** (`everydaythingssoftware/citadel`, MIT): not adopted; it also lacks metadata embedding.

### `/files/*` checks

Parity before the switch: 50 real signed URLs (25 PDF, 25 EPUB) compared with Flask, bodies equal apart from the
`xmp:MetadataDate` that every `calibredb export` rewrites; status and headers (`Vary: Cookie`, the 304 headers with
Flask's missing `Last-Modified`) equal after two fixes this found; 404 and 416 pages are Flask's own (Rust hands those
requests over). Simultaneous Rust and Flask exports: 59 of 59 embedded over six rounds (up to 8 + 8 at once), after the
lock fixes. Live, first 5 minutes: 35 requests, all 200, p50 1.0 s, p95 2.1 s (Flask alone had p95 10.3 s, p99 21.6 s).
Books whose export equals their stored file (228, 213: nothing to embed) legitimately return the stored size.

### Behaviour that is deliberately the same as Flask

- **Stale links.** A version that no longer matches 302s to `/download/<id>/<fmt>` with `private, no-store`.
- **First author** in the file name is the lowest author id (what SQLAlchemy's lazy load returns; checked against
  the 1,228 multi-author books of the live library, 0 differences).
- **`last_modified`** is read as UTC from the first `YYYY-MM-DD HH:MM:SS` of the stored text; a `+00:00` suffix
  (two rows) is ignored, as SQLAlchemy's `TIMESTAMP` does.

### Explicitly unsupported (501, never silently wrong)

- Google Drive libraries (`config_use_google_drive`).

Production does not use it (`config_use_google_drive=0`). KEPUB files, if any, are served as stored: there is no converter or metadata embedding for them.

## Run

### Timing targeted operations

The backend and `pustaka-rebuildd` already use `tracing`; expensive request, OCR, corpus-analysis, full-text, Luxir,
cover-render, export, OPDS and rebuild boundaries are `debug` spans. They intentionally record no passwords, cookies,
search terms, titles or file contents.

Enable span close events only for a profiling run:

```bash
RUST_LOG=taratsa_backend=debug RUST_LOG_TIMING=1 ./taratsa_backend
```

Each span close line includes elapsed busy/idle time. `RUST_LOG_TIMING=1` is opt-in and is not set in the production
Compose environment. For CPU attribution, `scripts/profile-rust.sh` builds a scratch debug-symbol release binary and
runs it under `samply` against temporary copies of `app.db` and `metadata.db` (see `docs/profiling.md`); tracing
measures instrumented boundaries but does not identify uninstrumented CPU hotspots.

```bash
APP_DB_PATH=/config/app.db LISTEN=127.0.0.1:8084 RUST_LOG=info ./taratsa_backend
```

| Variable | Default | Meaning |
|---|---|---|
| `APP_DB_PATH` | `/config/app.db` | Flask's app database |
| `LUXIR_URL` | none | Luxir data listener (`http://luxir:9400`); unset disables full-text search and indexing |
| `LUXIR_ADMIN_URL` | data port + 2 | Luxir admin listener (`http://luxir:9402`) for schema creation and the video-index swap |
| `LISTEN` | `127.0.0.1:8084` | bind address |
| `MAX_EXPORTS` | `1` | concurrent native exports; keep low to bound memory for large PDFs |
| `EXPORT_CACHE_MB` | `2048` | size cap for metadata-embedded exports in `CACHE_DIRECTORY/exports`; `0` disables storing, oldest evicted first |
| `SECRET_KEY` | none | overrides the stored signing key, like Flask |
| `ONION_LOCATION` | none | adds the `Onion-Location` header |
| `UMAMI_URL` | `https://umami.taratsa.id/api/send` | Umami endpoint of the server-side `file-download`, `opds-feed` and `mcp-tool` events; `off` disables them |
| `TURNSTILE_SITE_KEY`, `TURNSTILE_SECRET_KEY` | none | Cloudflare Turnstile on the login form; both are required, and without them the widget and the check are off |
| `FLASK_BACKEND_URL` | `http://127.0.0.1:8083` | where anything not ported (and every case Rust refuses) is proxied |

## Check

```bash
cargo fmt --check && cargo clippy --release --all-targets && cargo test --release
```

For a targeted edit/test loop without `--release`, use `scripts/fast-rust.sh test --test <name>` (or `check`); it runs
Forge in a Debian 13 container and adds `forge test --fast` by default (each test in its own process, parallel). Pass
`--no-fast` or set `FAST_RUST_NO_FAST=1` to use the plain test harness.

## Image conversion and delivery

Cover thumbnails, `cover.webp` and gallery variants are generated once per missing file (`rasters::single_flight`); at
most two cover and four gallery conversions run at once, and a cover over 40 MP runs alone. New images over 40 MP
(admin cover upload, embedded EPUB cover) are refused. PDF covers stay within 2000 px even when `pdfinfo` cannot read
the page size. `/api/gallery/<id>/image` takes `?size=sm` (480 px) or `md` (960 px); a cached variant is served without
reading the stored photo. Cover responses vary on `Accept` (WebP or JPEG).

When scheduled cover generation is enabled, uploads and cover replacements also enqueue all three WebP sizes on a
low-priority worker. The queue holds 512 pending books; overflow falls back to on-demand or scheduled generation.
`taratsa_backend warm-thumbnails` fills missing WebP sizes newest ID first, leaving existing files and book folders
untouched. Run as the service user, once at a time, outside the scheduled refresh. It reports progress every 500 books.
`/metrics` exposes `taratsa_thumbnail_*` cache, queue and conversion metrics by size and format.
