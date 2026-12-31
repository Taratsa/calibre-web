# Pustaka Deployment Guide

## Architecture

```
                    ┌──────────────────────────────────────┐
                    │         nginx (:80/:443)             │
                    │  (own container, proxies by host)    │
                    └───────────────┬──────────────────────┘
                                    │
                 ┌──────────────────┴──────────────────┐
                 │                                     │
        canonical frontend                       Rust backend
        Astro SSR :4321                          :8084
        (Bun runtime, CDN-cacheable)              downloads, OPDS,
                                                  legacy host, APIs
```

The canonical public frontend is Astro Node SSR output running in the
`astro-frontend` container. Its middleware sets shared-cache headers for 200
HTML responses; nginx/CDN caching provides ISR-like reuse without generating
thousands of static pages. The Rust backend serves downloads, OPDS,
numeric redirects, the legacy host, and API routes.

## Services

| Service | Description | Port |
|---------|-------------|------|
| `calibre-web-automated` | Stable TCP gateway (nginx/Astro upstream) | 8084 |
| `calibre-web-backend` | Rust backend (rolling replicas) | 8084 (internal) |
| `astro-frontend` | Astro SSR frontend on Bun | 4321 (internal) |
| `nginx` | Reverse proxy (not in this compose file) | 80/443 |

The compose file builds both application images. Frontend metadata is copied
into the image at build time; rerun the frontend image build after Calibre
metadata changes. This is not a live frontend rebuild watcher.

The Astro frontend also serves the same-origin `/video/` archive and
`/video/<id>/` watch pages from the checked-in dataset in
`frontend/src/data/wordpress-videos.json`. Refresh that dataset from the
`Taratsa/pustaka-video` crawler when its source archive changes, then rebuild
the Astro image. No additional nginx route or service is required.

## Quick Start


### Document OCR

The Flask backend exposes `/read/<book-id>/ocr/<format>` (`pdf` or `epub`). Both
routes use the same viewer permissions
as the existing readers. PDFs (text-based, mixed and fully scanned) are sent to
a TurboOCR server over its streaming endpoint (`POST /ocr/stream?mode=auto&as_blocks=1&tables=1&autorotate=1`):
pages with a trusted embedded text layer use that text, and every other page (scans,
image-only pages) is rendered and OCR'd on the server's GPU. On a born-digital book
this is about 6x faster than OCR-ing every page and had fewer word errors in a
comparison on one book (`mode=ocr` garbled 16 words the text layer had right).
Layout blocks are rendered in reading order; running headers, page numbers and pull
quotes are dropped and footnotes are grouped at section breaks (`cps/ocr_layout.py`).
EPUB XHTML spine content is extracted directly.
No OCR models or native libraries are installed in the backend image.

Configure the server in `.env`:

```dotenv
TURBOOCR_URL=http://100.73.167.16:8020
TURBOOCR_TIMEOUT_SECONDS=900
TURBOOCR_IDLE_SECONDS=120
OCR_CACHE_DIR=/config/ocr-cache/results
```

The stream endpoint is used rather than `/ocr/pdf` because the server closes any
connection silent for 120 s (`IDLE_CONNECTION_TIMEOUT_S`); a large book (e.g. a
91 MB / 297-page scan) takes 2.5-5 minutes to finish and would otherwise return
504. The server's request-body cap (`max_body_mb`, read it from `GET /capabilities`)
was 100 MB when first tested and 512 MB later, so it is operator-configurable.
`autorotate=1` is on because scanned books are often scanned sideways: without
it the layout model reads sideways pages as vertical strips and the reading
order is wrong. Only one OCR job runs at a time per backend process. The backend
stores extracted text under `/config/ocr-cache/results`, keyed by book, format,
file size, and modification time; an incomplete or failed OCR run is never cached.

**On-demand queue.** A page load never runs a PDF extraction (it takes minutes and
would hit the proxy timeout): `GET /api/read/<id>/ocr/<format>` returns the cached
document, or `202` with the job state when the PDF has not been processed.
The reader page then offers a "Mulai proses OCR" button, which sends
`POST /api/read/<id>/ocr/<format>`; that queues the job on a dedicated single-thread
queue (`cps/tasks/ocr_queue.py`, separate from the shared mail/convert worker) and
returns at once. The page polls `/api/read/<id>/ocr/status/<format>` for
page-by-page progress and reloads when the result is cached. Only the explicit
POST queues work, so crawlers following links cannot start GPU jobs. At most 5
jobs may be pending (more get `429`), the POST is rate limited to 10/minute per
IP, and a failed job can be retried straight away. The queue lives in memory: a
backend restart drops queued jobs (users press the button again; finished
results are on disk). Admins can still pre-process the catalog with the
`/ocr/scan` task or `OCR_SCAN_CRON`. nginx must route `/api/read/*` to the Rust backend.

**Reader text size.** The OCR reader has an A− / 100% / A+ control in its toolbar
(85%, 100%, 115%, 130%, 150%, 175%). The choice is stored per browser in
`localStorage` (`ocr-font-scale`) and applied before first paint, so it persists
across books without flashing the default size. It scales body text, headings and
tables together; clicking the percentage resets to 100%.

```bash
# 1. Configure environment
cp .env.example .env
vim .env

# 2. Refresh database-backed frontend snapshots
./build-frontend.sh

# 3. Build and start both application images
docker compose build
docker compose up -d
```

## nginx Setup

The production nginx configuration (`/home/wibi/apps/nginx/conf/pustaka/`) proxies
`pustaka.taratsa.id` to `pustaka-astro:4321` for canonical Astro pages and routes
backend paths (downloads, OPDS, APIs, numeric redirects) to
`calibre-web-automated:8084` (the stable TCP gateway in front of the Rust backend).

Each Astro replica has a 3 GiB memory limit. At most six OCR reader pages and eight search pages render concurrently per replica. Excess requests receive a non-cacheable 503 with `Retry-After: 2`; clients can retry without losing the URL.
## Refresh Frontend Metadata

After adding or removing books or changing metadata, refresh the read-only
frontend data snapshot before rebuilding the image:

```bash
./build-frontend.sh
docker compose build astro-frontend
docker compose up -d astro-frontend
```

The seed step reads the mounted Calibre and app databases and updates
`frontend/src/data`. The generated static `frontend/dist` output is not served
by the SSR deployment. This rebuild is on-demand; there is no live database
watcher.

## Rolling Backend Deployment

`calibre-web-automated` is a stable TCP gateway (`taratsa_backend gateway`) shared by nginx and Astro. The Rust backend
runs as the `calibre-web-backend` Compose service. `scripts/deploy-backend.sh` builds the image, pins the gateway to
the old replica, scales the service to two replicas, waits for the new one to be healthy, switches new connections at
the gateway, then sends SIGTERM to the old replica so its HTTP requests drain (up to 300 s) before it is removed.
Existing uploads and downloads continue on the replica where they opened. Background queue jobs on the old replica are
interrupted at exit, the same as after a normal restart. The first rollout from the old single-container layout needs
one `docker compose up -d --build`; after that use the rolling script.

## Manual Commands

```bash
# Refresh frontend snapshots, build both images, and deploy (one-time/fresh install; stops services)
./build-frontend.sh
docker compose build
docker compose up -d

# Rolling zero-downtime backend deploy (builds, scales, switches gateway, drains old replica)
./scripts/deploy-backend.sh

# One-time migration from a single backend container to the gateway topology:
# docker compose up -d --build

# Watch logs
docker compose logs -f calibre-web-automated calibre-web-backend astro-frontend

# Backend commands (the backend container has no fixed name)
docker compose exec calibre-web-backend /usr/local/bin/taratsa_backend ocr-scan 1234

# Stop
docker compose down
```

## Environment Variables

| Variable | Default | Description |
|----------|---------|-------------|
| `HARDCOVER_TOKEN` | - | Hardcover API token |
| `WEBHOOK_TOKEN` | - | Reserved for external integrations |
| `OAUTHLIB_RELAX_TOKEN_SCOPE` | - | Set in compose; relaxes Google OAuth scope check |
| `PUID`/`PGID` | 1000 | User/group for the abc user inside the container |
| `TZ` | UTC | Container timezone |

## File Structure

```
calibre-web/
├── docker-compose.yml
├── Dockerfile
├── frontend/
│   ├── Dockerfile
│   ├── src/
│   └── scripts/seed.ts
├── rust/
└── library/
```

## Book folders on a second volume (mergerfs)

`metadata.db` stays in `library/`; only the book folders move to a pool (`docker/mergerfs-pool.fstab.example`).

1. Mount the pool, then create the sentinel on the added disk: `touch /mnt/data/books/.books-pool`.
2. `.env`: `BOOKS_DIR=/mnt/data/pool`, `BOOKS_SENTINEL=.books-pool`.
3. After the folders are in the pool, set "separate book files" to `/calibre-books` in `/admin/dbconfig`.

- `library/` is pooled through the bind mount `/mnt/data/primary`: the pool must not name a branch under a directory the
  container user cannot traverse, or that user sees only the added disk (root still sees both).
- Restarting the pool breaks every running container's view of it: afterwards `docker compose restart`.
- Containers refuse to start, and `build-frontend.sh` / `backup.sh` refuse to run, when the sentinel is missing.
- A read that coincides with a file being replaced can fail once (`ESTALE`).

