# Calibre-Web Fork Notes

## Repository Info
- Fork of upstream (janeczku/calibre-web); branch `taratsa`.
- The Python app is gone: there is no `cps/` directory and the runtime image contains no Flask/Python. The backend is
  `rust/backend` (axum); routes, design and environment variables are in `rust/backend/README.md`.

## Deployment Pipeline

### Docker stack (`docker-compose.yml`)
- `calibre-web-automated` — Rust backend on `:8084` (image from `Dockerfile`: `rust:1.100.1-bookworm` builder, then
  `debian:trixie-slim`; Python exists only in the model-export stage that bakes the ONNX tone/emotion/NER models).
  The host toolchain is pinned to the same **1.100.1** by `rust-toolchain.toml` (the point release that fixes the
  1.100.0 `Iterator` impl-inference regression, rust-lang/rust#166229).
- `astro-frontend` — Astro SSR (`frontend/`), the public site; Caddy proxies to it.
- `luxir` — full-text index (nightly binary, `docker/luxir/Dockerfile`); data listener `:9400` and admin listener
  `:9402`, no published port, internal `search_net` only.
- Every `reverse_proxy pustaka-astro:4321` in the Caddyfile has `lb_try_duration 10s` / `lb_try_interval 250ms`
  (applied 2026-12-21; backup `/home/devuser/backups/Caddyfile.pre-astro-retry.2026-12-21`, patch
  `Caddyfile.astro-retry.patch`). `rebuildd` recreates `pustaka-astro` after every reseed, and before this a
  recreate meant a 502 for ~13 s (10 s of `docker stop` on a PID 1 that ignored SIGTERM, then ~3 s of start); the
  service now has `init: true` (stop 0.6 s) and Caddy waits for the new container. Measured: 509 requests from six
  looping clients through a forced recreate, 509 x 200, 0 x 502, slowest 4-6 s. Do not remove `init: true`: without it
  the stop takes 10.5 s (exit 137), longer than a visitor's patience even with the retry.
- Caddy runs on the host (`/home/wibi/apps/caddy/Caddyfile`), not in compose. Names like `@flask` in that file are
  historical: they route to `calibre-web-automated:8084`, which is the Rust process.
- `scripts/rebuildd.sh` (host, no systemd) reseeds `frontend/src/data` from the live DBs, rebuilds the Astro image
  and recreates `pustaka-astro` after 90 s of library quiet (see "Frontend reseed automation").

```bash
docker compose build                 # backend + Astro images
docker compose up -d
docker compose logs -f
./build-frontend.sh                  # seed + Astro image + recreate (rebuildd runs this)
```

- **Health check**: compose curls `/healthz/live` (30 s interval, 25 s timeout). The Rust answer is cheap; a slow
  health answer means host IO or a slow SQLite/search-engine dependency, not a gevent loop. Nothing restarts a container
  on `unhealthy` here, so it is a status signal.
- **Language codes stay Calibre's** (`rust/backend/src/language_names.tsv`): the library stores ISO 639-2 terminologic
  codes (`nld deu fra msa zho ces ...`); Calibre's `canonicalize_lang()` accepts exactly those and returns None for
  the bibliographic aliases (`dut ger fre may chi cze ...`). Decision (2026-11-24): the upload path does NOT translate
  aliases, so an upload whose metadata says `dut` is refused as an invalid language. The `hermes` bulk import is the
  source: fix it to send `nld`/`deu`/`fra`/`msa`, or set the language in Calibre afterwards.

### Frontend data and builds
- **All seed output is bind-mounted, not baked** (2026-12-16): `docker-compose.yml` mounts `./frontend/src/data` read-only
  at `/app/src/data` in `pustaka-astro`, and `frontend/.dockerignore` excludes `src/data/*.json`, `books/`, `clippings/`
  and `video-transcripts/` from the build context. The image holds code only (`src/data/*.ts` are bundled code and stay).
  Measured before/after on this host for a data-only change, same load (~25-30, I/O pressure 50-85%): the old Dockerfile
  took **551 s and 632 s** (`COPY . .` 70-156 s, `bun run build` 110-126 s, runtime `COPY src/data` 111-200 s); the new
  one **120 s** (20 s + 31 s) and a repeat is a **0.4 s** cache hit, because no data file is in the build context. A
  reseed is therefore seed + container restart. The one build-time data import (`clippings.json`) is now `readDataJson`.
  `/tmp`-style checks that served the new image against the live mount gave 13 identical pages out of 13 (CSS hashes
  masked) plus a clipping and a video page. `bun run build` still runs when frontend CODE changes. A fresh clone must run
  the seed before `docker compose up`: `./build-frontend.sh` or `bun run seed` (in `frontend/`; the seed uses `bun:sqlite`
  and needs Bun >= 1.3). The mount means a data change is visible to a running container at once for files read per
  request (`books/<id>.json`, `clippings/`, `video-transcripts/`), but the memoised snapshots (`readDataJson`) only after
  a restart, so `build-frontend.sh` still recreates the container. The seed writes by temporary file + rename and leaves
  byte-identical files alone (a second seed with no change moved 3 files in 6 s; the first moved 35 in 33 s).
- The Astro build and SSR runtime are Bun, not Node: `frontend/Dockerfile` is pinned to `oven/bun:1.5.0-slim` (the host
  Bun is 1.5.0 too; raise both together) and runs `bun run build`. **The server is compiled ahead of time** (2026-12-20,
  Bun 1.5 `bun compile`, documented by Bun as experimental): the `aot` stage runs `bun compile ./dist/server/entry.mjs
  --asset dist/client --outfile /app/server-aot` and the runtime stage holds only that executable (no `node_modules`,
  no `dist`); the Bun image stays the base because the compose healthcheck is `bun -e`. Measured against the previous
  interpreted image, same 1,400-request mix (book, search, OCR text, OG, entity pages; 8 workers; two runs each): CPU
  14 s against 17-28 s, peak RSS 515 MB against 711-744 MB, p99 187-203 ms against 226-249 ms; the image went from 669 to
  413 MB and the build takes ~22 s. 36 routes compared with production (HTML, feeds, sitemaps, `.torrent`, pdf.js, three
  OG PNGs through `@napi-rs/image`) were byte-identical, headers included; live container RSS 287 MB after a restart
  (877 MB before, after hours of traffic, so not a like-for-like figure). A type error or an unresolvable import now
  fails the image build. The build warns about the `@napi-rs/image` native loader and non-constant `require()`s; they
  work, but a code path nobody requested could throw at run time, so check `docker logs pustaka-astro` after a deploy.
  Roll back with the previous tag (`pustaka-astro:pre-aot-20261220` is the interpreted image) or a runtime stage that
  copies `dist` plus a production `node_modules` and starts `bun ./dist/server/entry.mjs`. Node is only needed on the
  host for npm lockfile maintenance.
- **Type check: `bun run check`** (`astro check`, in `frontend/`; exit 1 on any error, so it is usable in CI). It
  type-checks `.astro` files, which `tsc` and Oxlint do not, and runs `astro sync` first. `astro check` refuses
  TypeScript 7 ("does not currently support TypeScript 7.0") and `@astrojs/check` 0.9.12 accepts only `^5 || ^6`, so
  `typescript` is pinned to `^6.0.3`; raise it only when `@astrojs/check` supports it (the TypeScript 7.1 route is
  `@astrojs/ts-content-mapper` + `tsc --runExternalCode`, which runs code from `node_modules` and was not adopted).
  `tsconfig.json` sets `types: ["bun", "bun-types/test-globals"]` because the scripts use `Bun.*` and the `*.test.ts`
  files use the global `describe`/`test`/`expect`; without it 270 of the 297 errors found on 2026-12-18 were those
  names (36 for `Bun`, 234 for the test globals). State at 2026-12-18: 0 errors, 0 warnings, 12 hints (unused
  imports/variables, not fixed). It found a real
  bug: `utils/recent-books.ts` called `plainText` without importing it, inside a `try/catch` that returns `''`, so
  `/feed.atom` and `/rss.xml` had no `<summary>` at all. Run `check` after changing `.astro` files or `BookSummary`.
- Images: `@astrojs/image-napi` 0.1.0 is the `astro:assets` service (`astro.config.ts` `image.service`), and
  `src/utils/og-image.ts` renders satori SVG → PNG and WebP cover → PNG with the same engine, `@napi-rs/image`
  1.16.1, directly (sharp is no longer imported; Astro still installs it as an optional dependency, so the package
  stays in `node_modules`). Measured 2026-12-11: SVG → PNG 41.6 vs 124.4 ms, 1.98/255 RMSE (antialiasing), WebP → PNG
  pixel-identical; the page's OG images came out byte-for-byte valid 1200×630 PNGs.
- No `<Image>`/`getImage` is used: book covers are dynamic `/cover_thumb/<id>` URLs that Rust already serves as
  cached WebP thumbnails (sm/md/lg, placeholders) behind the CDN, video thumbnails are remote, and the logo sits in
  `public/` (astro:assets does not process public files). `<Image>` would fetch/transform per SSR request and bypass
  that cache, so the configured service only affects future `astro:assets` usage.
- Rendered OG PNGs are cached in the Astro process (`renderBookOgImageCached`), LRU-bounded by `OG_CACHE_MB`
  (default 64, `0` disables). The key is a SHA-1 over id, title, author names, the first three tags and `cover_url`
  (which carries the cover version), so a metadata or cover change is a new key; the cache dies with the process,
  which the reseed recreates, so it cannot outlive the snapshot. PNGs are encoded with `FilterType.Adaptive`
  (lossless): a book card is 229,532 B instead of 359,150 B for ~60 ms once. In the image 2026-12-11: first book
  card 134 ms, repeats 18–21 ms with identical bytes; home card 45 ms -> 5 ms. Cloudflare Polish still recompresses
  at the edge (`cf-polished: ok, orig_size=…`).
- **Cover-less OG cards** (2026-12-18, `cardOgTemplate`/`renderCardOgImageCached` in `utils/og-image.ts`, shared LRU with
  the book cards; responses in `utils/og-response.ts`): `/og/home.png`, `/og/entitas.png`, `/og/entitas/<kind>.png` and
  `/og/entitas/<kind>/<slug>.png` render a title, subtitle, count line and path (no "PT" placeholder where a cover would
  be; the home card used to be a book card). `BaseLayout` takes `ogImage`/`ogImageAlt`; `/entitas/`, each kind page and
  each name page set their own, the home page keeps `/og/home.png`. An unknown kind or name answers 404. Checked on a
  scratch build: every card is a 1200x630 PNG with stable bytes across requests, the book card is byte-identical to the
  running image. NOT checked visually (no vision model was available), so look at a long organisation name before
  relying on the layout.
- **JSON snapshots are read at run time, not imported** (2026-12-13, `frontend/src/data/load.ts`, `readDataJson(name, keep)`).
  A `import x from '~/data/*.json'` is bundled into one JavaScript module (`books.json` alone made a 37 MB chunk) and
  the engine keeps that module's source and parse state resident beside the parsed objects. Measured on the built
  bundle: the first request took RSS 72 -> 728 MB, and importing the chunk alone cost +387 MB where `JSON.parse` of the
  same files is ~100 MB of heap. Every consumer now calls `readDataJson`, which memoises per name; pass `keep: false`
  for a file only needed to build something smaller (`ocr-ready` and `file-urls` for the sitemap, `wordpress-videos`,
  `entity-pages` for the two name lookups) so the parsed copy can be collected. NEVER add a new `.json` import for a
  snapshot in `src/data`. The sitemap caches finished XML strings (`getCachedSitemapXml`, ~12 MB) instead of entry
  objects. Same request sequence before/after: first `/` 728 -> 334 MB, peak 1230 -> 894 MB; 25 routes were
  byte-identical to the running image (the video sitemap only matches with `TZ=UTC`, as in the container). Still large:
  the MiniSearch index and the first sitemap build (~100-150 MB while building).
- **`books.json` carries only what the pages read from the index** (2026-12-18): `slugBase`, `url` and `author_sort`
  are no longer written (no page, util or script read them; `bookPath()` rebuilds the path from `slug`, and
  `seed.ts` still computes `slugBase` for the slug map). 29.1 -> 22.7 MB on disk; parsed in a fresh Bun 1.3.14
  process, JS heap 66.1 -> 54.4 MB and RSS 170 -> 137 MB (median of 3, parse only, so it excludes the MiniSearch
  index and the per-author/category maps). Per-book `books/<id>.json` files never carried them. Fields that look
  droppable but are read: `timestamp` (six listing sorts, search, stats, feeds), `last_modified` (OG ETag, feeds,
  sitemap), `identifiers` (book page ISBN and JSON-LD), `publishers` (the publisher grouping in `data/index.ts`).
  `cover_og_url` and `has_cover` are read only by the image sitemap and could be derived from `id` and `cover_url`.
  Dropping those five as well measured 41.1 MB heap / 103 MB RSS, but needs those readers changed first.

### Video Transcripts (`/video/<id>/`)
- The video page renders a collapsible "Subtitel" section from
  `frontend/src/data/video-transcripts/<id>.json` (`{lang, lines: [[sec, text]]}`);
  absent/empty file means no section. Loader: `frontend/src/data/video-transcripts.ts`
- Generate with `bun run enrich:video-transcripts` (needs `yt-dlp`; YouTube
  blocks datacenter IPs, so run from an unblocked IP or pass `--cookies cookies.txt`).
  Resumable; no-caption videos get `lines: []` (`--retry-empty` to retry)
- Transcripts are read at SSR time from `src/data/video-transcripts` through the bind mount, so new files are served
  at once (no image rebuild); the video search index still needs the admin button.
- **Fetch from the browser when yt-dlp is blocked** (2026-11-26): on this server every yt-dlp/Innertube client gets
  "Sign in to confirm you're not a bot", and a raw `get_transcript` call fails with `FAILED_PRECONDITION`, but a real
  Chromium tab (eval `browser`) loads the watch page and its "Show transcript" panel works. The 53 `mei-1998` YouTube
  videos were filled that way: open `watch?v=<id>`, expand the description, click "Show transcript" (a real click, then a
  JS click if no segments appear), read `transcript-segment-view-model` (`.ytwTranscriptSegmentViewModelTimestamp` and
  `[role="text"]`), group into ~280-character paragraphs like `parseJson3()`. The panel names no language, so `lang` was
  guessed from stopwords and then checked by hand: one Thai track was mis-tagged `en`, and `w9cG81ZXqXw` is
  garbled Portuguese ASR of Indonesian audio, so it was stored as `lines: []`. 38 of 53 have text (29 `id`, 8 `en`,
  1 `th`); 15 have none (14 with no panel, mostly the AP Archive clips, plus that one). Tracks are often auto-generated, so the page says so
- Internet Archive videos (`type: "archive"`) have no transcript (no caption files; `getTranscript` is YouTube-only)
- **Channel subtitle coverage** (2026-11-27): all 1,151 `jakartanicus` videos were checked in Chromium with the same
  transcript-panel extraction above. 829 have usable text (796 `id`, 33 `en`); 322 have no usable captions
  (no panel or rejected music / garbled ASR). The checked-in files total 31 MB; long live streams can exceed 300 KB
  each. The crawler paused/restarted after 30-minute browser rounds and saved each video separately, so new videos can
  be retried by the normal `bun run enrich:video-transcripts` script from an unblocked IP if captions are added later

### Video Catalogue (`/video/`, `/video/<id>/`)
- Three sources in one list (`frontend/src/data/videos.ts`): the WordPress crawl
  (`bun run crawl:videos`, upstream `Taratsa/pustaka-video`) and the videos of the
  Arsip Mei 1998 catalogue (`bun run import:videos-mei98`,
  `scripts/import-mei98-videos.ts`). Collection entries carry `collection: "mei-1998"`
  and `postId: 0`; only their selection (video ID, title, date) comes from Logos
  (`k` "Video" for clips, "Audio/video" for footage uploaded to an archive), and the
  rest from the source itself: YouTube oEmbed for `v.yt` (`type: "youtube"`),
  `archive.org/metadata/<id>` for `v.ia` (`type: "archive"`, thumbnail
  `archive.org/services/img/<id>`, channel = item creator). An Internet Archive item
  that is not a public movie (e.g. the audio-only `pyk6qfgqs…`) is skipped with a
  warning. `crawl:videos` keeps entries from other collections, so a re-crawl does not
  drop them; `import:videos-mei98` is idempotent and skips videos already present
- Films of the MasasilaM catalogue (https://masasilam.com/film) come through
  `bun run import:films-masasilam` (`scripts/import-masasilam-films.ts`, 2026-12-04):
  42 films as `collection: "masasilam-film"`, `postId: 0`. The video played is the FIRST
  non-trailer entry of `GET /api/films/<slug>`'s `videoSources` (that API redacts YouTube
  URLs), so the ID comes from that entry's `thumbnailUrl` (`img.youtube.com/vi/<id>`,
  `archive.org/services/img/<id>`) or `directUrl` (`/items/<id>/`), and otherwise from the
  anonymous watch handshake (`POST /api/films/<slug>/watch/authorize` → `msl_wsid` cookie
  and `watchJti`, then `GET .../watch/config` with `X-Watch-Jti`). That gate allows about
  three calls per ten seconds and answers 429 past that, so `GATE_GAP_MS` (4 s) paces it and
  a run takes ~3 min. Channel and thumbnail come from YouTube oEmbed or archive metadata,
  the description is the catalogue's synopsis, and `date` is the release YEAR
  (`tahunRilis`, e.g. "1955"): the detail page prints the year alone and `videoUploadDate`
  yields January 1. `catalogueUrl`/`rightsNote` (the catalogue's `catatan`) render as
  "Katalog film" and "Catatan hak cipta", and related videos come from the same collection.
  A video oEmbed no longer answers (removed/private, e.g. `dbFHIKlgevA`) is skipped with a
  warning, and a film already present from another collection keeps that entry.
- Whole channels come through `bun run import:channel -- --channel @jakartanicus
  --collection jakartanicus` (`scripts/import-channel-videos.ts`, 2026-11-26): `yt-dlp --flat-playlist`
  on the Videos and Live tabs (that listing is NOT bot-checked here), then each new video's watch page for
  the publish date (`videoDescriptionHeaderRenderer.publishDate`) and description
  (`expandableVideoDescriptionBodyRenderer.attributedDescription` when YouTube sends it). It is resumable:
  it saves every 25 videos, skips ids already present and retries the rest on a rerun (1,132 videos in 43 min
  at `--delay-ms 1500`, 13 reran clean). 1,151 `jakartanicus` entries (2014-2026), channel name
  "Jakartanicus"; the listing carries no dates, so `--extractor-args youtubetab:approximate_date` (all
  "today") is not usable. Descriptions come back empty for these pages, so their detail pages say the
  description is unavailable
- Detail pages embed `youtube-nocookie.com` or `archive.org/embed/<id>`; a YouTube video
  the owner does not allow to be embedded (`embeddable: false`, e.g. `CPpVu28RIxg`)
  renders a thumbnail link to YouTube instead. YouTube descriptions need
  `bun run enrich:video-descriptions -- --collection mei-1998 --concurrency 1
  --delay-ms 2500`: watch pages answer 429 after a burst, and `yt-dlp` asks for a
  "not a bot" sign-in on datacenter IPs (Archive descriptions come with the import)

## Download Tracking

### Anonymous Downloads
- Rust counts every anonymous download as user 0 (`download.rs`, the same upsert as the old `ub.update_download`, on
  a connection with `PRAGMA foreign_keys=ON`). User 0 is the `__anonymous__` sentinel row created idempotently at
  app.db init (`appdb_init.rs`).
- Counter policy (2026-10-18): bot/crawler downloads COUNT (no UA filtering), historical counts stay as-is, no
  scheduled reseed of `popular.json`, and incomplete/aborted transfers COUNT (the increment runs when the response
  is built, before streaming finishes).
- FK policy: foreign keys are enforced ONLY on the download counter connection, which is why the sentinel row must
  exist. App-wide enforcement stays OFF: `audit_log` and other children keep referencing deleted users.
- Hot Books is `/hot` and `/opds/hot`. The legacy `/downloadlist` page is retired (`retired_legacy.rs` answers 404).


### Hot Books ("Most Downloaded")
- **Endpoint**: `/hot` (web) and `/opds/hot` (OPDS)
- Query: Groups downloads by book_id, orders by count
- Shows books that have been downloaded at least once

## OPDS Feed

### Endpoints
| Endpoint | Description |
|----------|-------------|
| `/opds` | Root navigation feed |
| `/opds/new` | Recently added books |
| `/opds/books` | Alphabetical books |
| `/opds/author` | Authors index |
| `/opds/publisher` | Publishers index |
| `/opds/category` | Categories/Tags index |
| `/opds/series` | Series index |
| `/opds/hot` | Most downloaded books |
| `/opds/rated` | Best rated books |
| `/opds/search/{query}` | Search |
| `/opds/download/{book_id}/{format}` | Download book |
| `/opds/cover/{book_id}` | Get cover image |
| `/opds/osd` | OpenSearch description |
| `/opds/stats` | Database statistics |

### OPDS Conformance
- Uses Atom feed format with OPDS profile
- Supports pagination (next/previous links)
- Supports OpenSearch
- Conforms to OPDS 1.2 specification
- OPDS 2.0 (`application/opds+json`) is served by Rust through content negotiation on the same URLs (see "OPDS in Rust")

### OPDS in Rust
- `rust/backend/src/opds.rs` serves the anonymous guest's feeds: `/opds`, `/opds/`, `/opds/osd`, `/opds/new`, `/opds/rated`, `/opds/stats`,
  `/opds/books[?offset]`, `/opds/books/letter/<x>`, `/opds/author[?offset]`, `/opds/author/letter/<x>`,
  `/opds/author/<id>`, `/opds/publisher`, `/opds/publisher/<id>`, `/opds/category[+letter]`, `/opds/category/<id>`,
  `/opds/series[+letter]`, `/opds/series/<id>`, `/opds/formats`, `/opds/formats/<fmt>`, `/opds/ratings[/<id>]`, `/opds/language[/<id>]` and `/opds/search…`; `/opds/stats`
  returns read-only JSON counts from `books`, `authors`, `tags` and `series`. The four `/opds/cover…` aliases go
  through `cover.rs` (Flask's `get_book_cover(book_id)`: always the original JPEG, no `Accept` negotiation). Everything
  else under `/opds/` is answered 404 after the 2FA refusal (`opds_guard.rs`); there is no Flask path.
- **Byte parity, not just equivalence**: the Atom output copies the templates' Jinja white space (block tags at column 0,
  `trim_blocks` off), MarkupSafe escaping and werkzeug path quoting; gettext strings come from the app's own catalogs
  (`messages.mo`, read by a small MO parser, `en`/`id` only; any other locale is negotiated to `en`). Compared
  against live Flask on 50 URLs (root, osd, new + offsets, letters incl. `%22`/`%23`, author/publisher/category/series/
  formats indexes and datasets, covers, proxied feeds), 0 body or status differences, with and without
  `Accept-Language: id-…`. On the search feed: same bytes on 16 queries (multi-word, wildcards, `+`, quotes, empty).
- **The guest gate (`opds::gate`) refuses: a cookie, `Authorization`, reverse-proxy login, anonymous browsing off, Google
  Drive, a restricted column, **any custom column** (Flask prints it in every entry), a guest with archived books, a
  locale outside `en`/`id`, and the feeds not ported (`hot` deletes download rows, `discover` is random,
  `shelfindex` is per-user; `readbooks`/`unreadbooks` are retired to a Rust 404, see below). `/opds/stats` is the public JSON count
  endpoint; it reads `books`, `authors`, `tags` and `series` read-only. A failed query or an odd offset
  (`?offset=abc` answers 500, like Flask). `/opds/rated` is the deterministic public exception and filters
  `ratings.rating > 9` with the same guest visibility query.
- **Search** ports `search_query` + `get_search_results`: LIKE over title, every author word, tags, series, publishers,
  ordered by `books.sort`, with `limit+1` total estimate. It narrows the scan with the trigram index (`books_fts` in `app.db`),
  which `fts_index::ensure_fresh` (port of `_rebuild_fts_index`, same schema, row SQL and `COUNT(*)|MAX(last_modified)`
  fingerprint, `metadata.db` attached read-only) rebuilds in Rust when the fingerprint is stale (~1.8 s for 24.6k books on
  a copy; a fresh check ~9 ms). Only an index that cannot be built or read falls back to the plain LIKE scan. A Rust `lower()` (Unicode, like
  `create_functions`' `lcase`) is registered on the metadata connection. Warm: ~15 ms vs Flask ~220 ms.
- **Analytics (2026-12-22)**: every rendered OPDS feed (Atom or OPDS 2.0) sends one Umami `opds-feed` event through
  `src/analytics.rs`: properties `feed` (`Feed::kind()`), `format` (`atom`/`opds2`), `entries`, country and UA. The
  Umami URL is `/opds` or `/opds/<kind>`, never `/opds/search/<term>`, so search terms stay out of analytics. OPDS
  downloads already go through `download::track` and send `file-download`. `DNT: 1` skips and `UMAMI_URL=off` disables.
  Test: `tests/opds.rs::opds_feeds_send_umami_events_without_search_terms` (Atom/OPDS2, no search term in the body).
- **OPDS 2.0** answers the same URLs when `Accept` ranks `application/opds+json` above `application/atom+xml` (a bare
  `*/*` stays Atom): `navigation` for index/letter/entity feeds, `publications` for book and search feeds, Readium
  metadata (`@type` Book, `identifier` urn:uuid, `author`, `language` as BCP47 via the 11-code Calibre map,
  `modified`/`published` in RFC3339, `subject`, `belongsTo.series`, `description`), `images` and an acquisition link
  with `http://opds-spec.org/acquisition/open-access` (the spec's short `download` relation is absent from the published
  schema's enum). Pagination is `numberOfItems`/`itemsPerPage`/`currentPage` plus first/previous/next/last links. Every
  Rust JSON feed validated with ajv against `specs.opds.io/schema/feed.schema.json` (and the Readium graph it
  references). An empty result has no publication to list, so the feed offers the templated search link as `navigation`
  (the schema requires one non-empty collection). `/opds/osd` has no 2.0 form and stays Atom.
- Capability limits: `/opds/hot` and `/opds/discover` are not served (404). `/opds/language[/<id>]` and
  `/opds/ratings[/<id>]` exist only when the guest's sidebar has the matching bit (404 otherwise); labels are
  `{} Stars` over a ten-place Decimal (`4.0000000000 Stars`, `0E-10 Stars`) and ISO language names for `en`/`id`
  (`Unknown` for a code outside it). OPDS 2.0 is Rust-only output; Flask never produced it, so there is no parity
  baseline. `/opds` is Rust's only; the Caddyfile comment saying feeds stay Flask's is stale.
- **Letter feeds and link encoding (2026-12-12)**: the `self`/`next`/`previous`/`first` links print the decoded path as
  Flask's `request.full_path` does, EXCEPT `%`, `#` and `?`, which are written as `%25`, `%23` and `%3F`: the `%`
  letter feed printed `/opds/category/letter/%?offset=30`, which Cloudflare answers 400, so a client could not reach
  page 2 (7 categories start with `%`). The feed `<id>` still hashes the DECODED path, so ids do not change. The
  letter filter treats `%` and `_` as characters (`LIKE ... ESCAPE '\'`, `letter_pattern`): before, `/opds/category/letter/_`
  and the `%` feed listed every category (5,297) and `/opds/books/letter/_` returned malformed XML. Tests:
  `a_percent_letter_feed_links_to_pages_a_client_can_follow`, `link_paths_escape_only_what_breaks_a_link_and_round_trip`.
  LIVE 2026-12-12 (image `calibre-web:local`; rollback `calibre-web:pre-opds-ocr-20261212`): `/opds/category/letter/%25`
  lists its 7 categories with `%25` links, `_` lists 7, `A` 358 (12 pages), and the `author` `_` feed lists 3.
  Still open, not from this change: 41 book titles hold a NUL byte, which XML 1.0 forbids, so `/opds/books/letter/00?offset=270`
  is not well-formed (the OAI and RSS writers strip such characters; the OPDS Atom writer copies Flask's bytes).

### OAI-PMH (`/oai`)
- Rust serves `GET|POST /oai` (and `/oai/`) from `src/oai.rs` with the mandatory `oai_dc` format: Identify,
  ListMetadataFormats, ListSets (`noSetHierarchy`), GetRecord, ListIdentifiers and ListRecords. `deletedRecord=no`
  (Calibre is the source of truth; a deleted book stops being listed and there are no tombstones), second granularity,
  identifiers `oai:pustaka.taratsa.id:<id>`, 100 records per response and stateless resumption tokens
  (`v1.<offset>.<from>.<until>`).
- Records are the books the anonymous guest may see (guest language/tag filters). A configured restricted column answers
  503 because that visibility rule is not modelled. `dc:*` comes from Calibre: title, author names, tags, plain-text
  comment, publisher, a reliable publication date (the 31-day import-date placeholder is dropped), `Text`, the format
  MIME types, the canonical `/book/<id>/` URL, ISBN/ISSN/DOI, languages and series + index.
- `OAI_BASE_URL` overrides the advertised base URL (otherwise `X-Forwarded-Proto` + `Host`); `OAI_ADMIN_EMAIL` defaults
  to `redaksi@taratsa.id`. Responses are `text/xml; charset=utf-8`, `private, no-store`; XML-illegal control characters
  are removed. Caddy must route `/oai /oai/*` to `calibre-web-automated:8084` before the Astro catch-all. Tests:
  `tests/oai.rs`.

## Search

Two live search systems (plus the legacy advanced-search form):

### Frontend `/search` (Astro SSR - the site's search)
- `frontend/src/pages/search.astro` calls `searchCatalog(request)` in `frontend/src/utils/search.ts`, which returns
  every match sorted; the page shows 48 per page (`?page=N`). The index is built once per SSR process over
  `frontend/src/data/books.json` with boosts title 4 / authors 3 / tags 2 / series 2 / publisher 1, `prefix: true`,
  `fuzzy: 0.2`, `combineWith: 'AND'`
- Multi-term queries are AND (all terms must match); typo tolerance and prefix matching come from the fuzzy/prefix
  options - no substring-splitting heuristic (removed with the old linear-scan scoring)
- **Advanced search** (same page, same index; a `<details>` panel under the main box, opened by `?advanced=1` or when
  any field is set; plain GET form, no client JS):
  - Main box syntax: `"exact phrase"` (whole words in order inside ONE field: title, author, a tag, series or
    publisher), `-word` (removes books matching that word, prefix match), `-"phrase"`. An unclosed quote or a lone `-`
    is read as plain words, never an error
  - Field boxes `title`, `author`, `publisher`, `series`, `tag`: restricted to that field and EXACT-PREFIX (fuzzy 0),
    unlike the main box, so "aidit" does not return "Audit" or "Adit". Boxes combine with AND
  - Filters `lang` (ISO 639-2 as stored: `ind`, `eng`, `msa`), `format` (`pdf`, `epub`), `from`/`to` publication year;
    `sort` = `relevance` | `newest` | `title` | `year`. Language/format choices and their counts are read from the
    catalog (`searchFacets()`), not hard-coded
  - Only ~1,500 of ~8,300 books have a publication year we trust (`reliablePubdate()` drops Calibre's import-date
    placeholder), so a year filter excludes every undated book; the status line says so. Do not "fix" it by using
    the raw `pubdate`
  - Active criteria show as removable chips (each links to the same search without it). Search result pages are
    `noindex,follow`; old `/search?q=` links 301 to `/search/?q=` and keep the query
- Results reuse `BookGrid`/`BookCard`, so a search hit looks like every other listing and a coverless book gets its
  generated cover
- Results are plain SSR HTML (no client JS); identical queries are CDN-cached (`s-maxage=300`,
  `frontend/src/middleware.ts`)
- The dead client-side typeahead (`frontend/src/utils/liveSearch.ts`) was removed; do not reintroduce a second index
- `?query=` (Calibre-Web's parameter, still sent by old links and bots) 301s to `?q=` inside `search.astro`, keeping every
  other parameter. On the legacy host `old-pustaka.taratsa.id` the production Caddyfile redirects `/search` and
  `/search/stored` (with or without a query string) to `https://pustaka.taratsa.id/search/`; before that, Flask answered
  each crawled query twice (302 to `/search/stored`, then the search itself): 1,246 of 1,513 requests in 29 minutes on that
  host, mostly from one cloud network. After it, Flask logged 0 `GET /search*` in 3 minutes. Roll back by deleting the
  `@oldsearch`/`@oldsearchbare` block (backup `Caddyfile.pre-old-search.2026-11-27`). The Cloudflare side was left alone.
- **One search, four sources (2026-12-20; Galeri 2026-12-22)**: every plain query (no advanced criteria, page 1) on
  `/search/` shows the catalogue AND, in parallel, Luxir's best 5 book passages (`searchFulltext`), best 5 video
  title/subtitle hits (`searchVideoFulltext`) and Galeri's best 12 photographs of matching books
  (`GET /api/gallery?q=...&per_book=1`, 2.5 s timeout), each under its own heading ("Katalog", "Teks buku", "Video &
  subtitle", "Galeri") with a count and a link to its full list (`/search/text/` or `/galeri/?q=`). When more than one
  block has hits a row of jump links with the counts sits above the results. It used to run only when the catalogue had
  fewer than 5 hits. A failure of one lookup only shows a note for that block (logged as `[fulltext]` /
  `[video-fulltext]` / `[gallery]`); the catalogue never depends on them. Advanced criteria and pages 2+ skip the
  Luxir/Galeri lookups. Helpers (`highlight`, `where`, and the app-side `buildSnippet`) live in
  `frontend/src/utils/fulltext-snippet.ts`. Checked on a build against the live index: "reformasi" 2,172 books of text /
  646 videos / 83 gallery photos, "pembebasan nasional rakyat tertindas" text only, a nonsense word the empty state,
  `lang=ind` no text blocks; no horizontal overflow at 390/820/1365 px. Not checked by eye (no vision model).

### Backend search (OPDS)
- Rust's `opds.rs` (`search_page`, the port of `search_query` + `get_search_results`) keeps the `LIKE '%term%'`
  OR-query as the source of truth, narrowed by the trigram FTS5 prefilter in `fts_index.rs`.
- The index lives in app.db (`books_fts` + `books_fts_meta`), never in `library/`; it rebuilds (~1.8 s) when the
  fingerprint `COUNT(*)|MAX(last_modified)` of `calibre.books` changes, checked per search, so external Calibre
  edits are picked up (~9 ms when fresh).
- Parity invariant: for eligible terms every LIKE hit is an FTS hit (verified over the catalog vocab), so FTS ids
  only narrow the scan and an empty candidate set skips it (miss queries ~15 ms warm vs ~220 ms LIKE).
- Terms with LIKE wildcards (`%`/`_`), words shorter than 3 chars and control characters bypass the prefilter; any
  index error falls back to plain LIKE. Searchable custom columns disable the prefilter (not indexed).
- `/ajax/listbooks` and the legacy book table are retired (`retired_legacy.rs`, 404). `/opds/search` uses this path;
  its pagination is `config_books_per_page` per page with next/previous links (`?offset=N`), and
  `/opds/search?query=...` 302s to the canonical path variant.

### Full-text search (inside the book text, Luxir)
- `/search/text/` (Astro, SSR, `noindex`) searches the OCR/EPUB text itself and shows the best passage per book with
  highlighted matches, where in the book it sits ("sekitar 45% dari buku", from `seq` and the `last` chunk number stored
  on every Luxir document) and a link to `/read/<id>/ocr/<fmt>/`. There is no format filter (removed 2026-12-05: it narrowed
  books only and the page now also shows videos; a stray `?format=` is ignored). The catalog search (`/search/`, titles/authors/tags) is separate and unchanged. The same
  query also searches video titles and subtitles (2026-12-05): one page, one query box, no corpus switch. Book and
  video results render on the same result page in two groups ("Teks buku", then "Video & subtitle"), each with its
  own count line, hits and pager (`page` pages books, `vpage` pages videos; both indexes are 20 per page, 25 pages
  max). The syntax help is shared. Ranking is not merged across the
  two indexes because `weight()` scores are index-local and not comparable
- **Search UI (shared)**: there are no mode tabs any more (`SearchTabs.astro` deleted 2026-12-20). The top-bar search box is
  ONE input with ONE "Cari" button posting to `/search/`, which shows all three sources (see "One search"); the "Pencarian
  lanjutan" link sits in the "Lainnya" menu. `/search/text/` stays as the "see all" page for passages and videos, with a
  "← Semua hasil" link back to `/search/?q=`. The text start page shows example queries, a collapsible
  syntax help (open only before the first search) and the number of searchable books (`searchableBooks()`, one cheap
  query, start page only). Controls are at least 36-44 px high (measured at 390/820/1365); `autofocus` only on an empty
  search. The filters of `/search/` (Bahasa, Format, Terbit dari-sampai, Urutkan) are always visible under the box and
  the four dropdowns submit on change (no extra click); only the five exact-prefix field boxes sit in the fold "Cari di
  kolom tertentu" (opens by itself when one is in use, count badge, its own "Cari" button). A short note says the
  filters apply to the catalogue only and skip the text/video search; "Hapus semua saringan" resets them
- Engine: **Luxir 0.2.0-dev** (nightly commit `3a98c2b`, pinned with its SHA-256 in `docker/luxir/Dockerfile`; the
  nightly download URL is mutable, so update the URL/SHA together when upgrading). Service `luxir` in
  `docker-compose.yml`, container `pustaka-luxir`, volume `luxir_data`, `mem_limit: 3g`, `cpus: 4`. It has NO
  authentication, so it only joins the internal `search_net` (backend + Astro + Luxir, no route out, no published port);
  never publish 9400 or the admin listener 9402. The data listener is `LUXIR_URL=http://luxir:9400`; the backend also
  needs `LUXIR_ADMIN_URL=http://luxir:9402` for collection creation and the video-index swap. Luxir is pre-1.0: APIs,
  config and on-disk format can change, so expect to reindex when upgrading.
- **Migration benchmark (2026-12-22)**: on the live corpus export (1,638,620 chunks, 1.97 G characters), both engines in
  4-CPU/3 GB containers: Luxir built in 55.5 s vs Manticore 204 s; index 1.9 GB vs 2.8 GB; mixed 4-client throughput
  330 vs 61 qps; page latency 0.3-25 ms vs 12-119 ms; fuzzy retry ~13 ms vs ~450 ms. Ranking is not equivalent:
  Luxir uses BM25 without Manticore's proximity boost, so top-20 overlap was 10-18/20 for most queries and 0/20 for
  `indonesia`; result counts differed ~1% from tokenizer differences. Manticore has been removed from compose/runtime;
  `calibre-web_manticore_data` volume can be dropped after rollback is no longer needed.
- **LIVE 2026-12-22**: `pustaka-luxir` (image `pustaka-luxir:nightly`) runs on `search_net`; `calibre-web:local`,
  `pustaka-astro:local` and the Luxir image were rebuilt/recreated, and `fulltext-reindex` in a one-off backend container
  built 31,929 formats (7,707 without cached text) and 3,737 videos / 225,410 passages in **2m49s**. Index: `text_chunks`
  1,639,159 docs / 2.02 GB, `video_chunks` 225,410 docs / 76 MB (both merged to 1 segment). Verified: `/search/text/?q=reformasi`
  -> 2,172 books / 646 videos, `demokrasy` fuzzy -> 3,477 books / 643 videos, `/search/text/` reports 31,805 searchable
  books, `/search/?q=reformasi` shows all three blocks, `/opds/search/reformasi` and `/healthz/live` 200, no fulltext log
  errors. Rollback images: `calibre-web:pre-luxir-20261222`, `pustaka-astro:pre-luxir-20261222`; old `pustaka-manticore`
  container removed, volume `calibre-web_manticore_data` kept.
- **Layout and writer are Rust**: `rust/backend/src/fulltext.rs` (pure: collection `text_chunks(body, book, fmt, seq,
  last)`, one document per ~900 characters cut on paragraph boundaries, id = `book*1_000_000 + format*500_000 + seq`
  (EPUB=0, PDF=1); `last` is the highest `seq` of that book format, so progress needs no second query),
  `src/luxir.rs` (reqwest: 2 s connect, 8 s query, 120 s write, bulk 1000; `book`/`fmt` are match-indexed; replaces one
  format by listing its old ids and deleting them in the same update as the new chunks, with `commit_within_ms`), and
  `src/fulltext_index.rs` (rebuild). `tests/data/fulltext.json` holds Flask's own chunker output for nine documents
  (`cps/fulltext.py` is deleted); the splitter itself lives in the shared `rust/text_html` crate, also used by the corpus
  statistics, so both cut a document the same way. Reader: `frontend/src/utils/fulltext.ts` (server-side only,
  `LUXIR_URL`), app-side snippet builder in `frontend/src/utils/fulltext-snippet.ts`. `tests/luxir_live.rs` runs
  replace/delete/swap/search against a scratch Luxir.
- **Parity, checked on the real corpus**: book 19235 (PDF, 3.97 MB text) indexed by Rust through its internal endpoint
  produced 2,961 chunks whose ids, `book`/`fmt`/`seq` and bodies are identical to `cps/fulltext.chunk_text`
  of the same cached text (hash equal). A second replace of the same book left the same rows; `delete-format` cleared
  them. On a three-row synthetic library the admin button's job reported 2 indexed, 1 without text, 1 removed and
  Luxir ended with exactly the two live books (and the live integration test covers shortened replacements and the
  video swap)
- Index upkeep (derived data; the OCR cache stays the source): `rust/backend/src/ocr_extract.rs` calls
  `Luxir::replace_format` in a spawned task right after it caches fresh text (never fails the OCR job); deleting a book
  or one format goes through `delete_book`/`delete_format`. The loopback endpoints
  `POST /internal/fulltext/{replace,delete-book,delete-format}` on the Rust process remain for local callers
  (127.0.0.1:8084, `RUST_BACKEND_URL` overrides); they are **loopback only** (anything else gets 403) and the writer
  reads the cache itself, so callers and index cannot disagree about what was indexed. A failed push is logged and
  healed by the next full rebuild
- The rebuild: the dashboard button "Rebuild Full-Text Index Now" posts `/fulltext/run`, answered by Rust
  (`src/fulltext_index.rs`: admin + CSRF `X-CSRFToken`, one job at a time, 409 while one runs, `GET
  /admin/fulltext/status` returns `{running,total,done,progress,indexed,skipped,removed,message}`). It walks every
  PDF/EPUB `data` row, indexes BOTH formats of a book, skips formats without cached text, then removes the books that
  have left the library. 4 writers (`buffer_unordered`). The CLI `taratsa_backend fulltext-reindex` runs the same
  rebuild from the shell (books + videos) for migrations and repairs; a write while Luxir is down is lost until the
  next full rebuild
- **OCR results are zstd-compressed (2026-12-18, `rust/backend/src/ocr_cache.rs`)**: an entry is stored as
  `<book id>-<sha256>.json.zst` (level 9, temporary file + rename). The LOGICAL name stays `.json`: it is what
  `ocr_status::cache_file_name`, the corpus manifest (`ocr_source`) and the token-cache names use, so nothing downstream
  changed identity. A plain `.json` file is still read (an older build wrote it, or it is not migrated yet) and a name in
  both forms counts once, the compressed one winning. EVERY reader and writer goes through `ocr_cache` (`read_named`,
  `files`, `exists`, `write`, `remove`): a new reader that globs `*.json` itself would miss compressed entries. The
  frontend seed (`loadReadyOcr`, exported, `scripts/seed-ocr-ready.test.ts`) decompresses each file to read its head.
  JSONL was rejected: reads are by key, one book at a time, and it saved nothing; a single file also needs an offset index
  and breaks `prune_superseded`. Measured on all 30,539 files (2.157 GB; Python 3.14 zstd, single thread): zstd-3 0.730 GB
  (3.0x, compress 14 s), zstd-9 0.672 GB (3.2x, 59 s), gzip-6 0.726 GB (141 s), zstd-3 with a trained dictionary 0.716 GB
  (2% better, not worth it); reading one book parsed: raw 0.19 ms, zstd 0.29-0.31 ms, `.zst` file with `open` 0.35 ms;
  a seed scan decompresses a file in 0.15 ms (~5 s for the library). Not measured: a full corpus rebuild in Rust.
- **Migrating the existing cache**: `taratsa_backend ocr-cache-compress [--dry-run]` (`ocr_cache::migrate`) compresses
  each plain file, decompresses it again and compares before writing, keeps the file's modification time (reader pages,
  sitemap `lastmod` and OCR statistics use it), removes the plain file last, and leaves a plain file whose `.zst` twin
  differs (exit 1). It can be stopped and rerun while the server is up. Run it ONLY after the backend image with
  `ocr_cache` is live: an older backend does not look for `.zst`, so every migrated book would be a cache miss and be
  queued for OCR again. Dry run on the live cache 2026-12-18: 30,709 files, 2.160 -> 0.673 GB, 0 failures; a real run on
  a 3,000-file copy gave 0 byte differences and 0 changed mtimes. LIVE 2026-12-18: backend image `calibre-web:zstd-cache`
  (rollback `calibre-web:pre-zstd-cache-20261218`, the previous image `01a0b74eb921`) was running first; then
  `ocr-cache-compress` converted 31,147 files, 2.179 GB -> 0.681 GB, 0 failures, 68 s, as user `abc`. Cache is now 723 MB on
  disk. The seed was rerun and the OCR pages render from the compressed files.
- OCR cache housekeeping: a cache file is `<book id>-<sha256 of the request>.json`, so a `CACHE_VERSION` bump, a layout
  version bump or a changed source file writes a NEW name. `extract_book_ocr()` calls `_prune_superseded()` right
  after a successful `_save_cache()` and deletes the other files of the same book and format (a file that does not
  parse is left alone; a failed delete is logged, never fails the job). Before this (2026-11-26) nothing deleted them:
  1,544 stale files (231 MB of 1.6 GB) were removed by hand. Books never re-extracted keep their old-version file, and
  files of books deleted from the library are not pruned. The cache is large because it IS the text: 1.22 G characters
  (EPUB 11.4k files 149 MB; PDF 9.4k files 1.14 GB, median file 10 KB, p90 176 KB, largest 4 MB), HTML markup only 7%
- Query syntax (`parseQuery()` in `frontend/src/utils/fulltext.ts`, mirrored in `rust/backend/src/luxir.rs` for MCP):
  all words must be in ONE passage, `"exact phrase"`, `-word`, `-"phrase"`; 7+ plain words need 60% of them (a pasted
  sentence, floored as Manticore's quorum was); every engine operator is stripped; max 200 characters, 12 words. When a
  SHORT query's exact words match nothing (6 terms or fewer; a phrase counts as its words) it is retried with Luxir
  `fuzziness: "1"` on plain words (typo tolerance; phrases stay exact). Longer queries skip the retry. Counts are exact
  (`collapsed groups`) but only the top 500 books can be paged. Snippets are cut in Astro by
  `fulltext-snippet.ts::buildSnippet` around the first matched token/phrase (and one-edit variants on the fuzzy pass),
  replacing Manticore's `highlight()`
- Failure: `/search/text/` answers 503 + `Cache-Control: no-store` when Luxir is down (middleware.ts only rewrites
  200 HTML), and the rest of the site keeps working. Do not add `/search/text/` to the sitemap; it is `noindex`
- Limits: OCR damage in the text ("provinsinusa", "diff erance") is found only when typed that way; no stemming (the
  word "buruh" does not match "perburuhan"; use fuzzy or a longer word); snippets are plain chunks, not page-accurate
  anchors (the reader has no passage anchors, so a hit opens the book's text page)

### Video and subtitle search (same page as the text search, 2026-12-04; results combined 2026-12-05)
- `pages/search/text.astro` queries both corpora for the same `q` in parallel: `frontend/src/utils/fulltext.ts` and
  `frontend/src/utils/video-fulltext.ts` (same `parseQuery()` and exact-then-`fuzziness: "1"` rules, same 20/25
  paging). SSR, `noindex`. One result per video (`collapse` on `video_key` with `head_sort: ["score desc", "kind
  asc"]`), best passage, app-side highlighted snippet; a subtitle hit links to the watch URL at `?t=<seconds>s`, a
  title hit says so. Counts are the collapsed group count. A failing corpus shows its own notice and the other corpus
  still renders; 503 + `no-store` only when EVERY configured index fails. `pages/search/video.astro` is only a 301 to
  `/search/text/` (query and page kept, `corpus` dropped)
- A SEPARATE Luxir collection `video_chunks(body, video_id, video_key, kind, ts, seq)`, because `text_chunks`' id
  scheme, traversal and book facets assume every row is a book. id = `key*100_000 + kind*50_000 + seq`
  (`fulltext::video_chunk_id`); `kind` 0 = title, 1 = subtitle line; `key` is 1-based over the video ids sorted
  ascending; one document per subtitle line (max 710 characters seen), longer text is cut at 900 characters
- Source is the read-only mounted seed data (`frontend/src/data/wordpress-videos.json` +
  `video-transcripts/<id>.json`, directory from `VIDEO_DATA_DIR`, else the parent of `BOOK_SLUGS_PATH`), read by
  `rust/backend/src/video_index.rs` and STRICT: a malformed catalogue or transcript file fails the run instead of
  indexing less. The index is rebuilt wholesale into `video_chunks_next` and published by a single `_swap` (a failed
  rebuild leaves the old collection searchable), by the admin button "Rebuild Full-Text Index Now"
  (`POST /fulltext/run`, after the books), as the same visible "Full-text Index" task, or by
  `taratsa_backend fulltext-reindex`. It does NOT follow a reseed by itself: run the button after new transcripts or
  videos. Until the first run the collection does not exist: book results still render and the video group
  says its search is unavailable. `/search/video/` is a 301 to `/search/text/`, so old links still work
- Checked on a scratch Luxir (`cargo test --release --test video_index_live -- --ignored` with
  `LUXIR_URL`/`VIDEO_DATA_DIR`) and `tests/luxir_live.rs` (replace, delete, swap/search); the Nov 2026 production
  check against the old Manticore had 302 videos for "reformasi", 20 results per page, no horizontal overflow at 390
  and 1365 px

### `/tasks` history
- Visible tasks are stored in `app.db` (`task_history`, `task_history_sequence`; created by the backend at start-up) on
  create, start and finish, so the list survives a restart. A task that was waiting or running at a restart is marked
  failed with "Interrupted by backend restart" and is NEVER re-run. Hidden (`forget_when_done`) tasks are deleted.
  There is NO retention limit: every row loads into memory at start-up and renders on `/tasks`, so the list grows
  without bound. Add paging or a cap when it gets long. If the history cannot be loaded at start-up the queue runs in
  memory only (logged). A failed write no longer switches saving off (2026-12-15): `jobs::persist` waits up to 30 s for
  the app.db write lock and retries 3 times; until then ONE failed ID reservation silently dropped every later row for
  the life of the process (found as ID gaps 45-48 and tasks 43/44 stuck as running). A hidden task that finishes
  logs "hidden task finished; no history row kept" at `info`, the usual reason a thumbnail pass has no row. Test:
  `jobs::tests::a_failed_id_reservation_does_not_switch_history_off`

## Static Files
- `frontend/public/` — copied into the Astro build and served by the SSR container; changes need a frontend rebuild.
- `frontend/public/static/` — what the Rust backend used to serve as `/static/*` (admin UI CSS/JS, fonts, icons,
  `robots.txt`), moved 2026-12-20; Caddy sends `/static/*` to Astro. The backend has no static route any more and keeps
  only `rust/backend/assets/` (`ASSETS_DIR`: `translations/`, `generic_cover.jpg`, `sentiment_model/`). `css/libs` holds
  only `normalize.css` (the rest was unreferenced). `generic_cover.jpg` exists in both places: the backend copies it into
  new book folders and serves it for unknown ids, so keep the two identical.
- `pdfjs-dist` (npm, pinned in `frontend/package.json`) drives `/read/<id>/pdf` (Astro page `pages/read/[id]/pdf.astro`):
  the page imports the `PDFViewer` component and bundles it with Vite; it does NOT use the stock viewer app (`viewer.mjs`,
  its toolbars, dialogs, editors and `locale/`, none of which the npm package ships). `scripts/pdfjs-assets.ts` (the
  `prebuild`/`predev` hook) copies the worker, cmaps, standard fonts, wasm, icc profiles and images from `node_modules` to
  `frontend/public/pdfjs/` (generated, git-ignored) and patches the worker once: a flat page-tree fast path in
  `Catalog.getPageDict` (the script fails if upstream's code moved). Stock pdf.js fetched every page dict of a flat `/Pages`
  node before showing page 1: book 38302 (462 pages, 34 MB) needed 466 range requests and the whole file, first page at
  2.6-6.9 s with cache off; with the patch 5 requests / 0.2 MB, jump to page 400 ~110 ms (Chromium headless, local Astro
  against production data). Bump `pdfjs-dist` with `bun add --exact pdfjs-dist@<v>`; the patch applies to the new worker or
  the build stops. `#page=N` opens that page (the gallery links use it). The backend's HTML shell and pdf.js copy are gone
  (2026-12-20); `GET /api/read/<id>/pdf` is only JSON.
- `frontend/src/data/` — seed output, bind-mounted read-only into `pustaka-astro` (not in the image).

## Upstream Sync
- When syncing from upstream, committed changes are preserved
- If upstream modifies the same lines, merge conflicts may occur and need manual resolution
- DO NOT use `git reset --hard upstream/main` - this will wipe local modifications
- Safe sync: `git fetch upstream && git merge upstream/main`

## Important Notes

### DO NOT Touch
- **NEVER modify or delete files in `library/` folder** - these contain production book files

### Repository layout
- `rust/backend/` — the whole HTTP backend (routes, design and env vars in its `README.md`).
- `rust/taratsa_text/`, `rust/text_html/` — corpus analysis/entity engine and the shared HTML chunker.
- `rust/rebuildd/` — host reseed daemon.
- `frontend/` — Astro public site.
- `scripts/`, `docker/`, `Dockerfile`, `docker-compose.yml`, `build-frontend.sh`.
- `library/` production books; `data/` app.db, OCR cache, clippings.
- No `cps/`: the Flask app was retired on 2026-12-02.

### Key Features
- Umami analytics tracking for downloads (browser + server-side)
- Browser error tracking (Umami v3.5+, `data-errors="true"` on the tracker in `BaseLayout.astro`): uncaught JS errors
  and unhandled promise rejections are grouped under Umami's Monitoring → Errors. The self-hosted server must be on
  v3.5+ (migration `27_add_error_tracking`)
- Umami `epub-read` / `pdf-read` events (`book_id`, `format`, `title`) fired on load by the reader pages Rust renders
  (`epub_page.rs`, `reader.rs`); those pages do not extend the site layout, so they load the Umami script themselves.
- Formbricks feedback widget (`BaseLayout.astro`, served from `feedback.taratsa.id`, workspace `cmuxi018b…`): a failed
  first sync makes the SDK store `{status:{value:"error",expiresAt:+10min}}` with NO config; until it expires the SDK
  skips initialization and its page-view check throws "config is null, maybe the init function was not called?" on
  every page load (also seen as an unhandled `Cannot read properties of undefined (reading 'data')`). The embed
  therefore drops a stored `error` status before calling `setup`, so a visit made after a failure is not wasted. That
  alone was NOT enough (still reported 2026-11-25 from an iOS webview): when the VERY FIRST sync fails, `setup()`
  stores the error state and the SDK then runs its page-view check anyway, which throws the unhandled rejection from
  inside the SDK (no `try/catch` of ours can reach it). Reproduced in Chromium with the `/environment` request aborted
  or answered 503: the old embed threw on every load, the new one never. So the embed now makes the SDK's own first
  request itself (`GET .../api/v1/client/<workspace>/environment`, same `Content-Type` header, so the same CORS
  preflight) and only calls `setup()` when it answers `ok`; otherwise the widget stays off for that page view and
  nothing is stored. The failure itself is upstream (one edge 503 on `/js/surveys.umd.cjs` and aborted CORS preflights on
  `/api/v1/client/<workspace>/environment` were observed); `user` identification is enterprise-only on that server
- Anonymous download tracking for Hot Books
- OPDS feed for ebook reader compatibility
- App-level WebP conversion for cover images
- Canonical URLs for SEO. Numeric `/book/<id>/` URLs 301-redirect to the slug form; Rust's `legacy.rs` resolves the id
  through `BOOK_SLUGS_PATH`, a file inside the bind-mounted `frontend/src/data` directory (not a single-file mount: a
  single-file bind follows the inode, so a git stash/checkout/pull leaves the container on a deleted copy and new
  books 404 on `/book/<id>/` until a restart; happened 2026-11-25, ids 21585-21617). The backend re-reads the file
  when its mtime moves, so a reseed needs no backend rebuild.
- **Frontend design system**: Scandinavian minimal
  (github.com/ericzakariasson/scandinavian-design). Neutrals are alpha-black
  ladders (light) / alpha-white ladders (dark) - never warm/cool gray casts;
  focus rings, stars, and search highlights are neutral; the red `--accent`
  token is reserved for primary actions only. UI border-radius is capped at
  4px. All tokens live in `frontend/src/styles/global.css`; keep new
  components on `var(--*)` tokens rather than hardcoded colors.
- **Logo in dark mode**: the logo is black on transparent. `public/logo-taratsa-white.{png,webp}` are the same image
  with every pixel white and the alpha channel unchanged. `BaseLayout.astro` renders both `<img class="logo-light">` and
  `<img class="logo-dark">` in the brand link and `global.css` shows one, using the same rules as the theme toggle
  icons (system `prefers-color-scheme` unless the reader chose a theme, and `data-theme` wins). A `<picture media>`
  would ignore the manual toggle, so it is not used. The JSON-LD `logo` keeps the black PNG. Regenerate the white
  copy if the logo changes (Pillow: keep alpha, set RGB to 255).

### Fixity, backup and preservation (2026-12-16)
- Assessment against NDSA Levels v2.1 and DPC RAM: `docs/preservation-assessment.md` (baseline, open actions). Public
  policy: `/kebijakan-preservasi/` (`frontend/src/pages/kebijakan-preservasi.astro`); its "Status saat ini" section must be
  updated whenever the facts change, never ahead of them.
- **`fixity_file`** (app.db, created by `fixity::open`; `book_id, format, rel_path, sha256, size, mtime_ns, status, kind,
  previous_sha256`): one baseline per `data` row. `status` `ok|changed|corrupt|missing`: `corrupt` = same size AND mtime
  but different bytes (nothing wrote it), `changed` = size/mtime moved. `kind` `ok|empty|wrong-type|truncated|bad-zip`
  is a structural check from the same read. A pass never alters a baseline; an administrator's "Keep as is"
  (`/admin/fixity`) or code that changes a file on purpose (`fixity::record_path`: uploads, format add, PDF replace)
  rebaselines and keeps the old hash in `previous_sha256`. Any NEW code that writes or replaces a library file MUST call
  `record_path`, and a delete path MUST call `fixity::forget` (or list the table in `books_delete::forget_in_app_db`).
- **Run it**: `/admin/fixity` ("Verify now", queue job "Checksum Verification"), or
  `docker exec calibre-web-automated /usr/local/bin/taratsa_backend fixity [all|new] [limit]` (exit 1 on corrupt, changed
  or LOST; `fixity-manifest` prints `sha256sum -c` lines). "Lost" = had a baseline and the file is gone. A catalogue file
  that was absent at the first pass (never recorded) is `missing`: it warns on stderr but does not set the exit code, so a
  reviewed gap cannot block every backup. Files are read oldest-verified first, so a nightly `fixity all 3000` covers the
  library in rounds.
- **First pass, 2026-12-16** (04:20-04:43 UTC, 23 min for 242.9 GB, host load peaked ~30): 29,409 baselines (262.7 GB), 0
  corrupt, 0 changed, 0 wrong-type. Run it detached (`docker exec ... sh -c 'nohup su -s /bin/sh abc -c "..." &'`): as
  `abc`, not root, so the new rows in `app.db` stay owned by the app user. `missing` (no baseline, catalogue row with no
  file): books 2074, 2101, 2160, 24648. Structural problems, all previously known: 6966 PDF truncated (131,072 bytes,
  no trailer), 8365 PDF damaged (`pdfinfo`: invalid XRef), 7501-7503 EPUB 989-byte `tmp*` stubs (no `container.xml`).
  They are baselined as they are (`kind` records the problem), so a later pass does not flag them as changed.
- **Backup**: `scripts/backup.sh run|status|restore-test` (restic or rclone, destination from
  `~/.config/pustaka/backup.env`; none configured, neither tool installed on this host). It runs a fixity pass first and
  refuses to back up when files are corrupt, changed or lost, copies a consistent snapshot of both databases plus `.key`
  and clippings, verifies, and only then writes `data/backup/confirmed.sha256` (through the container, `/config/backup`).
- **PDF replace DELETES the original** (user decision 2026-12-17; the 2026-12-16 rule that kept a verified copy under
  `processed_books/pdf_compression/<id>/original/` and `fixity::preserve_original` are gone): `PdfCompress` with `replace`
  first checks the library PDF equals its baseline (`fixity::gate_replace`; a file that differs from its recorded
  checksum is refused), compresses to a temporary file, refuses a gain under 1 MiB and 5%, then swaps it in by atomic
  rename (a temporary hard link only rolls back a failed metadata transaction and is removed after commit). Nothing is
  retained: the original's SHA-256 is in `CompressionRecord.original_sha256`, the `pdf_compress` audit row and
  `fixity_file.previous_sha256`, which identifies the bytes but cannot restore them. There is NO off-host backup yet
  (`scripts/backup.sh` has no destination), so a bad replace is unrecoverable from this server: the gate protects only
  against compressing an already damaged file. Kept originals from runs before 2026-12-17 (none existed on disk when
  checked) would stay where they are; nothing prunes them. A copy-only compression is unchanged (output under the same
  folder, library untouched).
- **OCR floor of the compressor**: both modes use the image's drawn size, including repeated placements and form
  transforms. Ghostscript uses one resolution for the whole PDF, so a small placement can raise the normal 300 dpi
  target or the optional 3000 px long-edge target. Preserve 2500 px on the long edge (about 214 dpi on A4), or the
  original edge when smaller. Unmeasurable placements such as inline images abort compression rather than using the
  audit's page-box estimate. The floor is a precaution, not a guarantee of OCR accuracy. Test:
  `pdf_audit::tests::compression_targets_and_ocr_floor_use_actual_draw_sizes`.
- OAI `Identify` carries no link to the policy: a `<description>` needs a registered schema container and was not worth the
  harvester risk.

### Duplicate detection (`/duplicates`)
- Rust owns the whole subsystem: `duplicate_index.rs` (key, index, scan), `duplicates_admin.rs` (page, status, scan
  trigger, dismiss/undismiss, cache invalidation) and `duplicates_resolve.rs` (settings, preview, execute, poll).
  The key contract is the old `duplicate-index-v1`: `duplicate_book_key` + `duplicate_index_cache` rows, lowercase
  title/primary author/language/series/publisher, sorted lowercase formats, SHA-256 over the enabled `(field,value)`
  list; the group hash is MD5 of lowercase `title|author` (display compatibility, not security).
- Settings live in `duplicate_settings` row 1 (fields, scan method, schedule, auto-resolve strategy/cooldown, format
  priority). A scan from `/duplicates` queues `DuplicateScanJob`; it is incremental, and an untrustworthy baseline
  (or a batch over `MAX_INCREMENTAL_BOOK_IDS`) rebuilds the index in place instead of stopping. Bulk changes debounce
  one scan (20 s quiet, at most 120 s) instead of one scan per upload.
- Writes are chunked (500 rows per transaction): one transaction over the whole library held the app.db write lock
  for ~23 s on this host (a 27k-row insert measured 22.7 s), blocking 2FA login writes and download counters past
  their 30 s busy timeout. A chunked failure leaves `scan_pending=1`; the next scan deletes and rebuilds.
- Resolution runs as a queue job, never in the request: `/duplicates/execute-resolution` answers
  `{queued, task_id}`, a second request gets 409 while one runs, and the page polls `/duplicates/resolving`
  (htmx fragment) until it clears. Deletion reuses the shared cleanup (`books_delete`/`books_merge`), backs losing
  folders up under `<app.db dir>/processed_books/duplicate_resolutions/`, and writes one
  `action="duplicate_resolution"` audit row.
- `/duplicates/invalidate-cache` is CSRF-exempt (internal endpoint).
- **The scan's last step read `max(id)` from the wrong database until 2026-12-14** (`76e506c07`): `SELECT max(id) FROM books`
  ran on the app.db connection, so every full scan wrote all keys and then failed with `no such table: books`, leaving
  `scan_pending=1` and a cache fingerprint that matched no key (so `/api/webhook/check` reported no duplicates). It reads
  `MAX(id)` from `metadata.db` now. Repair a stale index without a browser with
  `docker exec calibre-web-automated /usr/local/bin/taratsa_backend rebuild-duplicates` (same `write_keys`, prints the
  count); test `duplicate_index::tests::a_full_scan_finishes_and_records_the_library_high_water_mark`.

### EPUB Reader (Readium ts-toolkit)
- **The readium publication routes are served by Rust for the anonymous visitor since 2026-11-27 ~23:4x WIB**
  (`rust/backend/src/readium.rs`, a port of `cps/readium.py`; `@rust_readium` in the production Caddyfile, backup
  `Caddyfile.pre-readium.2026-11-27`). Manifest/positions bytes equal Flask's (Python `json.dumps` shape: key order,
  `", "`/`": "` separators, `ensure_ascii`, `repr` floats; 600 pairs identical over 300 EPUBs, 558 resource members
  identical). Clean XHTML/SVG members are served with their exact bytes; a member that would be sanitised
  (`<script>`, `on*`, `srcdoc`, `javascript:`), every `text/html` member and unparsable markup are sanitised or
  answered 404 in Rust (never proxied); a verified cookie is served with that user's filters (see below). Changing
  the manifest shape means changing `pyjson.rs` and `readium.rs` together, then rerunning the Flask comparison.
- **Flask's session cookie is verified in Rust** (`rust/backend/src/session.rs`, 2026-11-27 ~00:5x WIB):
  `URLSafeTimedSerializer(secret, salt="cookie-session", key_derivation="hmac", digest_method=sha1)` with the payload
  zlib-compressed (leading `.` on the base64 text) and the 31-day age check, plus the `user_session` row check from
  `cps.usermanagement.load_user`. Readium and both OCR routes use it for logged-in users; a cookie that does not verify
  is the anonymous visitor. Changing the signer, salt, lifetime or revocation columns means changing `session.rs` and
  rerunning the itsdangerous comparison (`SESSION_TEST_COOKIE` in `tests/files.rs`).
- **The EPUB reader shell is rendered by Rust for anonymous visitors** (`rust/backend/src/epub_page.rs`, 2026-11-28; the
  public site has no reader accounts). It is the first Rust code that WRITES a cookie: it mints Flask's session cookie
  (`{"csrf_token": …}`, `hmac` derivation, salt `cookie-session`) and the Flask-WTF token (salt `wtf-csrf-token`,
  itsdangerous defaults, `django-concat` derivation: NOT the session's `hmac`, which Flask's `validate_csrf` rejects).
  Both are accepted by Flask's own `loads`/`validate_csrf`. Page bytes equal Flask's in 6 locales and 550 books; labels
  come from `src/reader_strings.json` (`tools/gen_reader_strings.py`, rerun when `read.html` or the catalogs change). A
  logged-in session, a cookie that does not verify, `kepub` and a trailing slash stay with Flask. A template embedded
  with `include_str!` must ALSO be copied into the Dockerfile's builder stage.
- `/read/<id>/epub` (`templates/read.html` + `static/js/reading/epub.js`) renders EPUBs with the
  [Readium ts-toolkit](https://github.com/readium/ts-toolkit) `EpubNavigator`; it replaced epubjs/epub-ts. The
  navigator does not read zips: `cps/readium.py` builds a Readium Web Publication Manifest and a position list
  (one position per ~1,024 characters) from the EPUB, and `web.py` serves them with single zip members:
  `/show/readium/<id>/manifest.json`, `/show/readium/<id>/positions.json`, `/show/readium/<id>/<zip path>`. They
  live under `/show/` on purpose: the production Caddyfile (`/home/wibi/apps/caddy/Caddyfile`, not the repo copy)
  already sends `/show/*` to Flask with `private, no-store`, so no proxy change is needed. Same permissions as
  `/show/<id>/<fmt>` (`viewer_required`). Manifests are memoised on the file's mtime/size. EPUBs on Google Drive are
  not supported by these routes
- The browser bundle is `static/js/libs/readium.js` (global `Readium`), built from `readium-reader/`
  (`cd readium-reader && npm install && npx vite build`; versions pinned in its `package.json`). Vite is needed
  because the toolkit imports Readium CSS and the in-frame scripts with `?raw`. Rebuild and commit the bundle when
  bumping `@readium/*`
- Reader settings are Readium preferences (`EpubPreferences`): theme (background/text colour), font size
  (70-300%, via Readium CSS `zoom`), font family, columns, **text alignment** (default/left/justify) - all kept in
  `localStorage` (`calibre.reader.*`). The reading position is stored per book as a serialized locator under
  `calibre.reader.locator.<id>`; the server bookmark (`/ajax/bookmark`) now holds a Readium locator (JSON) instead of
  an epub CFI, so old CFI bookmarks are ignored
- The reader page CSP allows `blob:` frames (`frame-src`) and `blob:` scripts (`script-src-elem`, which must repeat the
  `default-src` sources because it replaces that fallback for `<script>`): each chapter is a blob iframe and Readium
  injects its helper scripts (CSS selector generator, execution prevention) as blob URLs. Without it the console
  shows "Loading the script 'blob:...' violates the following Content Security Policy"
- **Chapter sanitising**: Readium's iframe sandbox is `allow-same-origin allow-scripts` (set in the toolkit, not
  configurable), so the browser warns about it, and a chapter script CAN reach `window.parent` (the logged-in page
  and its CSRF token); the toolkit only fakes storage/cookies. `readium.strip_active_content()` therefore removes
  `<script>`, `on*` attributes, `srcdoc` and `javascript:` URLs from every XHTML/HTML/SVG member before
  `/show/readium/<id>/<path>` serves it. All markup is parsed (a regex prefilter misses `java&#9;script:`); clean
  documents keep their exact bytes; a member that cannot be parsed returns 404. Checked against all ~6,000
  markup members of the library: none unparseable, none modified. Keep it if the sandbox flags or the CSP change
- **Layout**: `#viewer` sits inside `#stage` (`read.html`, `css/main.css`). Readium measures its container's PARENT,
  so `#stage` carries the gutter (`padding: 0 clamp(56px, 7vw, 140px)`, room for the page-turn arrows; none under
  900px) and Readium sets `#viewer`'s width inline from the columns it can fit (about 680px per column: 1 column up
  to ~1,300px of stage, 2 at 1,920px, 4 at 2,560px). Chapter frames are `width/height: 100%` of `#viewer`. NEVER pin
  `#viewer iframe` to a fixed size or give `#viewer` a percentage width: the legacy epubjs rules (iPad
  960x515 / 460x740, `min-device-width` queries) froze the page at 960px on any large screen and were removed

### Corpus Statistics (`/data`)
- `/data` (Astro) shows library totals from `src/data` (`frontend/src/utils/library-stats.ts`, computed once per SSR
  process, so reseed + image rebuild refreshes it) and, below them, text statistics of the **whole corpus**
  (`components/CorpusAnalysis.astro`, styles in `src/styles/analysis.css`). Per-book analysis is limited to the
  "Tentang teks" block on book pages (see below)
- **Collection analytics (2026-12-18)**: the seed writes `src/data/collection-analytics.json`
  (`frontend/scripts/collection-analytics.ts`, pure builder covered by `collection-analytics.test.ts`) for `/data`:
  coverage per layer (text, entities, sentence tone, reliable date, language), cohort book/token
  splits by format, language and publication decade (profiled books only; EPUB wins over PDF when a book has both;
  decades use reliable dates in 1800..2029), the decade "Denyut koleksi" (median sentence tone and positive share,
  mean model-emotion shares, all unweighted per book), the spelling-era totals and decade table (from
  `book_text.spelling`), and the entity store's covered books, per-kind counts and `entity_attempts.jsonl` summary
  (latest record per book; null when the log is missing). `pages/data.astro` reads it through `getCollectionAnalytics()`;
  hidden/empty when the file is absent. The public methods page is `/data/metodologi/` (`pages/data/metodologi.astro`,
  in the sitemap, link from `/data` and book/entity pages); keep its numbers/limits in sync with `constants.rs` and AGENTS.
  The seed keeps the previous `collection-analytics.json` when every analysis store is unavailable.
- **Period word trends**: `Builder::prepare_trends()` picks the top 2,000 non-stopword candidates (>= 4 letters,
  document frequency >= 5) after the normal pass; `analysis_job::build_corpus` reads the per-book token caches of
  dated books in a second batched pass and calls `add_trends_tokenized()` so `corpus.json` `result.word_trends` has
  buckets (pre-1900 plus
  1900s-2020s, at least 20 dated books each) with top 10 over/under words `[word, tokens, books, ratio]`
  (over: >= 20 tokens on >= 5 books, ratio > 1; under: ratio < 1; ratio = decade share / share over all dated
  profiled books, rounded to 3 decimals). Only reliable years 1800..2029 count; missing dates/placeholders are
  excluded. `CorpusAnalysis.astro` shows it as "Kata menurut dekade terbit" (optional key, hidden when absent).
  `taratsa_backend text-analysis` runs the same rebuild from the shell (same reason as `ocr-scan`: the admin button
  needs a browser session); an isolated rebuild on 2026-12-18 over 29,309 books took ~4 min.
- **Spelling-era badge**: `text::tokenize` now counts `dj`/`tj` and `oe` tokens from the raw TOKEN matches using
  `orthography::from_counts` (>= 300 tokens, thresholds 0.004 / 0.002); `book_text.json` gains `spelling`
  (`van_ophuijsen`/`soewandi`/`modern`) only for books explicitly tagged `ind`/`msa` (other languages are not
  classified; untagged is omitted). It is a heuristic (DOIL-tested), shown on the book page under "Tentang teks" with
  a link to `/data/metodologi/#ejaan` and aggregated by the seed into the spelling timeline. `ANALYSIS_VERSION` is 14.
- Statistics are derived from the OCR/EPUB text cache, never from the files. There is no Python seam: the plain Rust
  library `rust/taratsa_text` (`CorpusBuilder.add()/result()/book_text()/author_text()` plus `html_to_blocks()`,
  shared with `fulltext.rs`) computes them, and `analysis_job.rs` drives it on the task worker's blocking thread
  (similarity on a rayon pool of at most 6 threads). `src/constants.rs` is the single source for tuning and snapshot versions.
  `cargo test` covers the text pipeline. Measured 2026-11-24 over 14,936 cached documents: 159 s, 1.3 GB peak RSS
  (the old pure-Python build: 759 s, 3.4 GB), with identical output files.
- Hyphenation breaks are joined before anything counts words (`html_to_blocks` in `rust/taratsa_text/src/text.rs`):
  an attached hyphen, whitespace (a line end, or the space TurboOCR writes) and a lowercase continuation become one
  word (`Nasio-\nnal` and `mengu- mumkan` -> `Nasional`, `mengumumkan`). A repeat (`kata- kata`) stays reduplication,
  a spaced dash (`sekunder - pertanian`) is not a break because the hyphen is unattached, and digits on the left
  (`1990- an`) are left alone. Joined without the hyphen: on HistoriKorpus (5,383 paired OCR/ground-truth newspaper
  excerpts, CC BY 4.0, doi:10.17632/b6p3jgdx83.2) that scored WER 35.06% -> 30.22%, CER 9.01% -> 8.64%, against
  36.54% keeping the hyphen. The cost is a real compound broken at a line end (`sosial-` + `ekonomi`) losing its
  hyphen. The same function cuts the full-text chunks, so a change here needs a full-text reindex as well as the
  corpus rebuild (`ANALYSIS_VERSION` 10)
- Rebuild speed (measured 2026-11-24, 8 cores, OCR job running alongside): `build_corpus()` feeds `CorpusBuilder.add_many()`
  in batches of up to 64 documents or 48M characters. Tokenizing (HTML -> blocks -> sentences -> folded tokens, the pure
  part) runs on a rayon pool of at most 6 threads, always leaving one core for the web loop; counting stays serial and in
  input order, because vocabulary ids and the n-gram tables' singleton drops depend on order. Output is bit-identical
  to a serial `add()` loop (digest of `result()`, `book_text()` and `author_text()` equal over 19,378 documents, and a
  `cargo test` covers it). Corpus rebuild 175 s -> 91 s. Where `add()` spends its time (3,946 documents): tokenizing
  ~55%, n-gram counting ~35% (bigrams and trigrams hash into shared tables, so it is not parallelised), vocabulary
  interning ~8%. ASCII tokens are lower-cased bytewise instead of through Unicode case folding (identical for ASCII).
  The old Manticore full-text reindex gave the `TaskFulltextIndex` writer pool its numbers (1 writer 2,087 chunks/s,
  4 writers 3,336, 8 writers 3,434 on a populated table); the Luxir migration (2026-12-22) keeps 4 writers and locks
  per book, and the same 1.64M-chunk index builds in 55 s. Luxir merges segments in the background
  - Sentence tone ("Nada kalimat (model)"): a multilingual transformer reads a
  sample of the book's sentences, so it works for every language in the library and is not fooled by context-free
  words. Model `Horizon-Labs/multilingual-sentiment-small` (Apache-2.0, ModernBERT-small, 3-way negative/neutral/
  positive); int8 ONNX file taken from the model repo (`onnx/model_quantized.onnx`, 268 MB) in the Dockerfile's
  `models` stage, SHA-256 pinned, into `cps/sentiment_model/` (git-ignored). Runs on ONNX Runtime through the `ort`
  crate (`2.0.0-rc.15`, `load-dynamic`: the crate loads `libonnxruntime.so` from `ORT_DYLIB_PATH`, copied out of the
  `onnxruntime` wheel in the `models` stage) and the `tokenizers` crate, from `rust/taratsa_text/src/onnx.rs`
  (shared engine, batches sentences by length) and `classifier.rs`. The scoring pipeline itself (sampling, inference,
  emotion routing and ranking, calibration, the store file) is `rust/taratsa_text/src/tone.rs` (`ToneScorer`, ported
  from Python 2026-11-30); the Python seam `cps/sentiment_store.py` only reads the OCR cache, points the models at
  their files and walks the books, and `cps/sentiment.py` is gone. Checked at port time: 35 books re-scored into a copy
  of the live store came out record-identical (mean, share, sentences, emotions, score), and `score_books` ran end to end
  on the new `ToneScorer` with the real models. Replaced candle after measuring on 96 real book sentences: candle
  fp32 3.9-6.0 sentences/s, ONNX Runtime int8 23.4/s on 4 threads (11.6/s on 1), 99.0% label agreement, mean
  probability difference 0.0026, per-sentence polarity correlation 0.9995. `SENTIMENT_THREADS` (default 4) sets the
  intra-op threads. Measured on 400 human-labelled NusaX sentences per language:
  81.8 macro-F1 Indonesian, 82.6 English; on Indonesian rewritten to Van Ophuijsen spelling 76.2. NusaX is review
  text, so these are direction, not book-level accuracy; no human-labelled sentences from this library were scored.
- Old-spelling normalisation: `rust/taratsa_text/src/orthography.rs` (rules), applied while sampling
  (`classifier::sample_sentences`).
  Rules `dj->j tj->c nj->ny sj->sy ch->kh oe->u j->y`, order significant (`dj` before `j`). The system is detected per
  document (share of `dj`/`tj` tokens >= 0.4% -> Van Ophuijsen; else `oe` >= 0.2% -> Soewandi: `oe` only; else modern:
  nothing changes), so modern books are never rewritten. Derived and tested on DOIL (`doi:10.5334/johd.564`, CC BY
  4.0): rules picked on half of the 44 pre-1972 works; exact match against its human `standardized_eyd` column on the
  other half 72.1% -> 98.0%, and over all 58 works with the detector 78.7% -> 98.0% (Van Ophuijsen 65.0% -> 97.3%,
  Soewandi 82.4% -> 98.2%, modern 98.7% unchanged). Remaining errors are almost all `j->y` where `j` is right
  (`saja`, `menjadi`, `wajan`); a word list would fix them
- Sentence tone data flow: admin button "Compute Sentence Tone Now" (`POST /sentiment/run`) queues
  `TaskSentenceTone` (`cps/tasks/sentiment.py`); ~1.2M sentences for ~20.7k books (60 sampled sentences each,
  sequential: throughput is flat across threads at the measured ~6 sentences/s fp32) - about two days of CPU. The task writes the
  file incrementally every few batches, and the first full pass is run as a separate process so the worker queue (OCR,
  duplicates, full text) is not held for days. It writes `<OCR_CACHE_DIR>/../analysis/sentiment_sentences.json`
  (`{version, built_at, model, books: {id: {score, positive_share, sentences}}}`, version =
  `SENTENCE_TONE_VERSION` in `rust/taratsa_text/src/constants.rs`, not `ANALYSIS_VERSION`; `seed.ts` regex-reads it
  there). The task sets `progress` per book and its message reads "Scoring sentence tone: N of M books", because the
  store is only rewritten every 200 books; before 2026-11-30 it stayed at 0% for the whole multi-day pass. Sampling is
  deterministic per book (the 60
  sentences with the smallest hash of book id and index), so a rerun scores the same sentences. `score` = mean
  (positive probability - negative probability) over the sample, calibrated across the library (shift so the median
  book is 0, scale so the middle half reaches about +-0.25, clip +-1, scale capped at 4). `positive_share` = share of
  non-neutral sentences called positive, `null` below 30 sentences. The page shows "cenderung positif" from +0.25,
  "cenderung negatif" at or below -0.25, otherwise "berimbang". `seed.ts` (`loadSentenceTone()`) merges the record
  into `books/<id>.json` as `text.tone`; a missing or version-mismatched file means no line, never a stale one.
  Re-run the task and then `./build-frontend.sh` to publish new tone numbers
- **A book can have `text` with only `tone`** (2026-11-28 500 on `/book/<slug>/`): `seed.ts` builds `text` from the corpus
  profile AND the tone record, so a book scored by the classifier but not yet in the corpus rebuild (630 books on that
  day, mostly the recent `YPKP 1965` and similar uploads, e.g. ids 21712-21722 and 8842) gets `text = {tone}` with no `top`, `distinct`,
  `phrases`, `words` or `similar`. The book page read `text.top.length` and threw, so every one of those pages
  answered 500 (Astro log: `undefined is not an object (evaluating 'text.top.length')`) while Caddy logged an empty 500.
  Every `BookText` field except `tone` is now optional in `types.ts` and the page reads the lists through `?? []`. Checked
  on a throwaway image: all 630 tone-only books answer 200 (the running image: 500 for 40 of 40 sampled), and 258 normal
  pages are byte-identical to the running image. Any NEW use of the corpus fields on the book page must tolerate a
  `text` without them; a corpus rebuild (Compute Text Analysis Now) + `./build-frontend.sh` gives these books the full block.
  LIVE 2026-11-28 02:37 UTC as image `pustaka-astro:local` (the tested `pustaka-astro:fix-tone-only`; rollback
  `pustaka-astro:pre-tone-only-fix`), deployed on its own with `docker compose up -d --no-build --no-deps astro-frontend`
  so no other uncommitted frontend change shipped. The target URL answers 200; 120 random tone-only books answer 200 from
  the origin. A recreate of the Astro container gives about a second of 502 on `/book/<slug>/` (two seen)
- Model emotions ("Emosi dominan (model)"): one RoBERTa per language, both MIT. Neither repo ships ONNX, so the Dockerfile's `models` stage (Python 3.12, torch 2.15,
  transformers 4.57.1, onnx 1.23.2, onnxruntime 1.32.0; `docker/export_emotion_onnx.py`) exports each checkpoint and
  dynamically quantizes it to int8 (125 MB instead of 480 MB); the export is deterministic (two runs, same SHA-256)
  and every resulting file is pinned, so a tool upgrade fails the build instead of moving every book's emotions. Int8
  costs 0.3-1.0 macro-F1 and runs 2.3-2.6x faster: Indonesian EmoT 72.1 -> 71.8 (46.0 vs 17.6 sentences/s on 4
  threads), English GoEmotions 75.4 -> 74.4 on 800 sentences (92.0 vs 39.3/s). Fp32 results: candle (which has no
  `roberta` module but loads these via its `xlm_roberta` one) matched torch on 96 sentences at 100% label agreement.
  Models: Indonesian: `StevenLimcorn/indonesian-roberta-base-emotion-classifier` (EmoT 5 labels), 72.1 macro-F1 /
  71.8 accuracy on the EmoT test set; English: `SamLowe/roberta-base-go_emotions` (GoEmotions 28 labels), 79.1 / 84.2
  on the single-label GoEmotions test set under a coarse 5-way mapping. Rejected after measuring: one multilingual
  model (`tabularisai/multilingual-emotion-classification`, XLM-R) 59.4 Indonesian / 43.6 English, and
  `Aardiiiiy/EmoSense-ID` (BERT, Plutchik 8) 46.3 Indonesian. Routing: Calibre tag `eng` -> English model, `ind`/`msa`
  -> Indonesian, untagged decided on function words in the sampled sentences (English only if >1.5x Indonesian); no
  other language gets model emotions. The model reads the first 40 sentences of the tone sample (same deterministic
  sample), stores its top three labels with shares of the non-neutral labels as `tone.emotions` plus
  `tone.emotion_language`; "neutral" is dropped. The page maps both label sets to Indonesian names. Costs ~2x the tone
  pass; on ONNX the library run takes about a day and a half (see below). Sentence emotion accuracy is measured on tweets/reviews, not book
  prose
- Storage: `<OCR_CACHE_DIR>/../analysis/corpus.json` (`/config/ocr-cache/analysis`), rebuilt as a whole, never
  patched. The supported analysis window is `MIN_SUPPORTED_ANALYSIS_VERSION` (13) through `ANALYSIS_VERSION` (15): v13-v14 results remain readable, with legacy lexicon fields removed during seeding. Unsupported versions are ignored.
  Adding optional metrics does not require redoing expensive OCR, entities, or sentence tone.
- **Scan ordering**: OCR, entity, and sentence-tone scans handle books without results first, stale results next,
  then current results, with descending book ID within each group. OCR freshness follows its exact file/cache key;
  entity freshness follows its model version and OCR-text fingerprint; sentence tone follows its own store version
  (it has no text fingerprint). Whole-library entity/tone passes skip current results; explicit per-book requests
  still rescore. Paused runs retain their ordered list and checkpoint position. OCR retains its per-file cache writes,
  and entities/tone retain their existing periodic and pause/cancel checkpoints.
  Corpus inputs without a previous book profile come first, profiles from another `ANALYSIS_VERSION` next, and
  current-version profiles last, but all cached inputs still participate: corpus-wide frequencies, rankings,
  similarity and trends cannot be updated by skipping previously analysed books. A corpus rebuild writes all three
  files only after the pass, so an interrupted rebuild repeats aggregation, but per-book token caches written during
  tokenization let it resume without re-tokenizing those books. OCR/entity/tone keep their own per-book checkpoints.
- **Analysis snapshot compatibility after removing lexicon tone**: the writer is `ANALYSIS_VERSION` 15. The seed accepts v13-v15 profiles, strips obsolete lexicon `sentiment`, and preserves transformer `tone` and model-emotion fields.
- **Incremental corpus rebuild (2026-12-18)**: `analysis_job::build_corpus` keeps one binary tokenization cache per
  book at `<OCR_CACHE_DIR>/../analysis/token-cache/<OCR source stem>.tok`, keyed by the exact OCR cache source identity
  (`ocr_status::CacheKey`/`cache_file_name`: book id, format, name, size, mtime, `CACHE_VERSION`) plus
  `TOKEN_CACHE_VERSION` in the payload. `rust/taratsa_text/src/token_cache.rs` stores a compact `Tokenized` (magic,
  version, spelling, paragraph/character counts, per-book vocabulary strings and varint token ids) with magic/version
  and every length/index/UTF-8 bound validated on decode; files are written through a temporary file and rename, and
  write failures are logged once and do not fail the rebuild. Both the normal pass and the dated word-trends pass
  decode valid token caches instead of parsing OCR JSON or re-tokenizing; only cache misses (missing, corrupt,
  truncated, version-mismatched or stale source) parse the OCR cache and tokenize on the Builder pool in batches, and
  newly tokenized caches are written before aggregation so an interrupted rebuild resumes tokenization. After a
  successful build `<analysis>/corpus_inputs.json` records `analysis_version`, `token_cache_version`, `documents` and
  the ordered entries (`id`, `format`, `path`, `name`, `authors`, `languages`, reliable `year`, and `ocr_source` cache
  filename or null). Before rebuilding the manifest is compared with the current inputs; if identical and all three
  outputs parse with the current `ANALYSIS_VERSION`, the rebuild is skipped and the stored document count returned
  (no tokenization or aggregation). Any metadata/author/language/year/source change, version difference, or
  missing/corrupt manifest or output forces a rebuild. Stale `.tok` files not referenced by current inputs are pruned
  best effort after a successful build. Bump `TOKEN_CACHE_VERSION` for tokenizer, `text_html` or binary-layout
  changes; bump `ANALYSIS_VERSION` as well when stored statistics change (the output/manifest version gate forces the
  one-time rebuild). Disk tradeoff: the cache duplicates tokenized text beside the OCR JSON; on a 200-book ready-OCR
  sample it was 36% of the OCR JSON size (10.5 KB/book average, ~0.3 GB scaled to 29,309 books). This is not
  incremental aggregation: corpus-wide frequencies, n-gram tables, similarity, author clouds and trends still read
  every cached input, so only retokenization and unchanged no-op rebuilds are skipped. Synthetic release measurement
  (400 books, 20.8M chars, 2.55 MB token cache): cold 0.65-0.68 s, token-cache hit 0.46-0.48 s, unchanged skip 9 ms.
- **OCR statistics on `/data`** ("Kecepatan OCR" panel, `CorpusAnalysis.astro`): the
  corpus rebuild adds an `ocr` object to `corpus.json`'s `result` (`rust/backend/src/ocr_stats.rs`, attached in
  `analysis_job::build_corpus`, NOT by the pure `taratsa_text::Builder`). It is public and part of the same file, so it
  refreshes only with "Compute Text Analysis Now". It does not change `ANALYSIS_VERSION`: a corpus file without `ocr`
  simply shows no panel.
  - **From the cache** (PDF only; an EPUB's "processing time" is a local parse and says nothing about OCR): every
    `ready` PDF's `processing_time_ms`, `page_count` and `pages_routed_to_ocr` give documents, pages, OCR vs text-layer
    pages, server hours, pages/s (p10 / median / p90 per document, and a pooled "overall" rate that weights thick files
    more) and seconds per document. A PDF that only had a text layer has no OCR pages and is left out of the speed
    figures. The per-day series uses the cache file's mtime, which a re-OCR overwrites, so it means "texts last written
    that day", not an exact history; a day with no new text is simply absent
  - **From the attempt log** `<OCR_CACHE_DIR>/../analysis/ocr_attempts.jsonl` (append-only, one JSON object per line:
    `at, book, format, outcome, [pages, ocr_pages, server_ms], wall_ms, [reason]`). `extract_book_ocr()` appends one
    line for every real extraction (not a cache hit and not a `NotReady` refusal), including failures: `unavailable` (a
    server or file problem, retried by the next scan), `no_text`, `not_found`. The cache cannot hold those, because a
    failed attempt writes no file, and `wall_ms` includes upload and queue time, unlike the OCR server's own clock. The
    page groups the reasons into a few causes (`reason_group`), so no host or path is shown. A failed write is logged and
    never fails the extraction. The log starts when this ships: the page says "Percobaan sejak <date>" and the failure
    rate before that is unknown (the 2026-12-05/06 scan skipped hundreds of books with "TurboOCR request failed" that
    only exist in the container log)
  - Measured on the real cache 2026-12-06 (read-only): 10,295 PDFs, 779,257 pages, 428,544 of them OCR'd, ~58 server
    hours; 2.15 pages/s overall, median 1.5 pages/s per document (p10 0.25, p90 3.78), 9 s median and 48.9 s p90 per
    document, ~47 s per 100 pages. `summarize()` reads all ~26,000 cache files (13 s on this host), so it runs only in
    the corpus rebuild, never on a request. The attempts block of the checked page was made-up test data; the real log
    was empty
- Book page "Tentang teks" block (`pages/book/[id]/index.astro`, styles in `book.css`, replaced the word cloud): the
  corpus rebuild also writes `analysis/book_text.json` (`{version, built_at, books: {id: profile}}`; per-book data, so
  it is a separate file from the public `corpus.json` and has no API route). `seed.ts` (`loadAnalysis()`) merges the
  profile into `src/data/books/<id>.json` as `text` (type `BookText`); a file outside the supported analysis version
  window is ignored. Profile = `words` (tokens), `longer_than` (% of the library's books with fewer
  words), `spelling` (optional, see above), `top` (12 most FREQUENT non-stopwords), `distinct` (12 by count x log(books / books using the word): frequent
  here, rare elsewhere; needs the final document frequencies, so `CorpusBuilder.book_text()` runs after the last
  `add`) and `phrases` (up to 8 bigrams/trigrams seen >= 3 times; a trigram weighs 1.5x a bigram and a phrase
  contained in a better one is dropped). Words need >= `CLOUD_MIN_LENGTH` letters, a count >= `BOOK_WORD_MIN_COUNT`
  and no stopword; a list shorter than its `*_MIN_SHOWN` is empty and the page hides it (a leaflet still shows the facts
  line). Only the top `BOOK_CANDIDATES` words of a book are scored for `distinct` (150 matched the full ranking in
  99.8% of 900 books). Reading time = words / 200 per minute. Repeated page headers show up as phrases. New OCR text
  appears only after the next corpus rebuild + `./build-frontend.sh`; changing a rule -> bump `ANALYSIS_VERSION`
- Entity mentions (`text.entities`, optional; book page "Tentang teks"): a real NER model, not a lexicon, and a
  **separate explicit job** (`POST /admin/entities/run`, Caddy-reachable through `/admin*`; the unprefixed alias is also served, dashboard "Extract entity mentions"),
  `rust/backend/src/entity_job.rs` + `rust/taratsa_text/src/entities.rs`. It is NOT part of the corpus rebuild: it
  writes its own `analysis/entities.json` store (`{version: ENTITY_VERSION, built_at, books: {id: {person: [...],
  location: [...], organization: [...], event: [...], law: [...], year: [...]}}, sources: {id: sha256(ocr markup)}}`)
  and leaves `corpus.json`/`book_text.json`/`ANALYSIS_VERSION` untouched; the frontend seed merges a stored book's
  `books[id]` object into `text.entities`, ignores `sources`, and accepts a store of `ENTITY_VERSION` or older
  (`storeIsUsable` in `scripts/entity-index.ts`): bumping the version must not blank the entity lists on book pages for
  the days a full re-extraction takes; an older store's missing categories stay empty and the seed warns. A store NEWER
  than the seed understands is refused. `ENTITY_VERSION` 5
  (2026-12-08) added `event` (`EVT`), `law` (`LAW`) and `year`: a date span (`DAT`) contributes only the four-digit
  years inside it (1500-2099, digits must stand alone, so "125-135" and "19651966" are not years), shown as strings so
  they never print as "1.965"; years sort chronologically on the page. A model span that names a gazetteer entry is
  still retyped by the reference, so the model's frequent "Indonesia" as `EVT` is counted as a place. A name that opens
  a bracket it never closes ("Statuta Roma (2000") is cut at the bracket. **The remote service must be rebuilt and
  redeployed before a v5 run**: a service built before this sends only person/location/organization, which the app
  accepts, but then no event, law or year is ever found (see `ner_http.rs`). A single book can be refreshed
  on demand with `POST /admin/entities/book/<id>` (hidden task; it REPROCESSES the book even when the store already
  holds it, unlike a full run, which skips records whose OCR fingerprint is unchanged). The full job is cancellable,
  pausable and resumable: it reprocesses a book when its current cached OCR markup fingerprint differs from
  `sources[id]`, skips only matching records at `ENTITY_VERSION` (1), checkpoints every `ENTITY_WRITE_EVERY` (50)
  books and on pause/cancel/error, so a re-OCR is picked up and a re-triggered run continues. Model
  `cahya/bert-base-indonesian-NER` (MIT, 19 Indonesian NER Grit tags) via the int8 ONNX conversion pinned in the
  Dockerfile `models` stage (`hathappend/...` artifacts by SHA-256, 110 MB; `NER_MODEL_ROOT`, default
  `<SENTIMENT_MODEL_ROOT>/ner`) and ONNX Runtime. EVERY sentence of 40-600 chars of the book goes through the model (version 6,
  2026-12-09; versions 1-5 read a deterministic sample of 120, which left a long book's lists to a ~10% slice and missed
  names a book mentions once or twice; a book over 120 such sentences is 36% of the library, p90 about 1,100, the longest
  tens of thousands). Pieces under 40 chars (page references, running heads, bibliography fragments, ~10% of the
  characters) and over 600 (~1.5%) are not read; `PER` -> `person`, `GPE`/`LOC`/`FAC` -> `location`, `ORG`/`NOR` ->
  `organization`, other tags dropped. Names keep OCR/case surface form; case/whitespace variants merge,
  all-lowercase spans and generic nouns (`pemerintah`, `polisi`, ...) are dropped. Arrays are `[display_name,
  mention_count]`, sorted by count then name, at most `ENTITY_MAX_NAMES` (10) per category, names from
  `ENTITY_MIN_MENTIONS` (2) mentions; counts are mentions in the book's text as the model read it (`ENTITY_VERSION` 6;
  an older store's counts are sampled and not comparable with these). A missing model fails this
  explicit job with a clear error and cannot affect the corpus. Measured on real cached Indonesian books in the Rust
  pipeline: 3-4 s per 120-sentence book on 4 threads in the deployed image (host bench ~1.7 s), so the ~25.8k-book
  library was roughly a day for the explicit job with the local CPU model and a 120-sentence sample. A built-in gazetteer of 11,863 names from the Pustaka Langka index
  (`https://langka.logosid.app`, people/organisations/places; the site's Content-Signal is `use=reference, ai-train=no`,
  so it is used only to match and type names, never for training) is embedded as
  `rust/taratsa_text/src/entities_gazetteer.tsv`: a known name is typed and spelled by the reference and a known
  name the model missed is counted from the same sampled sentences, except spans the model already reported. Matching
  is case-folded, punctuation-stripped and old-spelling-folded (`oe->u dj->j tj->c nj->ny sj->sy ch->kh`, not `j->y`),
  so "Soekarno" merges with the reference's "Sukarno"; a one-word match needs at least `ENTITY_GAZETTEER_MIN_DOCUMENTS`
  (5) index documents and is never a stopword, else sentence-initial words inflate counts. On the same 10 books the
  gazetteer corrected types and raised recall (e.g. "Indonesia" 58 mentions in book 311 vs 18 model-only); its residual
  noise is the reference's own typing (Nasakom shown as an organisation) and OCR fragments the model still emits.
  An A/B against `treamyracle/indobert-ner-gold` (IndoBERT-large, 334M, MIT; self-reported F1 79.91 NER_UI / 70.21
  NER_UGM vs NusaBERT, nothing against this model) exported to int8 ONNX (335 MB) and run through the same Rust path
  on the same 10 books: 8.94 s/book vs 2.18 s/book (4.1x slower, so ~4 days for the library in the image) with
  comparable names (gazetteer-driven hits identical; it found Bedjo Untung / Bogor and dropped some noise, but lost
  Hatta/Kartini mentions). Not adopted; keep `cahya/bert-base-indonesian-NER` unless an accuracy study on labelled
  book OCR says otherwise.
  **Remote mode (2026-12-07)**: the model runs out of process on the TurboOCR host, like TurboOCR. `ner_server`
  (`rust/backend/src/bin/ner_server.rs`, `ner_http.rs`) serves `POST /v1/ner`
  (`{"sentences":[...]}` -> `{"mentions":[[{"start","end","category"}]]}`; at most 256 sentences / 1 MB; 400 invalid, 503
  without a model, 500 inference). The entity job calls it at `NER_URL`, one request per book, 300 s timeout, and
  checkpoints finished books before a failure; the gazetteer and the aggregation stay in the app
  (`entities::spans` + `entities::summarize`), so any model with the same contract can be swapped without touching the
  app. **`NER_URL` is required** (2026-12-08): production's `.env` sets `http://100.73.167.16:8085` and
  `docker-compose.yml` refuses to start without it. The compose `ner` service was removed; the app image still bakes in
  the old int8 `cahya` model and ONNX Runtime, which an unset `NER_URL` would silently use and write a store of the
  wrong model, so the unset case is a startup error, not a fallback. `docker/Dockerfile.ner` is how the remote host's
  image is built (CUDA, `indobert-ner-gold`); it is not built or run on this host (no GPU). A queued one-book run
  (books 311, 492) against the remote service succeeded on a copy of the databases with no local model, from a build
  that downloaded nothing for NER (every `models` stage step cached).
  Change the rules/model -> bump `ENTITY_VERSION`, not `ANALYSIS_VERSION` (now 4: `indobert-ner-gold`; the data file is
  regenerated from the index's public lists, keeping only sane names >= 3 letters, <= 6 words, no OCR/unknown annotations).
  The v3 store written by `cahya` was copied to `analysis/entities.v3-cahya-2026-12-08.json` before the first v4 run.
- **Homepage ranking "Tokoh, organisasi, tempat, peristiwa, dan hukum" and the name pages** (2026-12-08,
  `components/EntityRanking.astro`, below "Daftar Terbaru"): the ten most mentioned people, organisations, places,
  events, laws and years across the books the entity job has processed. `seed.ts` writes `src/data/entity-index.json`
  and `src/data/entity-pages.json` through `scripts/entity-index.ts` (`buildEntityIndex`, tested in
  `entity-index.test.ts`); the shared `scripts/slug.ts` is the one slug implementation (book and name URLs).
  Index rows are `[name, mentions, books, slug]`: `mentions` SUMS each book's count (whole text as the model read it, from
  `ENTITY_VERSION` 6; a store of version 1-5 holds sampled counts), so it is not a plain string count (OCR damage, old and new
  spellings); `books` is how many books list
  the name. A name must be listed by at least `ENTITY_MIN_BOOKS` (2) books, so one OCR-heavy book cannot top the library
  and every link from a book page has a target. Names merge ignoring case and padding only: "Sukarno"/"Soekarno" and
  "Djakarta"/"Jakarta" stay separate rows (the Rust job already applies the gazetteer's spelling per name); the spelling
  shown is the variant with the most mentions, a capitalised one winning a close call ("Revolusi Indonesia", never
  "revolusi Indonesia" alone). Slugs are assigned per category in rank order, collisions get `-2`, `-3`.
  A column with no rows is not rendered, so a store written before `event`/`law`/`year` existed (v3, `cahya`) shows
  the old three lists unchanged; the year table is sorted chronologically, not by mentions. The page says the event,
  law and year lists are the roughest: a local probe (2,780 sentences from 160 books, `cahya`, confidence >= 0.55) found
  EVT mixing events with places and book titles, LAW mostly bare article numbers, and DAT usable only as the year
  inside a span; none of it is measured against labelled data.
- **Whole-text entity extraction (2026-12-09, `ENTITY_VERSION` 6; the first full run finished, 26,957 books)**: `entities::book_sentences()`
  returns every 40-600-character sentence in text order (the sampler and `ENTITY_SAMPLE` are gone). The job
  (`entity_job.rs`) gathers up to `WINDOW_BOOKS` (16) books or `WINDOW_SENTENCES` (4,096) sentences, and
  `Remote::spans_many` cuts each book into requests of at most 256 sentences and 900 kB (the service refuses more:
  `ner_http.rs` `MAX_SENTENCES`/`MAX_BYTES`) and sends them on `REQUEST_WORKERS` (8) threads; results are put back per book
  in request order, a failed request fails its book and stops new requests, the books before it in the window are stored and the
  run resumes at the failed one. Measured against `100.73.167.16:8085` on 2026-12-09: 1 request in flight 264
  sentences/s, 4 -> 701, 8 -> 772, 12 -> 775 (the GPU saturates near 8; a 20-sentence request costs ~430 ms, which is why a
  one-request-per-book loop was slow for short books). Three long real books ran through the Rust path (one book at a time,
  its own requests on the 8 threads) at 497-748 sentences/s (15,601 / 11,191 / 21,456 sentences in 31 / 19 / 29 s) and their lists changed
  from 1-6 sampled mentions to hundreds (book 6978: Nahdlatul Ulama 618, Wahid Hasyim 199). The library is ~10.3M
  sentences (estimated from 400 books: mean 400 a book, 6.7x the sampled 1.5M), so the full run is about 4-6 h at ~700
  sentences/s; it was NOT run when this was written. A store of version 5 stays readable by the seed (`storeIsUsable`) until the new
  run replaces it, but its counts and the new ones must never be mixed: the job starts over when the version differs, and its
  first checkpoint OVERWRITES `entities.json` with a v6 file that holds only the books done so far, so copy the v5 file aside first
  (`entities.v5-sampled-2026-12-09.json`) and do not reseed mid-run unless book pages losing their lists until the run ends is acceptable
- **Entity extraction statistics**: like OCR, the job logs one line per book it actually read to
  actually read to `<OCR_CACHE_DIR>/../analysis/entity_attempts.jsonl`
  (`{at, book, version, outcome, sentences, chars, requests, wall_ms[, reason]}`, `crate::entity_stats`); a book skipped
  because its stored record is current is not logged. `wall_ms` is the caller's span from a book's first request to its last
  answer (remote queue and network included), not GPU time. `analysis_job::build_corpus` attaches a summary as the `entities`
  object of `corpus.json` beside `ocr`: books, failed, sentences, million_chars, requests, per-book means,
  book_seconds_median/p90, busy_hours (sum of per-book spans, which on the parallel run exceeds the elapsed time, so it is NOT
  server time the way `ocr.busy_hours` is), sentences_per_second (sentences over that sum), failure causes (server unreachable /
  refused / unreadable / other) and a per-day series `[day, books, sentences, busy_hours]`. GPU utilisation on the NER host is not
  observable from this process and is deliberately not estimated. An `entities` key is absent until a run logs something.
  `/data` now shows the entity store's processed books, per-kind book/mention counts and (when
  `entity_attempts.jsonl` exists) the latest-per-book attempt summary from `collection-analytics.json`; the full
  duration/series summary object is still not rendered in a panel.

- **Entity directory (`/entitas/`, 2026-12-08; grid 2026-12-22)**: the page is a centered 72rem container whose six kind sections sit in a
  CSS grid (`repeat(auto-fit, minmax(min(100%, 21rem), 1fr))`: 3 columns at 1365 px, 2 at 820, 1 at 390; measured, no
  overflow, equal margins); intro text keeps a 46rem measure. Every homepage heading now has a one-line description
  (`.section-desc` in `pages/index.astro`; the entity columns reuse `ENTITY_KIND_HINTS`): add one to any new section.
  The kind pages (`/entitas/<jenis>/`) and name pages use the same centered 72rem container (2026-12-22): the kind list is a
  grid of cards ("<name>" over "<N> sebutan · <M> buku", read row by row in the chosen order, 4/2/1 columns at 1365/820/390
  px; the old 100-row table is gone) and a name page shows "Berkaitan dengan" and "Menurut dekade terbit" side by side as
  cards above a full-width book grid (6/4/2 columns).
  `pages/entitas/index.astro` lists the top 20 of each of the six kinds
  from `getEntityNames()` (`src/data`, built from `entity-pages.json`, so it covers every name with a page, not only the
  homepage ten), each linking to its name page, with "Semua N →" to the full list. `pages/entitas/[kind]/index.astro` is
  that full list, 100 names a page with `?page=N` (years chronological, the rest by mentions); an unknown kind is a 404.
  The homepage section links "Lihat semua entitas →" and each column title to its kind page. The top bar's Telusuri menu
  links `/entitas/` (after Bahasa). The Telusuri, Rak and Lainnya menus are `<details name="topnav-menu">` (opening one closes
  the others; Escape or a click elsewhere closes it) and a menu is marked when the page being read belongs to it.
  `/entitas/` and the six kind pages are indexable and in the sitemap; the individual name
  pages stay `noindex,follow` (see below).
- **Related names and decades (2026-12-18)**: `entity-index.ts` also exports `buildEntityRelated(entities, pages)`,
  which `seed.ts` writes to `src/data/entity-related.json` (`<category>/<slug>` -> up to 8
  `[category, slug, name, sharedBooks]` entries, sharedBooks >= 2, sorted sharedBooks desc/category/name). It keeps only
  edges touching the top 200 names per category (by books, mentions, name) to bound memory: top->non-top edges are
  omitted, so a top name lists only top neighbours while a smaller name can list top neighbours. The name page shows
  "Berkaitan dengan" links and "Menurut dekade terbit" bars from ALL its books with a reliable date (same 1800..2029
  buckets; note shows dated / total). Neither feature is indexable or in the sitemap beyond the existing noindex page.
- **Name pages (`/entitas/<jenis>/<slug>/`, 2026-12-08)**: `pages/entitas/[kind]/[slug].astro` renders one name from
  `entity-pages.json` (`<category>/<slug>` -> `{name, mentions, books: [[book id, mentions], ...]}`): the books whose
  sampled text the model found the name in, most mentioned first, 48 per page with `?page=N`. `jenis` is
  `tokoh|organisasi|tempat|peristiwa|hukum|tahun` (`utils/entities.ts`); an unknown kind or name is a 404. Every
  homepage name links there, and so does every book-page entity name that has a page (`entityPath()` in `src/data`,
  looked up by lower-case name, which matches the seed's merge). The pages are `noindex,follow` and NOT in the sitemap:
  11,750 of them exist (2026-12-08, 25,695-book store) and crawl budget/thin-page value has not been assessed; revisit
  that decision after search performance for the linked pages is known. The pages file is ~1.9 MB and baked into the
  image like the other snapshots; a reseed is required after each entity run.
  The seed rebuilds both files from a store of `ENTITY_VERSION` or older (a missing store keeps the previous files, so
  the section never goes blank while the job runs). The files carry `version`/`built_at`.
- "Buku serupa" (book page, below the article, rendered with `BookGrid`): `profile.similar` = up to 10 `[book id, score]`
  from `CorpusBuilder._similar_books()`: cosine similarity of tf-idf vectors over each book's `BOOK_CANDIDATES` words
  (weight `(1 + ln count) x ln(books / books using the word)`; words in more than `SIMILAR_MAX_DOCUMENT_SHARE` of the
  books are dropped). Scores below `SIMILAR_MIN_SCORE` (0.10) are not shown; scores at or above `SIMILAR_MAX_SCORE`
  (0.85) are other copies/editions of the same text and are skipped (25% of sampled books had one). At least
  `SIMILAR_BOOKS_MIN_SHOWN` matches or the section is hidden. Quality, measured on 400 books against Calibre
  categories: a neighbour at >= 0.10 shares a Kategori 37% of the time (random pair 3.7%), 54-66% above 0.30. It
  compares TEXT, so a different-language book or a book with little text matches poorly; the page resolves ids
  against `books.json`, so a removed book is dropped. Inverted index in the Rust extension; this pass is what made the
  old pure-Python `finish` step take about 4 min for the library
- Author page word cloud (`pages/author/[id].astro` page 1, `components/AuthorCloud.astro`): the corpus rebuild also writes
  `analysis/author_text.json` (`{version, built_at, authors: {id: {books, cloud: [[word, count, books_using]]}}}`);
  `seed.ts` (`loadAnalysis()`, shared with the book profiles) writes it to `src/data/author-text.json` (always written,
  `{}` when missing, so the page import stays valid), read through `authorText(id)` in `src/data/index.ts`.
  `rebuild_corpus()` passes each book's `(author id, name)` pairs to `CorpusBuilder.add()`. Built by
  `CorpusBuilder.author_text()`: sums the books' candidate words (top `BOOK_CANDIDATES` each) and ranks by summed count
  x ln(books / books using the word) (same "frequent here, rare elsewhere" idea as `distinct`), top `AUTHOR_WORDS` (40).
  Rules: the author needs >= `AUTHOR_MIN_BOOKS` (2) books with text; a word must occur in >= max(2,
  `AUTHOR_WORD_MIN_SHARE` = 25% of the author's books) of them, otherwise OCR debris of a few scans dominates (before the
  share rule "ber", "meng", "ter" were Pramoedya's whole cloud); the author's own name is dropped; fewer than
  `AUTHOR_WORDS_MIN_SHOWN` (12) words = no cloud and the section is hidden; placeholder authors (`AUTHOR_PLACEHOLDERS`:
  "Tidak diketahui", "Unknown", "Anonim", "dkk", ...) get none. Author pages 2+ show no cloud. A co-authored book counts
  for each of its authors. Changing a rule -> rebuild the corpus + `./build-frontend.sh`
- The corpus is built from the full cached texts, one document per book (EPUB wins over PDF). Word counts and
  document frequency are exact; the n-gram tables are capped at `MAX_NGRAM_ENTRIES` and flag `approximate_ngrams`
  when singletons had to be dropped. Takes ~1 minute and ~0.5 GB for ~1,000 books
- Word cloud (`cloud` in the corpus result, panel "Awan kata"): top `CLOUD_WORDS` words after dropping stopwords and words
  shorter than `CLOUD_MIN_LENGTH`. Stopwords = stopwords-iso (MIT) Indonesian + English + Dutch + a few old-spelling
  fragments, bundled as `rust/taratsa_text/src/text_analysis_stopwords.json`. Malay is left out on purpose: it contains content words
  ("orang", "rakyat", "negara"). The "Frekuensi kata" panel stays unfiltered. Change the list -> bump `ANALYSIS_VERSION`
- N-grams use the same stopword list, applied to the EDGES only (`_ngrams()` in `cps/text_analysis.py`): a bigram/trigram
  is counted only when its first and last word are not stopwords and are at least `CLOUD_MIN_LENGTH` letters. Stopwords
  inside a trigram stay ("hak asasi manusia", "sumber daya alam"). Filtering happens at counting time, so the
  `MAX_NGRAM_ENTRIES` table holds content phrases only. Before version 3, 26 of the top 30 bigrams and 15 of the top
  30 trigrams were all-stopword ("of the", "di dalam", "oleh karena itu")
- Nothing computes on a request: `GET /api/analysis/corpus` (public, no per-book data) answers 200 with the stored
  result or 202 `{"state":"pending"}`, and `/data` then shows a notice instead of the panels
- Rebuild triggers: the end of a full scheduled OCR scan (`tasks/ocr_scan.py`) and the admin button "Compute Text
  Analysis Now" (`POST /analysis/run`). On-demand reader OCR does not rebuild it, so `/data` can lag behind until
  the next run
- PDFs without cached OCR text are left out (no GPU work is queued); ~6,000 of ~7,100 books are in that state

### Backend architecture (Rust)
- `rust/backend` (axum + tokio + rusqlite) is the only backend; every route goes there. Names like `@flask` in the
  host Caddyfile are historical. Routes, env vars and tests: `rust/backend/README.md`.
- **Builder:** `Dockerfile` touches `rust` sources before Cargo because `target/` is a BuildKit cache mount; stale
  timestamps would ship an old binary (2026-12-07: an image answered 404 on `/entities/run`). Verify a deploy by
  curling a route the change added, not by the image tag. `ENV CARGO_INCREMENTAL=1` on the builder (2026-12-15):
  Cargo timing showed `taratsa_backend` (71.8 s of a warm build) is the bottleneck; incremental compilation gave
  28.3 s against 122 s for a one-line edit even with the `touch` step (all three local crates rebuilt), and reduced
  frontend 28.8 -> 3.4 s / codegen 37.8 -> 17.3 s in Cargo's report. Whole `docker buildx build` wall 2m48s -> 1m34s;
  first build 134 s; binary +1.27 MB; ~380 MB target cache. Runtime on copies of both DBs (7 OPDS/OAI paths, 420
  requests, 2 alternating runs each): identical response sizes, no regression (CPU 9.89/9.71 s vs 9.43/8.77 s, RSS
  ~35 MB). Quick, one-line restore is deleting the ENV line.
- **Writes:** Rust owns app.db init and the writes for downloads, auth/session/recovery state, book manager
  delete/merge/archive, settings and webhook uploads; Calibre's schema and password hashes are never altered.
  Settings are re-read from app.db at most once per second. app.db runs in WAL mode (`appdb_init::ensure_wal`), so
  reads do not block writers.
- **Signed URLs:** `signing.rs` and `frontend/scripts/seed.ts` must agree byte-for-byte (`last_modified` as UTC plus
  `uncompressed_size`); the sitemap, the `rel="canonical"` header and the served bytes all depend on it.
- **`/files` metadata embedding:** the embedded copy is cached per immutable `(book, version, format)` in
  `CACHE_DIRECTORY/exports` (`EXPORT_CACHE_MB`, default 2048; oldest evicted first). The first request exports with
  `calibredb` (bounded by `MAX_EXPORTS`, 5 min timeout, ~6 s lock retries); later requests stream the cached copy.
  A still-busy library answers 503 — never stored bytes under a signed URL; other export failures serve the stored
  file. Crawler UAs (Googlebot, Bingbot, AI bots) skip the export and get stored bytes with `private, no-store`; the
  stable `/files/<id>/<fmt>` URL also serves stored bytes and is the canonical for both shapes.
- **Readers:** `/read/<id>/pdf` (pdf.js 6.5.438), Readium manifests/members, the EPUB shell and `/api/read/<id>/ocr*`
  are Rust; `read.html` is compiled into the binary, so edit + rebuild. The locale table (`locale_table.txt`, from
  `tools/gen_locale_table.py`) maps `Accept-Language` to a catalog; rerun it when translations change. Astro calls
  `BACKEND_URL=...:8084`.
- **Covers:** covers, thumbnails and placeholder cards are Rust and share the cache layout. Google Drive libraries and
  kepub-with-metadata answer 501 on purpose.
- **Errors:** 404/500 carry `no-store, no-cache, must-revalidate` + `Cloudflare-CDN-Cache-Control: no-store`.
- **The image is compiled with Forge (2026-12-21)**: the `Dockerfile` builder installs https://github.com/0xtlt/forge
  (`FORGE_VERSION`, v0.2.3, SHA-256 checked by its installer) and runs `forge build --release --locked` instead of
  `cargo build`; the builder is `rust:1.100.1-trixie` now because the forge binary needs glibc 2.38 (bookworm has 2.36).
  `~/.forge/store` is a BuildKit cache mount beside the registry and target dir. Measured in identical 4-CPU
  `rust:1.100.1-trixie` containers, backend only: cold build forge **5m29s** against Cargo **7m13s** (peak RSS 2.19 against
  1.81 GB), one-line edit **47 s against 2m18s**, `taratsa_backend` **34.5 MB against 43.9 MB**; `cargo test --lib` and
  `forge test --lib` both 396 passed, 2 ignored. No `forge: warning:` fallback line appeared, so every crate was compiled by
  Forge. In the image the build took 3m09s and the binary is 43.8 MB (the image build is not a cold store-less build, and
  the cache mounts persist). Smoke checks on the live container: `/`, `/search/`, `/opds`, `/opds/new`, `/healthz/live`,
  covers. NOT checked: performance of the Forge-generated code at run time under production load (the vendor reports
  -21% to -28% run time on its own benchmarks, not measured here), and the Rust test suite beyond `--lib`. Rollback image:
  `calibre-web:pre-forge-20261221`; or revert the two Dockerfile hunks (the `FROM` line and the `forge build` step).
  The `rforge`/`FORGE_BIN_NAME` alias is for hosts that also have Foundry; the image has no Foundry.
- **Checks:** `cargo fmt --check && cargo clippy --release --all-targets && cargo test --release` in `rust/backend`.
- **Fast dev loop (decided 2026-12-20)**: while editing, do NOT use `--release` for tests that do not need it: run the
  one test target in the dev profile (`cargo test --test gallery_seo`, `cargo check --lib`). Use `--release` only for the
  full pre-deploy run above and for anything that measures speed. In `frontend/` run `bun test` (about 7 s) after a
  change; run `bun run check` (`astro check`, about 51 s) ONLY when an `.astro` file or a shared type changed, and always
  once before a commit that touches them. Photo scans, OCR and other background jobs on the host share 8 cores with
  builds (measured load 31-39 during a scan): stop them before timing a build.
- **Allocator arenas** (2026-12-13): `docker-compose.yml` sets `MALLOC_ARENA_MAX=2` for the backend. glibc keeps one
  malloc arena per thread, and the tokio workers plus `spawn_blocking` threads left ~30 MB of freed memory resident.
  Same 1,200-request OPDS/OAI/search mix on copies of the databases: RSS 57-67 MB (default) vs 30 MB (2 arenas) vs
  34 MB (jemalloc). dhat showed under 2 MB of live Rust heap at peak, so this is allocator slack, not a leak; jemalloc
  would be a new dependency for the same result. The 259 MB seen in production RSS includes uploads, thumbnails, OCR
  and downloads, which this mix did not exercise.
- **Read-only SQLite connections are reused** (2026-12-13, `settings::read_only_reader`): `perf record` showed
  `sqlite3ReadSchema` at 10-14% of CPU, because almost every request opened a fresh `metadata.db`/`app.db` connection
  and re-parsed the schema (`open_read_only` has ~54 call sites). `load_guest_access` (the anonymous visitor; a
  signed-in `load_access` still opens per call) and the ordinary
  OPDS book/element feeds now check out a bounded (16 idle) exclusive connection keyed by path plus device/inode, so a
  file replaced at the same path (atomic rename) is never served from the old descriptor. A handle is returned only
  after a SUCCESSFUL use, in autocommit, with the file identity unchanged; errors, panics, an open transaction and
  `Feed::Search` (which registers a connection-local `lower()`) discard it. Access is still read fresh on every
  request (a revocation applies to the next one) and SQLite itself sees external commits, WAL included. The other call
  sites still open per call; move one only with a test that proves freshness. Tests: `settings::reader_tests`.
  Not exercised: Calibre schema changes under a live pool beyond the unit test, and a real Calibre writer.
- **Profiling this backend** (2026-12-13): `perf record -F 999 -g -p <pid>` works unprivileged only with
  `kernel.perf_event_paranoid=1`. Build a scratch copy with `CARGO_PROFILE_RELEASE_DEBUG=line-tables-only`,
  `CARGO_PROFILE_RELEASE_STRIP=none` and `RUSTFLAGS="-C force-frame-pointers=yes"` in its own `CARGO_TARGET_DIR`; never
  profile against `library/` or the live `app.db` (use copies, and delete them: `app.db` holds password hashes).
  dhat sees only Rust allocations, not SQLite's C `malloc`. Production traffic is ~77% bots, ~22% book pages, ~13%
  reader/show, ~7% files/download and only ~2% OPDS (25-minute Caddy sample), so weight a synthetic mix accordingly.

### Admin UI
- Server-rendered Rust (askama templates in `rust/backend/templates`, styles in `frontend/public/static/plain.css`); the Flask
  plain UI and `cps/static` are gone. htmx is vendored and loaded only for signed-in users; the CSRF token is set
  once as `<body hx-headers='{"X-CSRFToken": ...}'>`.
- Polling/fragment convention: one partial is included by the full page and returned by the fragment route, so the
  first paint works without script; the fragment keeps the same login/role gate. `/duplicates/resolving` answers
  `HX-Refresh: true` when the task is gone; `/tasks/rows` polls every 5 s; cancel is admin-only + `hx-confirm`.
- `/admin` and `/admin/` send an admin to `/admin/view`, anonymous visitors to `/login`, other signed-in users to a
  role-limited page (Manage Books/Duplicates need edit; Tasks/Profile for everyone). Admin-only pages answer 403.
- Admin pages are `private, no-store` (+ `Cloudflare-CDN-Cache-Control: no-store`). The old host
  `old-pustaka.taratsa.id` 307s admin/login paths to the main host; Cloudflare may answer its own challenge (403
  `cf-mitigated: challenge`) before the origin.

- **Book manager** (`/admin/books`, nav "Manage Books", `edit` or `admin` role, 2026-11-28): a plain page for finding and
  fixing catalogue entries. The search box (`hx-trigger="input changed delay:300ms"`, `hx-sync` replaces an in-flight
  request) swaps `GET /admin/books/rows?q=&page=` into `#booklist`; a cell is a button that loads
  `/admin/books/<id>/<field>/edit` (a form), and `POST /admin/books/<id>/<field>` saves and returns the display cell.
  Fields: title, authors, tags (Categories), series, publishers, languages. Every save goes through the SAME
  `edit_book_param()` the legacy `/table` editor used (title/author folder renames, sort fields, `last_modified`) and
  `record_list_edit()` (audit entry + frontend rebuild trigger).
  A failure (invalid language, a folder that cannot be renamed) re-renders the form with the message and the database
  rolled back; a hostile value is escaped in the cell (checked with `<img onerror>`). The listing is newest first
  (`timestamp`), 60 per page (`config_books_per_page`); an unfiltered listing knows its total, a search only "more
  results follow". Only visible books can be edited (same `common_filters` as the lists), else 404. Checked on a copy of
  the library in the sandbox image (a title edit needs the book's folder and file to exist there, otherwise the rename
  fails and nothing is saved).
- **Bulk actions of the book manager** (same page, `POST /admin/books/bulk/preview` and `/bulk/run`): tick rows (a
  checkbox column, select-all for the page, a counter), then archive / unarchive / mark read / mark unread run at once,
  while "Set on selected" (authors, categories, series, publishers, languages), "Merge" and "Delete" first open a
  server-rendered confirm panel that lists the books and carries the validated ids. `/bulk/run` REFUSES set, merge and
  delete unless the form has `confirm=yes` (checked with a bare POST), so a stray request cannot delete anything.
  Merge and delete need `role_delete_books`; merge needs two or more books and a chosen "keep" book; at most
  `BULK_MAX_BOOKS` (200) ids per request; ids the user may not see are skipped and counted. Set goes through
  `edit_book_param()` (one commit per book, rolled back on any failure) and writes one audit entry per book; delete
  reuses `delete_book_from_table()` and audits each book; merge copies formats the kept book lacks and deletes a source
  ONLY if its copy succeeded (a missing file leaves that source alone and reports it). After a run the server sends
  `HX-Trigger: books-changed` and the list reloads on the same page and query. Ticks are gathered with `hx-include`,
  not a wrapping `<form>`, because the cell editors are forms and forms cannot nest. The legacy `/table` and its
  `/ajax/*selected*` endpoints were retired on 2026-11-30 (see below). Checked in the sandbox with copied files: mark read x3, set series on 2 books,
  clear it with an empty value, merge (formats copied, source folder removed, audit entry), delete (row, folder and
  audit entry gone), cancel leaves data untouched, merge of one book is refused. The merge failure path was run too: a
  source whose EPUB was missing answered with the file error, stayed in the library with both formats and wrote no
  merge audit entry. Roles were run as well: an edit-role user without the delete role sees no Merge/Delete buttons and
  gets "You are missing permissions to delete books" for a CONFIRMED delete, a confirmed merge and a delete preview; a
  user without the edit role gets 403 on the manager, rows, cell, save and bulk endpoints. A non-admin cannot cancel a
  task (403) but sees `/tasks` and `/tasks/rows`. Not checked: Google Drive libraries (merge answers "not supported")
  and a failing delete on a read-only folder.

### Authentication (login, 2FA, Turnstile)
- Rust owns `POST /login`, `/login/2fa` and the 2FA pages (`login.rs`, `twofa.rs`, `auth_page.rs`); a password alone
  cannot mint a session. LDAP/OAuth (`config_login_type != 0`) answer 501 `no-store`; the "Forgot password?" mail is
  retired (`forgot=forgot` answers 404); `/me` with LDAP/OAuth, reverse-proxy login or Kobo sync on is 501 too.
- **Two-step verification (TOTP + recovery codes)**: `user.twofa_secret` holds the base32 secret sealed with Fernet
  (the app's `.key`, byte-compatible with `cryptography.fernet`, so Python reads the same tokens), `user.twofa_recovery`
  a JSON array of SHA-256 digests of ten one-time codes, `user.twofa_last_step` the last accepted 30 s step (RFC 6238
  §5.2: a code cannot be replayed) and `user.twofa_enabled_at` the date. The columns are created by
  `authdb::ensure_schema()` at Rust startup (`ALTER TABLE user ADD COLUMN`, idempotent); Flask's ORM ignores them, so
  no Python schema change is involved. `totp-rs` (MIT) does RFC 6238: SHA-1, 6 digits, 30 s step, skew 1
- **Login flow**: `GET /login` renders the form and mints the anonymous session cookie holding `csrf_token` (Flask's
  own `URLSafeTimedSerializer`, salt `cookie-session`); `POST /login` checks `flask_wtf`'s CSRF (`wtf-csrf-token`,
  django-concat, 3600 s), Turnstile, then the werkzeug scrypt hash (`password.rs`; pbkdf2 hashes also verify), all on a
  blocking worker. Success writes the `user_session` revocation row Flask checks, sets the `session` cookie (with the
  retained `csrf_token`, as Flask's session dict keeps it) and, with "Remember me", a `remember_token`
  (`URLSafeSerializer`, salt `remember`, no timestamp). `_id` is `cps.cw_login._create_identifier`:
  `sha512(f"{X-Forwarded-For-first}|{User-Agent}")`, which is why Rust forwards the header unchanged
- **Second step**: an account with a secret gets a signed `pustaka_2fa` cookie (5 min, uid/remember/next, HMAC-SHA256)
  and `/login/2fa`; a valid TOTP step or one unused recovery code then mints the session. **The page offers both**
  (2026-11-30): the code form links to `/login/2fa?recovery=1` ("Gunakan kode pemulihan", a text field, not a numeric
  keypad) and back ("Gunakan kode dari aplikasi autentikator"); before this the recovery handler existed but nothing
  linked to it. A backup code is normalised (case, dashes, spaces) and works once. Rate limits live in process
  memory (`ratelimit.rs`): 3/minute and 40/day per username, 10/minute per address, 5/minute per second-factor attempt
- **Enrolment** is `/me/2fa` (`/me/2fa/start`, `/confirm`, `/disable`): it renders the QR (`totp-rs`'s `qrcodegen-image`)
  and the secret for manual entry, writes the secret only after a code proves the app holds it, and shows the ten
  recovery codes exactly once. A valid TOTP code OR an unused recovery code is required to disable (so a person who lost
  the app but kept a backup code can turn 2FA off and enrol again). Enabling and disabling write an `audit_log` row.
- The profile template (`rust/backend/templates/plain_user_edit.html`) links to it with a plain `<a href="/me/2fa">`.
- **Lost the app AND every code**: no web path, by design (a password-only reset would reopen the door 2FA closes). Run
  on the host, with shell access: `docker exec calibre-web-automated /usr/local/bin/taratsa_backend reset-2fa <username>`
  (case-insensitive; clears secret, codes and replay step; writes an `audit_log` row `2fa_reset`; the account then
  logs in with its password alone and can enrol again at `/me/2fa`). Exists only in an image built after 2026-11-30
- **Turnstile** (`turnstile.rs`) sits on the login form only: `TURNSTILE_SITE_KEY` / `TURNSTILE_SECRET_KEY` in `.env`
  (both required; without them the widget is absent and the check is skipped, so a misconfiguration cannot lock the
  admin out). The login pages' CSP adds `https://challenges.cloudflare.com` (`security::AUTH_PAGE`)
- **Basic auth is a second door, guarded**: OPDS accepts optional Basic identity in Rust (`check_basic`) with failed-
  attempt limits; a correct password for an account with 2FA is refused 403, so it cannot bypass the second factor.
  Wrong credentials get a 401 Basic challenge; unregistered `/opds/...` paths are 404 (`opds_guard.rs`).
- **Coverage**: `tests/auth.rs` drives CSRF, wrong/unknown passwords, the minted cookie, the `user_session` row, the
  2FA challenge, TOTP replay refusal, rate limits, full enrolment and the OPDS guard. Flask-vs-Rust parity (23 checks)
  proved the cookie, `_id`, retained `csrf_token` and revocation row agree; a Python-computed TOTP enrolled and logged
  in. `RUST_LOG` defaults to `info`, so login and refusal events are visible when it is unset.

### Security hardening (2026-12-05, audit fixes)
- **Readium sanitizer**: `sanitize_markup` no longer copies self-closing tags unchanged, and the attribute scanner treats
  `/` before an attribute name as a separator, so `<img .../>`, `<svg onload=.../>` and `<img src=x /onerror=...>` lose
  their handlers. Member responses (`/show/readium/<id>/<member>`) carry `x-internal-readium-member`; `security.rs`
  swaps in a policy with `script-src 'none'; object-src 'none'; frame-src 'none'; base-uri 'none'; form-action 'none'`.
  Tests: three hostile/clean cases in `readium.rs` (clean self-closing bytes stay identical).
- **ZIP/XML limits**: `read_member` caps (32 MiB metadata, 64 MiB Readium resources) and `parse_xml` caps (16 MiB,
  depth 256, 500k nodes); `ocr_epub::read_capped` caps container 1 MiB / OPF 8 MiB / spine member 32 MiB / 64 MiB total,
  and `parse_document` rejects documents over 32 MiB, deeper than 256 or over 1M nodes. Oversized spine members are
  skipped with a warning.
- **Uploads**: `POST /upload` now checks the first 4096 bytes against the extension (`upload_admin::content_matches`,
  shared) and resolves the target through `library::book_visible` with the caller's language/tag filters (404 otherwise).
- **Signed files**: `/files/*` still verifies the HMAC but now refuses when anonymous browsing is off, and serves 404 for a
  book the guest filters hide. Old capability URLs can still live in the CDN until purged; delete/purge on restriction
  changes.
- **OPDS Basic**: `check_basic` applies failed-attempt limits (3/min + 40/day per username, 10/min per IP), verifies a
  dummy hash for unknown usernames, caps passwords at 256 bytes and bounds concurrent scrypt with a semaphore (8).
  Successful requests clear their counters; a working OPDS client is never throttled by its own successes. OPDS feeds and
  downloads now honour `config_anonbrowse` (401 when off).
- **Sessions/2FA**: credential cookies (`session`, `remember_token`, 2FA pending/enrolment, clears) carry `Secure`.
  Password change requires `current_password`; 2FA enrolment is refused while a secret is active (disable first, which
  needs a code); password, 2FA enable and 2FA disable call `authdb::delete_sessions` (sign out everywhere). A session
  cookie without `_random` is anonymous (no revocation row to check). Expired `user_session` rows are pruned on the next
  login for that account.
- **First boot**: the admin password is `TARATSA_ADMIN_PASSWORD` when set, otherwise random and printed once at `warn`;
  `admin123` is gone (`tests/appdb_init.rs` asserts it no longer verifies).
- **Log paths**: `logs_admin::is_secret_like` refuses/ignores `.db`, `.sqlite*`, `.key`, `.pem`, `.p12/.pfx`, `.env`,
  `.toml`, `.json` and dotfiles, both when saving `config_logfile` and when resolving it for `/admin/logfile`,
  `/admin/logdownload/*` and `/admin/debug`.
- **Rate limits**: the map evicts its oldest key instead of clearing all; the login day window is 24 h (was 24 min) and
  success clears name/day/IP; 2FA limit key includes the client IP; a `blocked` pre-check runs before Turnstile so a
  blocked key costs no siteverify; Turnstile refuses login (503) when exactly one of its two env vars is set.
- **Metrics**: the `method` label is normalized to GET/HEAD/POST/PUT/PATCH/DELETE/OPTIONS/other (arbitrary method tokens
  no longer grow series). `/metrics` remains public for the Prometheus scrape.
- **Frontend XSS**: catalog metadata is no longer put through `set:html`; titles/authors/publishers/tags/identifiers/shelf
  names are decoded once (`decodeHTML`) and rendered as escaped text or built with `escapeHtml`. JSON-LD goes through
  `utils/jsonld.ts` (`<`, `>`, `&`, U+2028/9 escaped) on book, author, video and clipping pages. `middleware.ts` adds HSTS
  (`includeSubDomains`), XCTO, XFO, `Referrer-Policy: strict-origin-when-cross-origin`, Permissions-Policy,
  `Cross-Origin-Opener-Policy: same-origin` and a framing/base/object CSP subset to every Astro response. The Rust layer
  now also sends Referrer-Policy + COOP, HSTS `includeSubDomains`, and CSP `frame-ancestors 'self'; base-uri 'self';
  form-action 'self'`; logout sends `Clear-Site-Data: "cache", "cookies", "storage"`.
- **Dependencies**: `ammonia` is 4.2.6, `zip` 9.9.0 and `quick-xml` 0.42. The XML upgrade rejects invalid UTF-8
  and documents with more than 128 in-scope namespace bindings; real EPUB parity has not been checked. The runtime
  moves to Debian Trixie for Calibre 9.20; package installation, conversion and ImageMagick 7 remain unverified.
- **Modern Web Guidance check (2026-12-05)**: live Chrome run on `/`: LCP 304 ms (cover image, `fetchpriority=high`),
  CLS 0, TTFB 71 ms, 11 KB document transfer; first six cards eager/high, rest lazy with width/height; preconnect/
  dns-prefetch for umami, Cloudflare Insights and Formbricks. Login form uses `autocomplete=username/current-password`.
  The only console error is Formbricks' own `/js/surveys.umd.cjs` 503 (upstream, handled by the embed). CSP is still not
  enforced on Astro scripts: pages carry inline `is:inline` theme/progress scripts and three third-party scripts
  (umami, Formbricks, Cloudflare), so a nonce/hash rollout needs Astro `security.csp` plus hashes/resources and a browser
  pass. Trusted Types, SRI on mutable third-party tags and passkeys are not implemented (no dangerous DOM sinks found in
  our scripts; third-party tags cannot be SRI-pinned).
- **Still open, needs deployment/config action**: the origin is directly reachable (Cloudflare bypass) — use Authenticated
  Origin Pulls plus a CF-IP firewall allowlist; `/metrics` stays public; signed `/files` URLs still have no expiry (only
  visibility is checked); log path allowlist is suffix-based; catalog metadata is still stored raw (escaping is at
  render). Caddy/Cloudflare settings were not changed from this host.

### Author rename and the Edit button (`/admin/authors`)
- **`/admin/authors`** (`rust/backend/src/authors_admin.rs`, core in `authors.rs`): admin-only form -> preview (mode, book
  count, sample of titles) -> confirmed run. Session and CSRF are the same ones `/me/2fa` uses; a non-admin gets 403, a
  POST without `csrf_token` 400, and `/run` refuses anything without `confirm=yes` and the previewed `expected` count.
  `apply()` re-plans and aborts (409) when the count changed since the preview, writes ONE transaction after a
  `VACUUM INTO` backup in `<app.db dir>/processed_books/author_renames/`, and adds an `audit_log` row (`author_rename`,
  resource_type `author`).
- **The rename is database-only: book folders are NOT renamed.** `library/` is never written by this backend,
  `books.path` is authoritative in Calibre, and 1,006 of 24,465 folders already differ from their first author. Flask's
  editor moves folders; this does not. Calibre desktop moves a folder the next time it saves that book.
- Semantics follow `prepare_authors`: names store `,` as `|`, `&` is refused (one author at a time), `authors.sort` =
  `get_sorted_author` (`sorted_author()`, 16 vectors taken from Flask's own function), a free name renames the row, a
  case-only change keeps the row, an EXISTING name merges (books move, a book with both keeps one link, the emptied
  author is deleted). Touched books get `last_modified` and a `metadata_dirtied` row.
- **`books.author_sort` is rewritten per whole ` & ` component, not with `str.replace`** like Flask: 12,496 stored strings
  contain another author's sort as a substring (`"(Anonim), Pembantu Varia"` holds `Anonim`, `"SEPAHAM, Komnas HAM dan
  Tim"` holds `HAM, Komnas`), and `replace` would corrupt them. No whole component found -> rebuilt from link order.
- A writing connection must register `title_sort()` and `uuid4()` (the `metadata.db` triggers call them): `open_library()`.
- Checked on a `VACUUM INTO` copy of the real `metadata.db`: `Komnas HAM` -> 180 books in 14 ms and `Anonim` -> `Tanpa Nama`
  141 books in 24 ms, `integrity_check` ok, no orphan links, books 8999/9000/1098/1116 untouched, the count of books whose
  `author_sort` differs from their authors' sorts unchanged (954), and Flask's SQLAlchemy in `calibre-web:local` reads the
  result (including the `...+00:00` `last_modified` Rust writes). Mounting a copy over `/lib` in `docker run` breaks the
  image (the dynamic loader lives there): use another path.
- The public site follows through `rebuildd` (it watches `metadata.db` + WAL). Flask's own session reads the new names on
  its next query.
- **Edit button on the book page**: the page is edge-cached, so it cannot know the visitor. Login sets a readable marker
  cookie `pustaka_staff=1` (31 days, only for a role with admin or edit); `pages/book/[id]/index.astro` has a hidden
  `#staff-edit` link and an inline script that, ONLY when the marker exists, asks `GET /api/whoami`
  (`whoami.rs`, `private, no-store`, answers from the verified session:   `{"edit":bool,"admin":bool,"upload":bool}`) and reveals the
  link to `/admin/book/<id>`. A forged marker shows nothing and anonymous readers make no extra request. The target
  route is Flask's `edit_required` (admin or edit role).
- **OCR POST bug (found 2026-11-28)**: the OCR routes in `ocr_status.rs` were GET-only, so `POST /api/read/<id>/ocr/<fmt>`
  (the "Proses dengan OCR" button) got axum's own 405 and the page said "Gagal menghubungi server". Caddy only fails over
  on connection errors, so Flask never saw it. Every non-GET method on those paths is now answered by Rust
  (405, or 501 for an anonymous POST), tested in `tests/files.rs`. A Rust route that matches a path MUST handle every
  method a client can send there.
- **Caddy**: `/admin/authors /admin/authors/* /api/whoami` are Rust's (`@rust_auth`), applied 2026-11-28. Checked
  through Caddy: anonymous `/api/whoami` 200 `{"edit":false,"admin":false}`,
  `/admin/authors` 303 to the login, `POST /api/read/21623/ocr/pdf` 200 (was 405), the book page carries the hidden
  `#staff-edit` link. NOT checked: a real admin browser session (the Edit link appearing, a rename on production data).
- **Dashboard actions that never reached Flask (fixed 2026-11-28 ~12:45 UTC)**: `POST /ocr/scan` (and `/analysis/run`,
  `/sentiment/run`, `/sentiment/book/<id>`, `/fulltext/run`, `/metadata_backup`, `/shutdown`, `/reconnect`,
  `/get_update_status`, `/get_updater_status`, `/import_ldap_users`, `/upload`) are Flask routes that `@flask` in the
  Caddyfile did not list, so they fell through to Astro, which 301s the POST to `/x/` and then 404s the GET (the
  "Precompute OCR cache" button did nothing; the browser's network panel showed `GET /ocr/scan/` 404). They queue jobs in
  Flask's in-memory worker queue, so Rust cannot serve them: they are in `@flask` and `@adminpages` (`private, no-store`)
  now (backup `Caddyfile.pre-admin-actions.2026-11-28`, patch `Caddyfile.admin-actions-to-flask.patch`). Checked through
  Caddy with anonymous POSTs: each now answers from Flask (400 CSRF, or 405 for the GET-only status routes) with
  `private, no-store`, no longer a 301. NOT checked: a logged-in click on each button. A new Flask route outside the
  listed prefixes has the same failure mode: add its path to `@flask`.

### Book editor suggestions (`/admin/book/<id>`, Rust, 2026-11-28)
- Clicking or typing in Author, Tags, Series, Publisher or Language offers the values that already exist, most used first,
  with their book counts (`cps/static/js/edit-suggest.js`, loaded by `plain_book_edit.html`; a WAI-ARIA combobox: arrow
  keys, Enter picks without submitting the form, Escape closes; the form still works without the script).
- **`GET /api/suggest?field=authors|tags|series|publishers|languages&q=`** (`rust/backend/src/suggest.rs`), editors only
  (admin or edit role through the verified session: 401 anonymous, 403 for e.g. an upload-only account, `private,
  no-store`). Flask had `/get_*_json` typeaheads but the plain editor never called them; those are untouched. Ranking:
  prefix, then a word that starts with the text, then a substring; ties by use, then name; at most 20. No text = the
  most used.
- The names are what the editor SAVES: authors show `|` as `,` (stored form `Doe| John`), joined by ` & `; tags and
  languages by `,`. **Languages are saved by NAME in the account's locale** (`isoLanguages.get_language_code_from_name`),
  so the list is every language of that locale with this library's usage as the rank (Indonesian 12,866, English 376,
  Dutch 247, ...). The table is `src/language_names.tsv` (`locale<TAB>code<TAB>name`, the source of truth since the Python generator was
  removed 2026-12-02). A user's locale is `user.locale` (`en` for adminzxc).
- Tags follow the account's allowed/denied tags exactly like `helper.tags_filters` (a denied tag is never offered).
- Checked in a real headless Chromium against the sandbox copy of the library (Rust + Flask behind a throwaway Caddy):
  20 tags on click, typing narrows ("zin" after "zine, " offers the Zine tags), ArrowDown + Enter picks, no trailing
  separator is added (an empty trailing author/tag would be saved), a pick while the list is stale is ignored, an author
  pick keeps `Adi Triyono & Onno Widodo Purbo`, Language "indo" -> Indonesian (12,866), no match hides the list, mouse
  pick works. Endpoint 16-23 ms on the real catalogue (8,101 authors). NOT checked: a screen reader, touch devices.
- Caddy: `/api/suggest` is in `@rust_auth`, like `/api/whoami`.

### Book manager (`/admin/books`)
- `rust/backend/src/books_admin.rs` (pages, listing, search, cell edit/save) and `books_bulk.rs` (bulk set/archive),
  with the writes in `bookedit.rs` and the folder moves in `bookedit::relocate`. Flask's `manage_books*` and the
  `plain_books_*` templates stay untouched as the fallback.
- **Saving one field** (`bookedit::save_field`, the port of `edit_book_param` for the manager's six fields): ONE
  transaction; the folder/file moves happen inside it and are UNDONE when anything later fails. Flask rolls the database
  back but leaves a moved folder behind; this does not.
- **Folders ARE moved now** (decided 2026-11-28): `<author (96, get_valid_filename)>/<title (96)> (<id>)` and the files
  to `<title (42)> - <author (42)>.<ext>`, exactly Flask's `update_dir_structure_file`. An emptied author folder is
  removed. The library is chowned to `abc` (PUID) by the entrypoint, which is the user the Rust process also runs as. A
  format whose FILE is already gone (the archive has copies like 22749) no longer stops the move: Flask aborts the
  rename and then leaves the database rolled back; here the present files move and the missing row keeps its old name
  (logged).
- `title_sort` on a writing connection is now the REAL one (`bookedit::title_regex` reads `config_title_regex`), not
  the identity, so a title or series edit stores the sort Calibre expects (33 vectors from Flask in
  `tests/data/title_sort.json`). Without the regex the trigger would write a wrong sort.
- `get_valid_filename(.., chars=96/42)` is `filename::library_name`, checked against 48 vectors produced by Flask's own
  function (`tests/data/valid_filename.json`): `* + : \ " / < > ?` runs become one `_`, `|` becomes `,`, control runs
  one space, 96/42 BYTE truncation.
- **Parity on real data** (a throwaway Flask and Rust on copies of the sandbox library, two saves: a title and an author
  on a book with two authors): the `books` rows (title, sort, author_sort, path), the `authors` rows, the `data` rows and
  the whole folder tree came out IDENTICAL; the reads (page, status line, search hits for "zine"/"adi"/"zzzzqq", the
  authors and languages cells, the edit form, the unknown-id 404) matched too.
- **Search** is Flask's `search_query`: title, tags, series, publishers and authors `ilike '%term%'`, the author split on
  commas/spaces with every part required; the page's `lower()` is Flask's accent-folding `db.lcase`
  (unidecode), so "cafe" finds "Café". Visibility is `common_filters(allow_show_archived=True)`: allowed/denied tags and
  the language filter. A library with ANY custom column, or a restricted column configured, answers 501 `no-store`
  (the search and the visibility rules there are not modelled; the production `custom_columns` table is empty).
- **Bulk**: archive/unarchive, set-one-field, delete and merge are Rust (with `confirm=yes` and permission checks); read/unread
  are retired (no button; a posted `read`/`unread` is a 400) because they only wrote per-account and Kobo reading state. A delete
  preview is rendered by Rust like merge/set. Merge copies only formats missing from the kept book,
  commits the target `data` rows, then deletes each source through the shared Rust cleanup path. A failed source copy leaves
  that source intact and removes only files created for that source. Audit rows cover save, archive, delete and merge.
- **Multi-book delete is Rust because Flask's was unusably slow** (measured 2026-11-28: `POST /admin/books/bulk/run`
  took **91 s** in Flask for one selection; the browser gave up at 18 s (Caddy 499) and the previews behind it waited
  15-33 s). `books_delete.rs` removes the folder (refusing a folder with sub folders, which Flask half-deletes), the
  catalogue row (trigger cascades), `metadata_dirtied`, the app.db rows (shelves, read state, bookmarks, archive, Kobo
  sync/reading state with bookmark+statistics, downloads, thumbnail ROWS, duplicate key), sets `scan_pending`, deletes
  the Luxir chunks (best effort) and audits each book. 8 books took **0.21 s** through the manager on the sandbox.
  The thumbnail cache FILES of deleted books are left for the nightly task.
- **Caddy**: `@rust_manager` sends `/admin/books /admin/books/*` to Rust first with Flask as the failover, applied with
  image `calibre-web:webhook` (2026-11-28; backups `Caddyfile.pre-rust-webhook.2026-11-28`,
  `Caddyfile.pre-webhook-main.2026-11-28`; earlier rollback image `calibre-web:pre-webhook`). Checked through Caddy:
  anonymous `/admin/books` 303 to the login, `/admin/books/rows` 303, `/api/whoami` 200 `{"edit":false,"admin":false}`,
  `/api/suggest` 401, `POST /api/read/21623/ocr/pdf` 200, `/`, `/search/`, `/login` 200, `/admin/view` 302. NOT checked: a
  logged-in edit on production data (the sandbox comparison in this section is what proves the writes).

### Upload bot API (`/api/webhook/*`)
- **`GET|POST /api/webhook/check` is Rust** (`rust/backend/src/webhook_check.rs`). It was Flask-only and **BROKEN for
  `author=`**: `cps/api.py` does `query.join(db.Authors)` on a many-to-many with no left side, so every author query
  raised `InvalidRequestError: Don't know how to join to Authors` and answered 500 (reproduced on the sandbox; the bot's
  own pre-upload check). The Rust route joins through `books_authors_link` and matches `name` OR `sort`.
- Parity with Flask on 8 queries (title=Zine / Scream @ Word! / 2013 / ??? / kebudayaan / komnas / Laporan, with and
  without `format`): the JSON was identical key for key. Details that make it identical: authors/series/publishers/
  languages come back in the id order Flask's index reads, formats sorted, `authors` keep the stored `|` (`book.authors`
  is serialised as stored), an exact title is compared after `normalize_title` (so `Solo <b>` is NOT exact), a title
  with no searchable word sets `partial` and filters nothing, `is_duplicate` comes from `duplicate_book_key` with the
  fingerprint of the last scan.
- **`POST /api/webhook/upload` is Rust too** (`webhook_upload.rs`, readers in `meta.rs`). PDF and EPUB only, as Flask's
  own validation says. Rust parses each multipart body with a route-local 180 MiB cap; Caddy allows 500 MB. Axum's
  default extractor cap rejected uploads above a few MiB before file parsing. Integration tests pass a 4 MiB malformed PDF
  through multipart into PDF parsing and store a valid 4 MiB+ EPUB on an isolated fixture library. The readers are Rust
  (`zip` + the `readium` XML tree for the OPF, `lopdf` + XMP for PDF); `ebook-meta` is not in the image. Compared with
  Flask's `uploader.process` on 20 real library files: title, author, series, series_id, languages, pubdate 20/20;
  description 20/20; tags and publisher 19/20 (only a whitespace-only or trailing-space value differs).
- **Upload parity on the real flow** (same EPUB and PDF through Flask and Rust on two copies): the `books` row (title,
  sort, author_sort, path, pubdate incl. `.000000`, series_index, has_cover), the authors, the `bookid` identifier, the
  `data` row, the comments, the `cover.jpg` and `cover.webp` (byte sizes equal) and the folder tree were identical.
  Three cases checked: an EPUB without a cover (generic cover copied, `has_cover` 0), an EPUB whose cover is declared
  only in the guide page (`cover-image` manifest / `meta name="cover"` / guide -> page -> `<img src>`, all three followed
  like `epub.parse_epub_cover`), and a PDF whose first page is rendered with ImageMagick (`convert`, the same binary
  wand uses; `has_cover` 1).
- Upload writes ONE transaction: book, links, data row, comments, identifiers, then the folder, the file and the covers;
  a failure removes what it wrote. A cross-device rename (container temp -> bind mount) falls back to copy+delete, like
  `shutil.move`. The duplicate index is only marked pending (`scan_pending=1`): the debounced scan is Flask's until the
  worker is ported. The comment is stored as uploaded by Flask (nh3 at write); Rust stores an EPUB/PDF description as
  plain text (`description.rs`: HTML tags removed, entities decoded, paragraphs kept), and the book page sanitises on
  render.
- **Descriptions are Calibre `comments`, which may legitimately hold HTML** (Calibre's `comments_to_html()` accepts plain
  text and HTML fragments). The editor, the public book page (`descriptionToPlain()`) and OPDS (Atom and 2.0) SHOW the
  text only. Stored HTML is never bulk-rewritten: an editor save whose text equals the stored value's plain text leaves
  the row untouched, and an edited description is stored as plain text.
- **Rust answers both endpoints since 2026-11-28** (image `calibre-web:webhook`): `/api/webhook/check` and
  `/api/webhook/upload` are Rust-first on the main host (`@webhook` -> `:8084 :8083`); the old host still reaches Flask
  through its catch-all, so nothing changes for a client that stays there. Verified through Caddy: anonymous
  GET/POST `{"error":"Authentication required"}` 401 JSON, `cf-cache-status: DYNAMIC` through Cloudflare.
- **The bot's API is served on the MAIN host since 2026-11-28** (`@webhook` in the production Caddyfile, backup
  `/home/devuser/backups/Caddyfile.pre-webhook-main.2026-11-28`): `pustaka.taratsa.id/api/webhook/*` used to fall
  through to Astro (404), so the bot only worked through `old-pustaka.taratsa.id`, whose catch-all reaches Flask. Both
  hosts now answer `{"error":"Authentication required"}` (401 JSON) anonymously and `cf-cache-status: DYNAMIC`. The
  production image is still Flask for these paths; when the Rust image ships, point this block at `:8084` first.
  **Cookies are host-independent**: a bot configured with the same `Cookie:` header keeps working on the new host (the
  session's `_id` is sha512(IP|User-Agent), so the same client passes), but a cookie jar bound to the old host needs a
  new login, and the Turnstile-gated `/login` refuses bots — the fix then is Basic auth on the Rust webhook routes.

- Auth for both: the session cookie (`session::identify`), 401 `{"error":"Authentication required"}` otherwise; `check`
  needs any account (Flask only checks `is_authenticated`), `upload` needs `ROLE_UPLOAD` (bit 1<<2; `hermes` has it).
  `private, no-store`; no CSRF, like the Flask routes.

### Upload button (`POST /upload/books`)
- The header "Upload" control (admin and editor pages, Flask's plain layout and the Rust book manager) now shows a progress
  bar per file and takes several files. The page script (`cps/static/js/upload.js`, one copy for both backends; the labels
  and CSRF token come from `data-*` on `#plain-upload-panel`) sends ONE request per file so each bar moves on its own and a
  refused file does not stop the others; the endpoint itself also accepts several files in one request.
- `rust/backend/src/upload_admin.rs` answers `POST /upload/books`: sign-in, `ROLE_UPLOAD`, CSRF (`X-CSRFToken` header or a
  `csrf_token` field), each file streamed to a temporary file (a 300 MB PDF never sits in memory), then one book per file
  through `book_create.rs` — the core extracted from the webhook upload, shared, with its tests. The answer is
  `{location, results: [{name, ok, book_id, title, author, url} | {name, ok:false, error}]}`; one successful file goes to
  the book editor (or the public book page without the edit role), anything else stays on the page with the panel open.
- Differences from Flask, on purpose: `config_check_extensions` uses a table of magic bytes per format instead of libmagic
  (`validate_mime_type`; the `html`/`txt` entries are heuristics); a format with no metadata reader (everything but PDF,
  EPUB and KEPUB) keeps the file name as its title, which is what Flask does for formats whose optional readers are
  missing; nothing is queued on the worker (`TaskUpload` only listed the upload on `/tasks`).
- `POST /upload` (`format_upload.rs`) is the "Upload Format" form of the book editor (`btn-upload-format`): PDF/EPUB only
  (other extensions 415, Google Drive 501) and the old new-book field `btn-upload` is retired with 410: `/upload/books` is the one
  way to create a book. `/upload/books` is in the production Caddy `@rust_auth` matcher (applied 2026-11-30).
- Verified: 7 integration tests in `tests/webhook_upload.rs` (several files in order with one result each, a refused file
  between two good ones, one audit row per stored book, anonymous 401, upload-role 403, bad CSRF 400 storing nothing, the
  single-file redirect, the manager page carrying the control and the row fragment not); the whole suite green. Against a
  throwaway image on copies of both databases: a real EPUB (28 KB) and an 86 MB PDF stored with folder, cover, data row,
  author link and audit row (0.3 s and ~2 s), a `.exe` refused with its message. In headless Chromium: the panel showed
  "66%" mid-flight, then "Upload done: <title>" with a link, the refusal text, "1 of 2 uploaded" and Close.


### Legacy routes and retirement boundary (audit, 2026-12-01)
- Numeric `/book/<id>` and `/author/<id>` redirects are already Rust-first and parity-tested (`legacy.rs`, 3,873 Flask
  comparisons). No Flask fallback (2026-12-01): cookies and `Authorization` do not change a redirect, unknown IDs and shapes
  Flask does not route answer Rust's 404 page, a percent-encoded path is decoded first, reverse-proxy login answers 501,
  anonymous browsing off sends a visitor without a session to `/login?next=` (`legacy::gate`), other methods are 405, and the
  old host `old-pustaka.taratsa.id` gets the same redirects (the page Flask rendered there is retired).
- `/stats` is now Rust (`stats.rs`): authenticated read-only catalogue counts from `metadata.db`, private/no-store, and no
  Python/OS version leakage. The public Astro `/data/` page remains the richer replacement; `/stats` is live.
- `/basic` now has a Rust compatibility redirect (`legacy_basic.rs`): anonymous valid `?query=` requests go to `/search/?q=`
  and `/basic_book/<id>` requests go through the canonical slug map (an unknown id lands on `/search/`, a non-numeric id is
  404, a malformed `page` is ignored, cookies and credentials are ignored, other methods are 405); nothing falls back to Flask. The old simple-theme config is still `config_theme=1`, but no public Astro page links to `/basic`.
- Shelf routes are now Rust (`shelf_admin.rs`): public/private shelf visibility, create/edit/delete, order, add/remove and
  public display with the account's language/tag filters. Flask parity corrections: admin-only accounts do NOT bypass the
  shelf-edit role/ownership rule, anonymous users can read public shelves when anonymous browsing is enabled, add rejects a
  duplicate link, remove distinguishes an already-removed link, and the book existence check is against `metadata.db`.
  Writes use app.db transactions, `touch_external`, and audit rows. The old search-result bulk add/remove actions
  answer 405 (their selection ids lived only in Flask process memory); `/shelf/*` is Rust's. The public Astro
  snapshot still has 8 shelves/486 links.
- **Public-only product boundary (2026-12-01):** anonymous browsing is the supported visitor experience for reading and
  accessing the library; public users do not need accounts, profiles, bookmarks, read/archive state or legacy reader AJAX.
  Keep admin accounts and the Rust admin/authentication surface for maintenance, uploads and configuration. `config_anonbrowse`
  remains enabled and public registration is disabled. The legacy `/ajax/bookmark/*`, `/ajax/toggleread/*`,
  `/ajax/togglearchived/*` and `/ajax/view` endpoints are not visitor requirements and should not be ported merely for the
  new PDF/EPUB readers; the anonymous Rust EPUB shell deliberately sets `useBookmarks=false`.
- **Legacy/account-only route retirement (2026-12-01):** Rust's `retired_legacy.rs` answers every method on `/send/*`, `/downloadlist`, `/table`, the retired book/user/bookmark/read/archive/view AJAX endpoints, the typeahead JSON endpoints, `/metadata/*`, the account read-state OPDS feeds `/opds/readbooks` and `/opds/unreadbooks`, stale XML `/feed.xml`, `/osd.xml`, `/index.xml` and `/opensearch.xml`, plus dead `/ajax/emailstat` and `/ajax/getcomic/*` (with base, trailing-slash and catch-all spellings) with a plain `404 Not found` and `Cache-Control: no-store`. The public-only product has no read state, so the anonymous guest (user 0) never stands in for it; every other `/opds/*` route, including active `/opds`, `/opds/osd` and `/opds/shelfindex`, is unchanged. It does not claim Astro's public `/sitemap.xml` or `/robots.txt`, the active admin `/ajax/updateThumbnails`, the already-retired `/ajax/verify_token`, or public download/files/read paths.
- Kobo is inactive (`config_kobo_sync=0`, zero `kobo_synced_books`; four historical reading-state rows remain); OAuth has no
  active provider table/rows; LDAP is inactive (`config_login_type=0`); Google Drive is disabled (`config_use_google_drive=0`).
  These integrations are unported; inactive branches answer explicit no-store errors.
- **Rust-only runtime and route audit (2026-12-02):** OCR extraction/cache misses, corpus analysis, sentence tone, FTS5 maintenance, Prometheus `calibre_*` metrics, metadata backup marking, app.db init, covers/placeholders, reader shells, files/downloads, Readium sanitising, static files, OPDS feeds/downloads, admin/auth/profile, legacy URLs and upload/editor routes are now Rust-owned. Unsupported inactive branches answer explicit no-store 404/410/501/503 responses; no request falls through to Flask. OPDS remains public: no account is required even when `config_anonbrowse` is off; optional Basic credentials identify a user, and valid credentials for a 2FA account are refused with 403.
- `Dockerfile` now has a Rust builder and Debian runtime; Python is retained only in the model-export stage at image build time. The runtime contains no `cps/`, `cps.py`, Python venv or Flask server. `docker/entrypoint.sh` runs `taratsa_backend init-db` on first boot and then execs Rust. The production Caddyfile routes every supported path to Rust; inactive paths answer explicit 404/410/501.

- **Full book editor (restored 2026-12-03, Rust):** `GET`/`POST /admin/book/<id>` (`rust/backend/src/legacy_editor.rs`, saves in `bookedit::save_full`) is a real editor again. It was retired on 2026-12-01 (410 on POST) and the manager's "Full editor" link pointed at a redirect. One form saves title, authors, categories, series and index, publication date, publisher, languages, rating (0.5-5 stars), description and identifiers in ONE transaction and ONE folder move (a title and an author change together must not move the folder twice from a stale path). A field the form does not carry is left alone, so a partial post never wipes data. Anything invalid (an unknown language, `-1` or `1e3` as series index, a date that is not `YYYY-MM-DD`, a rating outside 0.5-5) refuses the whole save before the first write. An unchanged author list never moves a folder (1,006 library folders do not match their first author). Description goes through `clean_string` (the same sanitiser as the upload path); identifiers are one value per type, case-insensitive, the last wins, a `data:` value is cut at the first comma. A cover upload (`btn-upload-cover`, needs the upload role) is converted by ImageMagick `convert` from the bytes (not the client's type) to `cover.jpg`, sets `has_cover`, and drops the cover thumbnail rows and `cache/thumbnails/cover_<id>_r*` files. **The cover path has no test and was never run** (the dev host has no ImageMagick; the production image does): try it once on a copy before relying on it. `detail_view` redirects to `/book/<id>/`; otherwise the editor re-renders with the result inline (there is no flash store). Anonymous requests go to login, accounts without the edit/admin role get 403, and POST needs a CSRF token (field or `X-CSRFToken`). `POST /admin/book/<id>/delete` (whole book, `books_delete`) and `/admin/book/<id>/delete/<format>` (one format; never the last one) need the delete role and CSRF; the paths sit under `/admin/book/` so the existing `@flask` Caddy matcher (`/admin/*`) already reaches Rust and no Caddy change is needed. **Explicitly refused, never handed to Flask:** `POST /admin/book/convert/<id>` answers 501 (no converter is configured), `cover_url` answers 501 (it needs an SSRF-safe fetcher), the metadata-search box is not rendered (`/metadata/*` is retired), custom columns and Google Drive libraries answer the manager's 501. `POST /upload` (the Upload Format form) is unchanged. The manager's row link is "Full editor" and points here; `/admin/books?q=<numeric id>` is an exact id lookup.
- **PDF compress button in the editor** (2026-12-14): an admin (not the edit role; the compress route uses `require_admin`)
  sees a "Kompres dan ganti PDF" section when the book has a `data` row in PDF. It posts `book=<id>`, the CSRF token and
  `replace=1` to `/admin/pdf-audit/book/compress` (queues `PdfCompress`, redirects to the audit page) after a confirm.
  **Editor replacement is permanent (the original is deleted, see "PDF replace DELETES the original").** A temporary file in the book folder replaces the PDF by atomic rename.
  A temporary hard link to the original allows rollback if the metadata transaction fails. After commit the link is
  removed; no new PDF copy is retained. Keep an external backup before compressing. The job updates the format size,
  modification date and metadata_dirtied, marks the duplicate scan pending and records statistics and a pdf_compress
  audit entry. Earlier saved copies are not pruned. The library PDF content
  changes, so the OCR cache and full-text chunks for that book still describe the old raster (same pages, re-encoded).
  Tests: `legacy_editor::tests` (button only for admin + PDF, `replace=1`), `pdf_audit::tests::replacing_swaps_…`.
- **Minimum gain and the lossy option** (2026-12-15): replace mode refuses a result that saves less than 1 MiB and 5%
  of the file (`worth_replacing`; the job fails with "gain too small", the original is untouched and the temporary file
  removed). Book 28549 (157 MB, 132 pages of 4096x5536 JPEG at 90 ppi under a 3278x4430 pt page box) was replaced on
  2026-12-15 for a 0.11% gain, because the 300 dpi rule only sees ppi, not pixel size. The editor's "Also shrink large
  page images" checkbox (`lossy=1`) sets Ghostscript's colour/grey resolution from `lossy_ppi()` so the longest colour
  or grey image lands at ~3000 px (`LOSSY_MAX_EDGE_PX`); with no image above the cap the job fails instead of rewriting.
  Ghostscript's `-dColorImageResolution` takes INTEGERS: `48.8` is silently ignored and nothing is downsampled (12.47 MB
  stayed 12.47 MB), so `gs_command` rounds the ppi up. Measured on a 12-page slice of 28549: 12.47 -> 4.95 MB (60%),
  images 4096x5536 -> 2230x3014, PSNR 41.4 dB at 90 ppi and 41.0 dB at 60 ppi against the original render. That is a
  pixel-difference metric only: text legibility and OCR were NOT checked on the shrunk file. It re-encodes pixels and
  the original is deleted afterwards.
- **Inactive public route retirement boundary (2026-12-01):** `/register` is disabled by `config_public_reg=0`, `/remote/login`,
  `/verify/<token>` and `/ajax/verify_token` are disabled by `config_remote_login=0`, and `/kobo/*` is disabled by
  `config_kobo_sync=0`. These are not public-user features and are not ported; Rust answers them explicitly.
- **Maintenance actions:** `/ocr/scan`, `/analysis/run`, `/sentiment/run`, `/sentiment/book/<id>`, `/entities/run`,
  `/entities/book/<id>` and `/metadata_backup` are Rust admin/CSRF handlers that queue the corresponding job. `/reconnect`
  is the one explicit `501` (Rust opens its databases per request and has no connection to refresh).
- **Public OCR retirement boundary (2026-12-01):** anonymous POST requests to `/api/read/<id>/ocr[/<fmt>]` and status
  variants return Rust `501` JSON with `no-store`; cached anonymous GET/status/document routes remain available. An
  admin OCR scan is the separate `/ocr/scan` job.

### Torrents (`/admin/torrent`, `taratsa_backend torrent <build|relink>`, 2026-12-18)
- ONE torrent, one info hash, one magnet: `metadata.db` (a `VACUUM INTO` snapshot, because the live file is in WAL
  mode) is its first file, followed by every book file. `rust/backend/src/torrent.rs` (bencode, SHA-1 pieces,
  staging, relink), `torrent_admin.rs` (page, queue job, `.torrent` download, admin + CSRF), `seeder.rs` (live state
  from Transmission's RPC). The dashboard shows the newest torrent with its seeder state, peers and upload.
- v1 multi-file torrent, 16 MiB pieces. Book paths in it are `<book id>/<file name>`, never library paths, because a
  metadata edit renames `<author>/<title> (<id>)`. `data/torrents/stage/<name>/<id>/<file>` is a hard link to the stored
  file when possible (survives a rename and an atomic PDF replace), else a symlink. In the container `/config` and
  `/calibre-library` are different mounts, so they are symlinks to `TORRENT_LINK_ROOT` (`/library`, where the seeder
  mounts the library read-only). After metadata edits run `taratsa_backend torrent relink` (or the page button): it
  re-points renamed symlinks and counts files whose size no longer matches the torrent (those need a new build). A
  symlink does NOT survive a PDF replace; a book changed after the build is stale until the next build.
- Services in `docker-compose.yml`: `tracker` (opentracker, `docker/tracker`, closed: it announces only the hashes in
  `data/torrents/tracker-whitelist.txt`, which every build rewrites; SIGHUP reload on change; its peer list is in
  memory, so a restart empties it until the seeder re-announces) and `seeder` (Transmission, `data/torrents/watch` is
  its drop folder: it renames a file to `.added`, so the backend copies the `.torrent` there each build). Ports 6969
  tcp/udp (tracker) and 51413 tcp/udp (seeder) are published; put the public announce URL(s) in `.env` as
  `TORRENT_TRACKERS`, comma separated, or the torrent has no tracker and relies on DHT. `TORRENT_DIR` defaults to
  `<app.db dir>/torrents`.
- **The seeder MUST be on the host network** (`network_mode: host`, found 2026-12-18 when a client sat on "metadata
  needed"): on a bridge its announce to this host's own public IP is NATed, so the tracker stored Docker's gateway
  `172.20.0.1:51413` as the only seeder, which nobody outside can reach. On the host network the tracker lists
  `159.195.29.170:51413`. Consequences: (1) the host firewall (ufw, `docker/seeder`) drops container-to-host traffic, so
  the backend cannot call Transmission's RPC; RPC is bound to `127.0.0.1` (`docker/seeder/10-rpc-bind.sh`) and
  `docker/seeder/state.sh` (an s6 service) writes Transmission's `torrent-get` reply to
  `data/torrents/seeder/state.json` every 10 s, which `seeder.rs` reads (`TRANSMISSION_STATE`; older than 120 s is shown
  as unreachable). (2) The tracker, on a bridge, sees outside clients' real addresses and is unaffected.
- Reachability measured 2026-12-18 from check-host.net probe nodes in four countries each: TCP 51413 and TCP 6969
  open. UDP (the tracker's `udp://` announce, DHT, uTP) was NOT probed. A second client on the SAME host cannot test
  this (hairpin NAT), so a real download from another network is still unverified.
- **Public page and older torrents (2026-12-18)**: `/torrent/` (Astro, `pages/torrent.astro`, SSR, in the sitemap, footer and
  `llms.txt`) always shows the NEWEST magnet, size, file count, date and the seeder's peer count; `/torrent/latest.torrent`
  proxies the metainfo. Both read the Rust routes `GET /api/torrent` (JSON, no paths) and `GET /api/torrent/latest.torrent`
  (`torrent_public.rs`: anonymous, 404 when `config_anonbrowse` is off, `public, max-age=60`). Link to the page, never to a
  magnet: every build is a new info hash. With no torrent the page says so and is `noindex`; with the backend down it
  answers 503 `no-store`. `parseTorrent` (`utils/torrent.ts`) refuses a reply whose magnet is not `magnet:?xt=urn:btih:<hash>`
  for the same hash, so a bad reply never becomes a link.
- A build NEVER deletes an earlier torrent's staging tree: a second build on one day is `pustaka-<date>-2` (`next_name`).
  Every torrent in the index stays in the tracker whitelist, in `watch/` and in the seeder. `TORRENT_KEEP` (default 2)
  retires the oldest beyond that after a successful build (`prune`: index, whitelist, `.torrent`, `.files.tsv`, staging
  links only - never a library file, tested with a symlink into a "library"). Retiring does NOT remove the torrent from
  Transmission; remove it there (`transmission-remote -t <id> --remove`) or it keeps seeding from a deleted staging tree
  and errors. Relink (`/admin/torrent` button, `torrent relink`) now covers every kept torrent.
- **Hashing speed** (2026-12-18): disk read measured 1.2 GB/s (2.7 GB/s with 4 readers) but one SHA-1 core 0.76 GB/s,
  so a serial read-then-hash loop was hash-bound (0.58 GB/s on a 1.5 GB sample). `Pieces` now fills 16 MiB pieces
  from one sequential read and hashes them on a pool of `cores - 1` (max 6) threads over a bounded queue; a test
  compares it with a serial reference. The full build (33,381 files, 303.8 GB, 18,106 pieces) took 299 s. First
  real build: `docker run --user 1000:1000 --entrypoint taratsa_backend ... torrent build` with `data` and `library`
  mounted (`TORRENT_LINK_ROOT=/library`, `TORRENT_TRACKERS` from `.env`), so the running backend need not restart.
- Library files are only opened for reading. The torrent carries stored bytes, not the `calibredb export` copies with
  embedded metadata that `/files` serves.
- Verified on a 40-book sample (179 MB, copies in a temp dir): the tracker, a seeder reading the library through
  symlinks on a `:ro` mount, and a second Transmission client downloaded all 41 files; 40/40 books byte-identical,
  the snapshot opened (`quick_check` ok, 40 books); the tracker answered "not authorized" for an unlisted hash. Unit
  tests: piece hashing across files, info hash and piece SHA-1 of the built torrent, relink after a rename and a
  replace, snapshot consistency, Transmission reply parsing. NOT run: the whole library (33k files, ~302 GB), the
  the admin pages in a browser, a real download from another network.

### Galeri (`/galeri/`, 2026-12-19)
- Photographs found on the pages of the library's PDFs, and illustrations from its EPUBs (2026-12-20, below). `rust/backend/src/gallery_scan.rs` renders each page with
  `pdftoppm` (`poppler-utils`, 1800 px long edge), runs the RF-DETR-Medium detector (`rust/rfdetr_photo`, threshold 0.45 since 2026-12-21 (0.65 before; pages scanned earlier keep their 0.65 crops, the lowest stored score is 0.651),
  on the shared ONNX Runtime environment `taratsa_text::onnx_environment()`, CPU, half the cores up to 4) and stores each
  crop as lossy WebP (ImageMagick `convert`, `gallery::WEBP_QUALITY` 75; covers keep 80) in `gallery.db` beside `app.db`. It is derived
  data like the OCR cache: nothing is written to `library/`, deleting `gallery.db` only costs a rescan. A scan commits
  page by page (a book resumes at its first unscanned page; a changed PDF size/mtime restarts that book), a failed book
  does not stop the others, and a book or PDF format deleted through the Rust paths is dropped (`gallery::forget`; the
  job also prunes books whose PDF is gone).
- **The in-flight window must outlast the slowest engine's page (2026-12-21)**: results are committed in page order, so the
  oldest page holds the window shut. With a window of `engines + 1` (3) the remote server's 8-25 s page left the local
  engine idle after two quick pages: 0.09 pages/s with both engines up, against 0.45 for the local alone. `Pool::window()`
  is `4 x engines + 2` now (10 pages, ~13 MB each as RGB); the same scan then ran 0.7-1.9 pages/s. A second scan started by
  hand (`docker exec ... gallery-scan`) beside the queue job halves both and, until `advance()` (2026-12-21), wrote
  duplicate photos (5 rows, found at ids 11706-11716 and deleted): the old commit inserted the crops first and set `done`
  unconditionally. `gallery_scan::advance` now claims the unit with `UPDATE scans SET done = ?unit WHERE done = ?unit - 1`
  in the same transaction as the INSERTs, so of two scanners on one page exactly one stores it and the other stops that
  file (logged); tests `two_scans_cannot_store_the_same_page_twice` and
  `scans_running_on_different_threads_store_every_page_exactly_once`. Still check `docker top` for a second `gallery-scan`:
  it is now harmless to the data but halves the speed.
- **Shared inference and cost (2026-12-21)**: `gallery_engines.rs` runs the in-process model and every remote server in
  `PHOTO_URL` (comma separated) as one pool on a shared page queue (`PHOTO_LOCAL=1` adds the local model; production has
  both). Measured on book 704, 40 pages with the production setup: 0.47 pages/s against 0.21-0.23 on the remote alone;
  local carried 29 pages in 43 s busy, remote 11 in 78 s (5.8 MB sent), 193 s of process CPU over 86 s wall (~2.2 cores).
  An engine that stops answering hands its page to another and is probed back in; only when all are down does the scan stop
  (before, one remote timeout ended the whole run). `gallery_stats.rs` logs one line per file to
  `analysis/gallery_attempts.jsonl` and adds a `gallery` object to `corpus.json` (panel "Sumber daya pemindaian foto" on
  `/data`, after the next corpus rebuild); host load of a remote server is not visible and not estimated.
- **Start it as a queue task so `/tasks` shows it (2026-12-21)**: a `taratsa_backend gallery-scan` started with `docker exec`
  is an invisible process (not in `/tasks`, no progress, no cancel) and a backend restart kills it without a history row.
  Use `docker exec calibre-web-automated curl -s -X POST http://127.0.0.1:8084/internal/gallery/scan`: loopback only
  (`gallery::internal_scan_handler`, 403 from any other address; from outside Caddy it is 404), it queues the same
  "Photo Gallery Scan" job as the dashboard button and answers `{"task_id"}`, or refuses while one is queued/running.
  Progress and the cancel button are on `/tasks` (admin login). A restart still marks a running scan "Interrupted by
  backend restart"; it resumes at the first unscanned page when queued again.
- Run: dashboard button "Scan PDFs for photographs (Galeri)" (`POST /admin/gallery/scan`, queue job "Photo Gallery Scan"),
  or `taratsa_backend gallery-scan [book id] [page limit]`. The model (`rfdetr-medium.onnx`, 134 MB, SHA-256 pinned in the
  Dockerfile `models` stage) lands in `assets/sentiment_model/`; `PHOTO_MODEL_PATH` overrides it.
- Measured 2026-12-19 on this host (CPU, 4 threads, copies of both databases): ~2.4-2.9 s per page for detection alone,
  about 2.5 s per page end to end (a 23-page PDF took 69 s, a 118-page PDF 3 min 17 s), so the ~12,600 PDFs of the library
  are weeks of CPU, not hours: scan in slices with the page limit. Two real books: 118 pages gave 0 photographs, 23
  pages gave 2 (scores 0.87 and 0.90). NOT measured: the quality of the detections beyond those two crops (no vision
  model was available to look at them), a GPU run, and the full library.
- Public routes (`gallery.rs`, same visibility rule as `/files`: refused when anonymous browsing is off, a restricted column
  or Google Drive is configured, otherwise the guest's language/tag filters): `GET /api/gallery?page=N` (24 per page, newest
  book first), `GET /api/gallery/<id>` and `GET /api/gallery/<id>/image[?size=sm]` (WebP; `sm` is a 480 px thumbnail
  cached in `CACHE_DIRECTORY/gallery`). Astro: `/galeri/` (grid, `?page=N`), `/galeri/<id>/` (detail with a link to
  `/read/<book>/pdf#page=<n>`) and `/galeri/<id>/image` (proxy). No Caddy change is needed (Astro is the default route).
- **Top navigation (2026-12-20)**: the left sidebar is gone. `BaseLayout.astro` renders ONE sticky `.topbar` (brand, the
  three primary links Beranda / Koleksi / Galeri, the Rak / Lainnya dropdowns, the search box, the admin link and the
  theme toggle; "Populer" and the "Telusuri" dropdown were removed 2026-12-21 and Seri / Bahasa / Entitas moved into
  Lainnya, since Penulis / Kategori / Penerbit are in the Koleksi sidebar), `--topbar-h` is 3.5rem at every width and `scroll-padding-top` and the OCR reader's
  sticky offsets use it. Under 1100 px the links and the search move into a panel that the `#nav-open` checkbox opens
  (still no script needed to open it; the menu button is a `<label>`); the scrim sits at z-index 29, UNDER the top bar,
  or it would cover the panel's links. Counts that the sidebar showed on the all-books link are not shown there any more.
  Measured at 1365, 820 and 390 px on a local build: no horizontal overflow, the bar is 56 px tall, a dropdown opens
  and closes with a click, Escape and an outside click, and a menu link closes the mobile panel. Not checked: a screen
  reader, a screenshot by eye (none was available).
- **Koleksi sort (2026-12-21)**: `/page/` has a sort bar of links (no script): `?urut=` is `terbaru` (default, the order
  `books.json` is written in), `terbit-baru` / `terbit-lama` (trusted publication date, `reliablePubdate`, so a placeholder
  import date is not a year; a book without one goes last in BOTH directions) and `unduh-banyak` / `unduh-sedikit` (from
  `popular.json`; a book with no row counts 0). Ties keep newest-added first (stable sort). The rule is `utils/koleksi.ts`
  (`sortBooks`, 7 tests); `data/index.ts` `getKoleksiBooks` keeps one memoised list per sort per process. The pager is
  `?page=<n>` (`Pagination` takes `hrefFor`); only the plain first page is indexable, every sorted or later page is
  `noindex,follow` with `/page/` canonical. `/page/<n>/` 301s to `/page/?page=<n>`. **`/populer/` was removed 2026-12-21**: it
  and `/populer/page/<n>/` 301 to `/page/?urut=unduh-banyak[&page=<n>]` (they were indexed and in the sitemap); the home page,
  `llms.txt` and WebMCP point there too. Checked on a local build: the first, 2nd and 40th page of all five orders match an
  independent Python computation from `books.json`/`popular.json`; 26,582 of 37,973 books have a trusted year.
- **Koleksi page (`/page/`, 2026-12-20)**: the all-books list is called "Koleksi" (nav link, title, `<h1>`; the old
  "Koleksi" dropdown became "Telusuri", removed since). `BrowseLayout.astro` puts `BrowseSidebar.astro` to the left of the grid on
  `/page/`: a search box (`/search/`) and the 12 most used categories, authors and publishers with their
  book counts and an "all" link each. `utils/browse-facets.ts` builds them once per process from the same snapshot as the
  pages; "Unknown"/"Tidak diketahui" authors and "[s.n.]" publishers are left out (12,360 books list the first alone),
  and a category counts only when it has a page. Under 900 px the sidebar moves below the books. The ranking helper is
  `utils/facets.ts` (3 tests). Not paged or filtered: the sidebar links to the existing `/category/`, `/author/` and
  `/publisher/` pages, it does not narrow the Koleksi list itself.
- **Tahun terbit sidebar on category, author and publisher pages (2026-12-21)**: each detail page (and its `/page/N/`
  subpages) has a "Tahun terbit" sidebar of decades with book counts for THAT entity's books, `DecadeLayout.astro` +
  `DecadeSidebar.astro`, logic in `utils/decades.ts` (7 tests). A row links to `<page>?dekade=1960` (or `none` for books
  without a trusted year); the decade comes from `reliablePubdate`, so Calibre's import-date placeholder is never a year,
  and only 1800-2029 are decades. A filtered view pages with `?dekade=&page=` (not `/page/N/`), is `noindex` with the plain
  page as canonical, and hides the author word cloud (it describes all of the author's text). A bad `?dekade=` is
  ignored. The sidebar is hidden when the entity has one bucket only (nothing to choose). Under 900 px it is one
  scrolling row above the books. Checked on a local build against decade counts recomputed from raw `books.json` in
  Python: category Koran (3,864), publisher YPKP (819) and author Onno Widodo Purbo (10,181) matched, and the filtered
  totals and pages (47 pages of 30, last 14) were exact. LIVE 2026-12-21 (image `pustaka-astro:local` `1a308ca37079`;
  rollback `pustaka-astro:pre-decades-20261221`): the same 1,394 of 3,864, filtered views `noindex`, and 3 authors with a word
  cloud (Pramoedya, Soekarno, Tan Malaka) show it on the plain page and not on `?dekade=1960`. Layout: seen on a local build
  at 1365 px (screenshot) and measured at 820 and 390 px (one scrolling row above the books, no page overflow); not a
  screen reader.
- **Pagination (2026-12-21)**: ONE pager, `components/Pagination.astro` + `utils/pagination.ts` (`pageWindow`, `jumpTarget`,
  `jumpHref`; 6 tests incl. a check over every list up to 40 pages). It replaced three copies (galeri's inline pager,
  `EntityPager.astro` and their two `pageWindow` functions, all deleted). `<Pagination>` takes `page`, `totalPages`,
  `baseUrl` (path form `/<base>/page/<n>/`) or `hrefFor` (query pages), `label` and `position="top"|"bottom"`. Bottom: two
  pages either side of the current one (a gap of exactly one page shows that page, not a lone `…`), "Halaman X dari Y", and
  from 8 pages a "Ke halaman" box. The box is a script enhancement (hidden without JS: a path-style list cannot be reached by
  a plain GET form); it builds links by asking `hrefFor` once for the placeholder page `999999999` and swapping the typed
  number, page 1 being the list's own URL; native `min`/`max` validation refuses out-of-range numbers. Top: a compact
  "Halaman X dari Y" with previous/next above the grid (every list page, galeri and the entity name page; no `rel=prev/next`
  there, only the bottom carries it). Under 600 px the numbers give way to `‹ Halaman X dari Y ›`. Checked in Chromium on a
  local build: jump on a path list (`/category/1391/page/23/` -> `12`, `1` -> the plain URL, `999` refused, current page a
  no-op), a query list keeping its sort (`/page/?urut=unduh-banyak&page=3` -> `10`) and galeri keeping `?decade=`; no overflow at
  390 px. Not checked: a screen reader, a browser without script.
- **Gallery search (2026-12-22)**: `GET /api/gallery?q=` keeps photos whose book title, authors, tags, series or
  publisher, or EPUB `alt`/caption, contains every whitespace-separated word (case-insensitive `LIKE`, up to 12 words /
  200 chars; quotes stripped). `/galeri/?q=` is the paged gallery with a search box, `noindex` with a canonical to
  itself; `/search/?q=` shows the first 12 books with photos (`per_book=1`) and links to `/galeri/?q=`. Measured on the
  live gallery (11,837 photos): 147-212 ms per backend query for 1-3 words.
- **Gallery decade rail (2026-12-20)**: `/galeri/` shows "Dekade terbit buku" to the left of the grid (sticky under the
  top bar; one scrolling row of chips under 900 px). It filters by `?decade=1960` (the decade a book came out in, the
  catalogue's reliable year as in `reliablePubdate`) or `?decade=none` (no trusted year). The counts come from
  `GET /api/gallery/decades` and cover the whole gallery; `GET /api/gallery?decade=` filters and ignores a value that is
  not a decade. Filtered views are `noindex,follow` with a canonical to themselves, are not in the sitemap and are not
  shown on a single book's gallery. The same SQL rule lives in `gallery.rs` `reliable_year!`; keep it with `pubdate.ts`.
  Reference: https://huggingface.co/spaces/davanstrien/press-cuttings (its "Filter by decade" aside).
- **Galeri on Beranda (2026-12-21)**: `pages/index.astro` shows 12 photographs in one sideways-scrolling row
  (`components/HomeGallery.astro`) between "Daftar Terbaru" and the entity ranking, with "Lihat galeri →". They come from
  `GET /api/gallery?per_book=1`: ONE photograph per book (its highest-scoring detection; a whole EPUB image has a NULL
  score and loses to any detected photo), newest book first, so the strip shows different books, where the normal list is
  ordered by book and page and page 1 can be one book. The fetch has a 2.5 s timeout and a failure only hides the section.
  The newest books are mostly EPUB articles, so many cards are charts and figures rather than photographs. Test:
  `rust/backend/tests/gallery_seo.rs` (`per_book`). The Rust side was tested with `scripts/fast-rust.sh test --test gallery_seo`.
- **Do not run two photo scans at once (found 2026-12-21)**: `gallery::scan` has no lock. The dashboard's "Photo Gallery
  Scan" (a queue task inside the server) and `taratsa_backend gallery-scan` from `docker exec` were both running, on the
  same book (two `pdftoppm` processes on book 717, one from page 1 and one from page 198), with one shared `scans`
  checkpoint. Four duplicate photo rows in books 704 and 708 had just been removed by someone (record in
  `/tmp/dup-photos-removed.tsv`); that the overlap caused them is INFERRED, not shown. After any run:
  `select count(*) from (select 1 from photos group by book,format,page,width,height,score,length(image) having count(*)>1)`
  must be 0. A restart or recreate of the backend kills BOTH kinds; the CLI one is resumed by hand, the queue task is not
  re-run (see "Job queue").
- **Gallery SEO**: every public photo page is indexable and included in the image sitemaps regardless of dimensions,
  aspect ratio or detector confidence. Guest visibility rules still apply.
  - **Sitemaps**: `/sitemap.xml` becomes an index that lists the catalogue's `/sitemaps/<n>.xml` plus
    `/sitemaps/galeri/<n>.xml`, one per 10,000 indexable photos (`GET /api/gallery/sitemap?page=N`, oldest id first, so a
    full page never changes; `GET /api/gallery/books` gives the count that decides how many files exist). Each entry has
    `<image:image>` with location, caption and title. They are fetched live, not seeded: a scan adds photos for days.
    When the backend is down `/sitemap.xml` is the catalogue alone, never an error. Not checked: Search Console accepting
    the files.
  - **Caching**: gallery pages that render (200) get `Cache-Control: public, max-age=0, s-maxage=120, must-revalidate` and
    an ETag (SHA-1 of the body, `middleware.ts`), and a matching `If-None-Match` is a 304; a 404, 503 or redirect is
    `no-store`. `/galeri/<id>/image[?size=sm]` carries `ETag: "g<id>[-sm]"` and the backend answers a conditional request
    with 304 AFTER checking that the photo is still visible (so a hidden book is a 404, not a 304); the proxy forwards
    both. `Cloudflare-CDN-Cache-Control` is no longer `no-store` there, so Cloudflare may hold a page for two minutes.
  - **Text**: `photoDescription` adds the book's trusted publication year (`reliablePubdate`) to the meta description,
    the page shows a "Terbit" row, and the JSON-LD gets `encodingFormat` and the book's `datePublished`. The book's
    authors and publisher are NOT named: who wrote a book is not who made its pictures (decided 2026-12-20). A book
    page links to its own gallery (`Galeri (N gambar)`) from the backend's per-book counts, hidden when the backend
    does not answer.

- **EPUB images (2026-12-20)**: `gallery.db` is schema version 2 (`PRAGMA user_version`; `gallery::migrate` upgrades a
  first-release file in one transaction and KEEPS photo ids, which are public URLs): `scans` is keyed `(book, format)` and
  `photos` has `format` (`pdf|epub`), a nullable `score` and `alt`. A book's PDF and EPUB are scanned and dropped
  independently (`gallery::forget(book, Some(format))` on a format delete, `None` for a book; 5 books have both formats).
  For an EPUB the unit is an image of the reading order (`ocr_epub::epub_images`: spine documents, `<img src>` and SVG
  `<image href>`, each member once, cover pages and the manifest cover left out), and `photos.page` is that image's
  position, not a page. The author's text is `alt`, else the `<figure>` caption, else `title`, and a file name
  (`image3.png`, `20180227_023550`, `IMG_0042`) is dropped, so the API's `alt` may be empty and the frontend's `photoAlt`
  always builds a description. An image under 240 px on its short side, under 100,000 pixels or more than 5x as long as
  wide is an ornament and is skipped; a large, mostly paper-white image (a scanned page) goes to the detector and its
  crops are stored with a score; any other is kept WHOLE (score `null`, longest side at most 1800 px). Measured on 44
  images from real EPUBs: the detector found nothing on 41 of 44 embedded figures (it is trained on newspaper pages), so
  figures are not sent to it. Book 22814 gave 12 stored images from 13, book 7663 (also a 539-page PDF) 19 from 19 in 1.7 s,
  about 2.4 s per image only for the detector path. Not measured: the quality of the kept images (no vision model), the
  full EPUB library (15,623 EPUBs; a sample of 60 had a usable image in 17%).

### Job queue and `/tasks`
- `jobs::Queue` (`AppState::queue()`, started on first use): one worker, tasks run in order on `spawn_blocking`; a
  panic fails the task and the worker continues. `cancel()` marks a waiting task `Cancelled` (it never starts) and a
  running cancellable one `Ended`, raising the flag jobs poll with `Ctx::cancelled()`; `cancel_scheduled()` is the
  schedule window's `end_scheduled_tasks`. The queue itself is in memory: its jobs are idempotent/re-runnable
  (thumbnails, OCR scan, corpus rebuild, full-text index, duplicates), so a restart costs a re-run, not data.
- Why a bespoke ~300-line queue: it reproduces the six statuses (Waiting 0, Fail 1, Started 2, Success 3, Ended 4,
  Cancelled 5), progress, message, `hidden`/`self_cleanup`, cancel of a waiting AND a running task, "keep newest 20
  finished", and the start-hour/duration window. A library would be wrapped in that anyway, and there is no
  Redis/Postgres here.
- `/tasks`, `/tasks/rows` and `POST /tasks/<id>/cancel` are Rust (`tasks_admin.rs`): 5 s htmx polling, the rows list newest
  task first, admin sees all / a user sees own, progress, runtime, CSRF-protected admin cancel. Tests: `tests/tasks_admin.rs`; `jobs.rs` has 7
  unit tests (order, cancel waiting/running, panic, hidden, self-cleanup, retained-dead, window end).
- Job history is in app.db (`task_history`, `task_history_sequence`), written on create/start/finish: a task waiting
  or running at a restart is marked failed with "Interrupted by backend restart" and never re-run; hidden tasks are
  deleted. There is NO retention limit (all rows load at start-up), so add paging/cap when it grows.
- Production jobs (checked 2026-11-30): nightly window 04:00 for 10 minutes with cover thumbnails + metadata backup;
  reconnect/series covers/OCR scan off; duplicate scan schedule off. Implemented: cover thumbnails
  (`thumbnail_job.rs`; byte-compatible ImageMagick recipe with `jpeg:preserve-settings`, rows under
  `cache/thumbnails/<uuid>.jpg|webp`, no row for a missing cover), metadata backup, OCR scan, corpus rebuild,
  full-text index, sentence tone/entities, duplicates. No mail/convert/upload task.
- `POST /ajax/updateThumbnails` (`thumbnail_admin.rs`) queues the local pass (admin+CSRF) and refuses when scheduled
  cover generation is off or another cover task is active; `schedule_admin.rs` serves `/admin/scheduledtasks`
  (hour 0-23, duration 1-60, one transaction + `touch_external` + audit) and re-arms the scheduler.

### Frontend reseed automation (`rust/rebuildd`, 2026-11-28)
- The site is server-rendered from `frontend/src/data`, so a Calibre edit reaches visitors only after a reseed and an
  container recreate; `rebuildd` does both automatically. (`src/data` is a bind mount, so no image build is needed for
  data; see "Frontend data and builds".)
- **`rust/rebuildd`** (own crate, run by `scripts/rebuildd.sh`, NO systemd: a decision of 2026-11-28) watches `library/metadata.db`
  with its `-wal`/`-shm` (SQLite commits land in the WAL, so the main file's mtime alone is not reliable) and
  `data/clippings`, and runs `build-frontend.sh` after **90 s of quiet**, deferring a continuous change stream at
  most **600 s**, at most once per **300 s**, never two at a time, and only when the fingerprint actually moved. This
  covers edits made in Calibre desktop too, which the Flask hook never saw. `data/app.db` is NOT watched: every
  anonymous download and every login writes it, so watching it would rebuild after any visitor's download (a change to
  app.db alone, e.g. a site setting, is refreshed with `POST /rebuild`). Measured 2026-11-28: 221 `/files` exports in 25
  minutes left `metadata.db` and its WAL untouched, so reads do not trigger it
- **Running it, without systemd**: `scripts/rebuildd.sh start|stop|status|logs|once`. `start` forks a small supervisor
  (own session, pid in `~/.local/state/pustaka/rebuildd.pid`, log `rebuildd.log` there) that restarts the daemon after a
  crash (5 s, backing off to 60 s for a crash loop). Boot start is one cron line: `@reboot <repo>/scripts/rebuildd.sh
  start`. It binds `127.0.0.1:9777` (9999 is the Tor bridge container on this host); settings in
  `~/.config/pustaka/rebuildd.env`. STARTED 2026-11-28 ~11:52 UTC (`scripts/rebuildd.sh start`); it does not survive a reboot unless the cron line is added
- **Stopping** (`rebuildd.sh stop`, SIGTERM, Ctrl-C) finishes the build in flight and starts nothing new. Checked
  2026-11-28 with a fake 6 s build: the crash restart came back in 5 s with `/healthz` 200, and a stop issued 3 s into a
  build waited for it ("build-done", exit 0 logged) and left no process behind
- **It refuses to ship uncommitted frontend CODE**: `git status --porcelain` over `frontend/src/{pages,components,layouts,
  styles,utils,scripts}`, `middleware.ts`, `astro.config.ts`, `Dockerfile` must be empty, else the run is skipped and
  `/status` says why (`REBUILD_ALLOW_DIRTY=1` overrides). `frontend/src/data` is excluded on purpose: the seed rewrites
  it every run, so counting it would block every rebuild after the first. This guard exists because `build-frontend.sh`
  builds the working tree: an automated run would otherwise publish half-finished frontend work on the next upload
- **Control surface**: `POST /rebuild` on `127.0.0.1:9777` (queues one refresh; `X-Frontend-Token` required when
  `REBUILD_TOKEN` is set), `GET /status` (running, next run in N s, last run with exit code and skip reason, 40-line log
  tail), `GET /healthz`; `--once [--dry-run]` prints the outcome as JSON. Its log filter defaults to `info` when
  `RUST_LOG` is unset, so skip and failure reasons are visible
- **Flask no longer has a rebuild trigger** (2026-11-29): `cps/frontend_rebuild.py`, its 10 `trigger_rebuild_async()` calls
  in `editbooks.py`, the `/internal/rebuild-frontend` forwarder in `web.py` and the `config_frontend_rebuild_token`
  setting were deleted; they posted nothing while the token was empty. `settings.config_frontend_rebuild_token` stays as
  an unused column in existing `app.db` files (SQLAlchemy ignores it; do not drop it). `rebuildd` is the only trigger.
  The old Python host listener (`host/rebuild-listener.py`) and its `rust/host-rs` port were deleted (2026-12-02)
- Verified: `cargo test --release` (6 tests: debounce, max-wait cap, minimum interval, manual request labelling, wait
  reporting, stamp/fingerprint), and on the host `--once --dry-run` correctly reported the 18 uncommitted frontend code
  files instead of building, while `REBUILD_ALLOW_DIRTY=1` reached the dry-run step; the HTTP surface answered
  healthz 200, no/wrong token 403, correct token 202 with `next_run_in_seconds`, `/status` JSON
- **Real run, 2026-11-28 11:50 UTC** (`rebuildd.sh once`, tree clean): seed 26 s (24,465 books), image build 41 s (warm
  cache; the 119 MB build context alone is 6 s), recreate **11 s** (not the ~1 s measured earlier: the old container is
  stopped gracefully first), 76 s total, exit 0. `pustaka-astro` was `healthy` 16 s after the end; `/`, `/search/`,
  `/author/`, `/aksesibilitas/` (the new page) and `/sitemap.xml` answered 200, and the newest book (25330) is in the
  slug map. So expect **up to ~11 s of 502 on the Astro pages** per automated refresh, plus the ~76 s of CPU. Rollback
  image kept as `pustaka-astro:pre-autoreseed`
- **2026-12-10: per-book detail files left the image and the seed was parallelized.** `src/data/books/` (27,791
  files, 111 MB of the 229 MB data dir) is read at request time (`process.cwd()/src/data/books`), never imported at
  build time, so `frontend/.dockerignore` excludes it and `docker-compose.yml` mounts
  `./frontend/src/data/books` read-only at `/app/src/data/books`. On the same host the build-context load fell
  37.7 s -> 13.6 s, `COPY . .` 732 s -> 59 s, and the build phase (`2/3`..`3/3`) 1,200 s -> 263 s; the recreate
  stayed 100-117 s. A later run stalled at `COPY . .` again while the host was past 90% disk and load 100+ (BuildKit's
  own storage is the bottleneck then), so treat these as host-dependent. A fresh clone must run the seed before
  `docker compose up`: the image alone no longer carries the per-book files (pages still render from `books.json`,
  without the detail fields).
- Seed cost: per-book JSON writes run 16 at a time in batches of 256, the OCR manifest reads its ~30k cache heads 32
  at a time, and each output directory is created once. Measured 2026-12-10 on a temp copy of `src/data` (same disk,
  while a frontend image built): **87 s cold** (empty output) against the **184 s** in the rebuildd log at 06:48
  (old code, less load); a warm rerun rewrites every file, so it is the same work. `seed.ts` also copies
  `metadata.db`/`app.db` plus their WAL into a temp dir when SQLite cannot open the live `-shm`, which is the case
  when the directory belongs to another user: rebuildd and a manual seed run as `devuser` while Calibre writes as
  `wibi`, and an existing WAL otherwise fails every query with `SQLITE_READONLY_DIRECTORY`.
- NOT verified: the change DETECTION on a real edit (testing it would mean writing `library/metadata.db`, which is off
  limits); the debounce, the watch of `metadata.db`'s WAL and the dirty-tree guard are covered by unit tests and the dry
  runs, the build path by the real run above
- **Why `commit.draft()` hung on reseeded data (diagnosed 2026-11-30)**: omp's `commit.draft()` line-attributes every
  changed text file itself and ignores `.git/info/attributes`, so the `binary` attribute used earlier did nothing. Cost
  is superlinear in changed lines: `popular.json` alone (1.3 MB, ~40k changed lines) took 666 s in a clean throwaway
  repo, the 11 reseed files together 963 s; the same files minified to one line drafted in 0.26 s. `seed.ts`'s
  `writeJson()` therefore writes MINIFIED JSON (`JSON.stringify(data)`, no indent): a reseed changes about one line per
  file. The first commit after the switch still shows each pretty-printed file as one huge deletion (measured 0.7 s,
  because the new side is one line). A file above omp's size cut-off (`books.json`) is a single whole-file unit anyway.
  If a draft ever stalls again, check `~/.omp/logs/omp.<date>.<pid>.log` for `ui.loop-blocked` with `cgt`/`y2e` at 100%
  and `git status` for pretty-printed data files. Escape hatch for old pretty-printed snapshots:
  `git update-index --skip-worktree frontend/src/data/<file>.json` (undo with `--no-skip-worktree` before committing data).
  The files stay tracked (only `book-slugs.json` is needed by the Flask image build, the rest let the Astro image build
  without the live DBs); commit data with `git add frontend/src/data && git commit` and code with `commit.draft()`

### User admin (`/admin/user/*`)
- `rust/backend/src/users_admin.rs` serves `/admin/user/<id>`, `/admin/user/new`, `/admin/user/<id>/restrictions` and
  `/admin/resetpassword/<id>`; `users_db.rs` is the `app.db` access, `userrules.rs` the pure rules (roles, sidebar bits,
  `valid_email`, checked against 33 e-mail and 7 `strip_whitespaces` vectors taken from Flask's own functions in
  `tests/data/user_vectors.json`), `restrictions.rs` the comma-list helpers, `mailer.rs` the SMTP sender (`lettre`,
  rustls: the same provider `reqwest` already uses, no second crypto stack) and `password.rs` now also GENERATES werkzeug
  `scrypt:32768:8:1$<16 chars>$<128 hex>` hashes and applies `config_password_*` (`Policy`). Flask's `edit_user`,
  `new_user`, `reset_user_password`, `_handle_new_user`, `_handle_edit_user` and `_delete_user` were deleted. The four
  `/ajax/*restriction*` routes and `restriction_addition/deletion` STAY: the UI-config page (`config_view_edit.html`, via
  `table.js`) uses them with user id 0 for the new-account template lists, until that page is ported. `/me`
  (`web.profile`) still renders `plain_user_edit.html`, trimmed to the profile fields.
- **No AJAX**: restrictions are server-rendered forms (one per row, one to add) that name the list and the index, then
  redirect back. Flask's plain editor never sent the `submit_allow`/`submit_deny` field its `delete_restriction`
  required, so "Remove" did nothing there (found by reading, not run); Rust removes by index. The new-account template
  lists (`config_allowed_tags` and friends) stay on the UI-config page.
- **Flask learns about Rust writes**: every Rust write that Flask also caches bumps `rust_changes.stamp`
  (`authdb::touch_external`, same transaction), and `ub.refresh_after_external_write()` (called from
  `before_request_recover_session` in `web.py`) expires the ORM session and reloads `config` when the stamp moved.
  Checked in a throwaway copy of the app: a write by another connection stayed invisible until the hook ran, then the
  new e-mail was read; a second call was a no-op. Any future Rust write to `user`, `settings` or restriction columns
  MUST call `touch_external`.
  **The config reload was a no-op until 2026-11-30** (found while testing the UI-config page): `config.load()` copies
  from the cached `_Settings` instance, and after `session.expire_all()` that instance's `__dict__` is empty, so nothing
  was copied and a Rust settings write stayed invisible until a restart. `config.reload()` drops the cached instance
  first; the hook now calls that plus `calibre_db.create_functions(config)`, so a changed title regex applies on the
  next request. Verified on a throwaway stack: a Rust save of `config_books_per_page` (31 -> 32) showed on Flask's next
  dashboard request.
- Differences from Flask on purpose: the password mail is sent BEFORE the new hash is stored (a failed delivery used to
  leave the account on a password nobody knew); the lowercase `show_detail_random` check Flask used on create (the form
  sends `Show_detail_random`) is fixed; turning ON "Sync only books in selected shelves with Kobo" is refused with a
  message (Flask archives the account's synced books and shelves there, not ported; the library has Kobo sync off);
  Gmail-transport mail is not sent by Rust (the reset reports "configure SMTP"); flash messages travel in `?done=` /
  `?error=` like the clippings admin; the profile page is untouched.
- Deleting turns `PRAGMA foreign_keys` OFF on its own connection, like Flask's ORM engine, because `audit_log` rows keep
  pointing at deleted accounts (see "FK policy"). Child rows are removed in Flask's order.
- Tests: `tests/users_admin.rs` builds its database from the REAL `app.db` schema (`tests/data/app_schema.sql`,
  exported from production without the FTS shadow tables) and covers the gate, CSRF, save, refusals, create, delete with
  children and the Guest/last-admin guards, restrictions and a failed mail. Verified: Flask's `check_password_hash`
  accepts Rust-generated hashes (3 passwords incl. non-ASCII). Not verified: a real SMTP server, a browser session.

### Audit log, log viewer and debug pack
- `rust/backend/src/audit_admin.rs` (50 rows a page, newest first, Flask's page-number window, time cut to seconds, a
  deleted account shows "Unknown") and `logs_admin.rs`. Flask's `view_audit_log`, `view_logfile`, `send_logfile`,
  `download_log`, `download_debug`, `cps/debug_info.py`, `logviewer.html`, `logviewer.js` and `plain_audit_log.html` were
  deleted; `/ajax/log/<n>` is gone.
- Differences on purpose: the viewer is server-rendered (`?log=0|1`, the last 1 MiB, the cut line dropped) instead of a
  script that fetched the whole file; `/dev/stdout` and `/dev/stderr` logs (this deployment's `config_logfile`) have no
  download (Flask answered with whatever reading its own stdout did; Rust answers 404); `/admin/audit_log?page=abc` is page 1
  (Flask answered 500); the debug zip's `libs.txt` (Python packages) is `versions.txt` (the backend build).
  `settings.txt` keeps Flask's filter (no column ending `_e`, naming `api`, `token` or `secret`); a test checks that
  planted secrets do not appear in the zip.

### UI configuration page (`/admin/viewconfig`)
- `rust/backend/src/viewconfig.rs` serves `GET`/`POST /admin/viewconfig` and `POST /admin/viewconfig/restrictions`: the
  View Configuration fields (title, books per page, random books, authors max, theme, ignored columns, read column,
  restricted column, title regex), the defaults for new accounts (role bits, locale, default book language) and the
  default sidebar visibilities (`show_<bit>` fields, summed exactly like Flask).
- The four new-account restriction template lists (`config_allowed_tags`, `config_denied_tags`,
  `config_allowed_column_value`, `config_denied_column_value`) are plain forms per row plus one add form, reusing
  `restrictions`. They replace Flask's `/ajax/{edit,add,delete,list}restriction*` for user 0, which are deleted together
  with `cps/templates/config_view_edit.html` and `cps/static/js/table.js` (only that page loaded it).
- Validation: the read column must be an existing `bool` custom column and the restricted column a `text` one (both
  `mark_for_delete = 0`), as `check_valid_read_column`/`check_valid_restricted_column` do; a non-numeric number field and
  an unknown theme are refused with a message where Flask answered 500.
- One transaction, `authdb::touch_external` in it (Flask reloads `config` before its next request), one audit row
  (`config`/`ui`, or `restriction`/`<kind>:0`). The result travels in the redirect: `?done=1` or `?error=…`.
- `src/locale_names.tsv` is the UI language list (`value<TAB>display name`), generated by
  `tools/gen_locale_names.py` from the app's own Babel catalogs; the page applies Jinja's `capitalize` itself, so
  "Português (Brasil)" shows as "Português (brasil)". The default book language list comes from `metadata.db`
  (`speaking_language`), named through `suggest::names_for` in the admin's language, plus "None" when books have no
  language.
- The dashboard link (`plain_admin.html`) is now a plain `/admin/viewconfig` href; Flask's `view_configuration`,
  `update_view_configuration`, `check_valid_read_column`, `check_valid_restricted_column`, `restriction_addition` and
  `restriction_deletion` are deleted.
- Tests: `tests/viewconfig.rs` (5: gate, rendered values and column filtering, a full save with stamp and audit, refused
  forms writing nothing, CSRF, the template lists add/save/remove by index).


### Basic configuration page (`/admin/config`)
- `rust/backend/src/config_admin.rs` serves `GET`/`POST /admin/config`: server port, cert/key files, update channel,
  trusted hosts; log level, logfile, access log and its file; feature flags (unicode filenames, embedded metadata,
  uploads and their formats, anonymous browsing, public registration and e-mail usernames, magic-link remote login, Kobo
  sync/proxy/external port, Goodreads, Google Books key, reverse-proxy login and its header); external binaries (Calibre
  dir, converter settings, kepubify, unrar); security (rate limiter and backend, extension/content check, session
  protection, password policy and its five rules).
- **The login type and the LDAP/OAuth credential forms are not editable here** (those flows were not ported): the page
  shows the login type as a hidden field and refuses a POST that changes it, with a message.
- Validation before any write: port and external port 1-65535, update channel 0/2, log level 10/20/30/40 (`logger.
  is_valid_logfile` rules), cert/key files must exist, the Calibre directory must hold `ebook-convert`, `calibredb` and
  `ebook-meta`, executable (the version probe is not run), kepubify must be a file and unrar must exist, password length
  1-40. Switching remote login off deletes the pending `remote_auth_token` rows (token_type 0), as Flask does.
- A save that moves the port, SSL files, log settings, Kobo sync, the session protection or the rate limiter redirects to
  `?restart=1` and says the container must be restarted; **Rust never restarts the Flask process** (Flask's page called
  `web_server.stop(True)`). The upload-format list is lower-cased and de-duplicated like `helper.uniq`.
- One transaction, `authdb::touch_external`, one audit row (`config`/`basic`); the result travels in the redirect.
- Deleted from Flask: `configuration`, `ajax_config`, `_configuration_update_helper`, `_configuration_result`,
  `_configuration_logfile_helper`, `_configuration_ldap_helper`, `_configuration_oauth_helper`,
  `_configuration_gdrive_helper`, `plain_config_edit.html`, `plain_conditional_fields.html` and `plain_filechooser.html`.
  The four domain-list endpoints (`/ajax/{edit,add,delete,list}domain*`) had no consumer left once the mail page moved and
  are deleted too; `/ajax/pathchooser/` stays because the legacy `main.js` still calls it.
- **A bug found by that same-values save**: the Calibre-directory check required `ebook-meta`, which Flask's
  `SUPPORTED_CALIBRE_BINARIES` does not list, so `/usr/bin` (symlinks into `/app/calibre`) was refused. Fixed in
  `a4bde1234`; only `ebook-convert` and `calibredb` are required now.
- Caddy patch: `/home/devuser/backups/Caddyfile.config-rust.patch` and the tested file `.tested`.
- Tests: `tests/config_admin.rs` (4: the gate and rendered values, a full save with stamp/audit and the magic-link
  token cleanup, a port change reporting `?restart=1`, and seven refused forms that write nothing plus a bad CSRF).

### Database configuration page (`/admin/dbconfig`)
- `rust/backend/src/dbconfig_admin.rs` serves `GET`/`POST /admin/dbconfig`: the library location, "separate book files"
  (`config_calibre_split`) and the books path. Port of `db_configuration`, `_db_configuration_update_helper`,
  `_db_simulate_change` and `CalibreDB.check_valid_db`; Flask's copies, `/admin/ajaxdbconfig`,
  `/ajax/simulatedbchange`, `main.js`'s simulate block hook and `plain_config_db.html` are deleted.
- **The one destructive page is behind a confirmation POST** (no AJAX, no session flash): a POST pointing at a library
  whose `library_id.uuid` differs from `config_calibre_uuid` renders a page listing what is about to be deleted, and only
  a second POST with `confirm=yes` writes. The same path saves directly (production's uuid matches, so an ordinary save
  is not destructive).
- A library switch clears what Flask clears: `downloads`, `archived_book`, `book_read_link`, `book_shelf_link`,
  `bookmark`, `kobo_reading_state`, `kobo_statistics`, `kobo_synced_books`, the COVER thumbnail rows (type 1; series
  thumbnails stay, as Flask's `delete_all_thumbnails` does) and the `cache/thumbnails` directory inline (Flask queues
  `TaskClearCoverThumbnailCache`); it also resets the tag/column restrictions and the read column. One transaction,
  `authdb::touch_external`, one audit row (`config`/`database`); a read-only `metadata.db` is reported with
  `&readonly=1` instead of Flask's warning flash.
- Validation before any write: the directory exists, holds a readable `metadata.db` with a `library_id` row (any
  failure is Flask's "DB Location is not Valid"), and a split books path must exist. A trailing `/metadata.db` (any
  case) is stripped first. A Google Drive library is not managed by this page: it shows a message instead. The
  "database not configured" gate redirects to `/admin/dbconfig`.
- Tests: `tests/dbconfig.rs` (4: gate + rendered path, a same-library save that clears nothing, a different library that
  asks first and clears only on `confirm=yes`, and invalid paths/CSRF writing nothing).

### Mail settings page (`/admin/mailsettings`)
- `rust/backend/src/mail_admin.rs` serves `GET`/`POST /admin/mailsettings`: SMTP hostname, port, encryption
  (none/STARTTLS/SSL-TLS), login, password, From address and attachment size (MB, stored as bytes). Flask's
  `edit_mailsettings`, `update_mailsettings`, `helper.send_test_mail` and `plain_email_edit.html` are deleted.
- An empty password field keeps the stored one; a new password is sealed with the app's `.key`
  (`secretbox::SecretBox`), byte-compatible with `config_sql`'s Fernet, so Flask reads it back. A test opens the written
  column with a fresh `fernet::Fernet` on the same file.
- "Save and Send Test Email" sends the message from the request (60 s SMTP timeout, 70 s overall) and reports the
  result, instead of Flask's "queued, watch /tasks"; the recipient is the account's `user.email`, as Flask used
  `current_user.email`. The subject and body are Flask's ("Calibre-Web Test Email" / "This Email has been sent via
  Calibre-Web.").
- Validation: a non-empty hostname and From, port 1-65535, encryption 0-2, size 1-600 MB; a refusal writes nothing. The
  Gmail transport stays Flask's (`mail_server_type = 1` shows a note instead of the form; the `gmail`/`invalidate`
  buttons are refused with a message).
- Same write discipline as the other config pages: one transaction, `authdb::touch_external`, one audit row
  (`config`/`mail`), result in the redirect (`?done=1`, `?sent=1`, `?error=…`).
- Tests: `tests/mail_admin.rs` (4: gate, rendered values with no password, a full save with the sealed column opened by
  Fernet plus stamp and audit, an empty password keeping the stored one with five refused forms and the Gmail refusal, a
  Gmail account shown a note without the form).

### Reseed and rebuild button (`POST /admin/rebuild`)
- The admin dashboard carries a "Reseed and Rebuild Frontend" button. It posts to Rust's `/admin/rebuild`
  (`rust/backend/src/rebuild_admin.rs`: admin role + CSRF), which writes `/config/rebuild-request` atomically
  (`data/rebuild-request` on the host) with a timestamp and the account name, writes an audit row
  (`rebuild`/`frontend`) and redirects to `/admin/view?rebuild=queued`; the dashboard shows that message from the query
  string. No network and no token: the file is the protocol, so the container never needs to reach the host daemon.
- `rust/rebuildd` now includes that file in its fingerprint and labels the run `request` (`request_stamp`,
  `REQUEST_FILE` in `src/lib.rs`, the watch loop in `src/main.rs`). Debounce (90 s of quiet) and the minimum interval
  (300 s) still apply, and the dirty-frontend guard still skips the run. `data/rebuild-request` is a regular file owned
  by the container user (1000), which the host daemon can read; nothing deletes it, and a rewrite always moves its mtime.
- **The daemon runs again** (since 2026-11-30 09:46 UTC, `scripts/rebuildd.sh start`) and the boot line is in crontab
  (`@reboot /home/devuser/workspaces/calibre-web/scripts/rebuildd.sh start`). It had been stopped since 2026-11-29
  17:18 UTC with no `@reboot` line.
- **Verified end to end except the click itself**: anonymous `POST /admin/rebuild` answers Rust's 303 to the login; the
  integration tests cover the admin/CSRF paths and the written file. On production the request file was written from
  inside the container exactly as the route writes it, and rebuildd logged `build finished: exit=Some(0) seconds=83
  reason=request`. No browser session is available here for `/admin*` (Cloudflare challenge), so nobody clicked the
  button on production yet.
- Tests: `tests/viewconfig.rs::the_rebuild_button_drops_the_request_file_that_rebuildd_watches` (anonymous 303, non-admin
  403, no token writes nothing, a click writes the file and the audit row) and the rebuildd unit test
  `the_admin_button_writes_a_file_that_moves_the_fingerprint`.

### Clippings admin (`/admin/clippings`)
- Admin-only dashboard (sidebar "Clippings", `role_admin`) for old newsletter / press clippings ("kliping"). Each
  clipping is ONE Markdown file `<id>.md`: YAML frontmatter = metadata, body = transcribed Markdown. The files are the
  only source of truth (no DB table); copy/edit/version them with any tool
- Storage: `$CLIPPINGS_DIR`, default `<app.db dir>/clippings` (`/config/clippings`, i.e. `./data/clippings` on the host,
  bind-mounted via `./data:/config`). Delete moves the file to `clippings/.trash/<timestamp>_<id>.md`, never unlinks
- Frontmatter keys (`rust/backend/src/clippings.rs: KNOWN_KEYS`): `number` (positive int, assigned by the store), `title` (required), `publication`, `date`
  (`YYYY`/`YYYY-MM`/`YYYY-MM-DD`), `issue`, `page`, `authors[]`, `tags[]`, `language`, `source_url` (http/https),
  `status` (`draft`|`published`, default `draft`). Unknown keys are preserved on every save. `id` = file name, built once
  from `<date>-<ascii title slug>` (`-2`, `-3` on collision) and never changes on edit
- Numeric alias: `create()` stores `number` = highest number ever used (live files + `.trash`) + 1, so a deleted
  clipping's number is never reused; `update()` keeps it (assigns one to a legacy file without it). `/kliping/<number>/`
  308-redirects to `/kliping/<id>/` (`pages/kliping/[id].astro`, `clippingByNumber()`); the slug id stays canonical. The
  seed drops a duplicate `number` with a `[seed]` warning
- **Served by Rust since 2026-11-30** (`rust/backend/src/clippings.rs` = the store, a port of the deleted
  `cps/clippings_store.py`; `src/clippings_admin.rs` = the pages and routes; `tests/data/clippings.json` holds 55 Flask
  reference vectors that the store is checked against case by case, and `tests/clippings.rs` drives the routes). The
  writer reproduces PyYAML's `safe_dump` output, so a file written by Rust and one written by Flask are the same bytes
  (checked with the same form against both backends on copies: one identical `.md`, identical `raw` download headers
  and body, same statuses for list/new/missing/bad-id). `POST /admin/clippings/preview` is rendered by Rust (2026-12-01,
  `pulldown-cmark` + the `ammonia` sanitiser of `ocr_epub::clean_string`, soft breaks as `<br>`, `<del>` as `<s>`), so it can differ
  from the old markdown2 + nh3 output: fenced code is plain `<pre><code>` (no pygments spans), blocks are not separated by blank lines,
  and CommonMark edge rules apply (unit-tested on the 12 recorded `md_*` outputs, fence excepted). Flask's `flash()` has no
  counterpart (Rust does not write the session cookie), so results travel as `?saved=1` / `?deleted=1` /
  `?imported=N` / `?error=…`; the redirect is 302 as Flask's is. Bulk import: upload `.md` files (frontmatter supplies
  metadata)
- Public site (Astro, `/kliping/` list + `/kliping/<id>/` detail): `frontend/scripts/seed-clippings.ts` (run by
  `seed.ts`, so `./build-frontend.sh`; reads `CLIPPINGS_DIR`, `data/clippings` on the host) snapshots ONLY
  `status: published` files into `src/data/clippings.json` + `src/data/clippings/<id>.json`. The directory is rebuilt as
  a whole, so unpublishing/deleting a clipping removes it on the next reseed + image rebuild; a missing source dir
  keeps the previous snapshot. Unparseable files are skipped with a `[seed]` warning. The seed's id/date/key rules
  mirror `rust/backend/src/clippings.rs`; change both together
- Public rendering is a SECOND Markdown renderer (`frontend/src/data/clippings.ts`, markdown-it with `html: false`, so raw
  HTML in a clipping is escaped, and `javascript:`/`data:` links are not linkified); the admin preview uses pulldown-cmark +
  ammonia, so they can differ on edge cases. Detail pages emit `NewsArticle` JSON-LD (`<` escaped), are in the sitemap
  (`utils/sitemap.ts`) and nav; filtered/paged list views are `noindex`
- **LIVE since 2026-11-30 ~03:27 UTC** (image `calibre-web:local` built from a clean `git archive HEAD` at `f90ace32d`,
  rollback `calibre-web:pre-fulltext-rust`; the earlier working-tree build is kept as `calibre-web:worktree-fulltext`;
  Caddyfile backup `/home/devuser/backups/Caddyfile.pre-clippings-fulltext.2026-11-30`). Production Caddy sends
  `/admin/clippings /admin/clippings/*` (patch `Caddyfile.clippings-rust.patch`) and `/fulltext/run /admin/fulltext*`
  (patch `Caddyfile.fulltext-rust.patch`) to Rust first, Flask the failover. Checked after the deploy: origin answers 303
  to `/login` for all of them anonymously, `/admin/books` and `/opds/new` unchanged, a push to `/internal/fulltext/*`
  from the Caddy container is 403 and from loopback is 400 on a bad body. NOT checked live: a logged-in admin clicking
  "Rebuild Full-Text Index Now" or saving a clipping (Cloudflare challenges curl on `/admin*`, so the pages need a
  browser session), and a full-scale reindex. `/kliping/*` is served by Astro (the default), so no Caddy change there. The Flask blueprint,
  its two templates, the two legacy templates and the `clippings-store-is-pure` import-linter contract were deleted in
  the same change

### Agent discovery (Link header, WebMCP)
- The homepage `Link` header and `BaseLayout.astro` advertise the API catalogue, `/.well-known/ard.json`,
  OPDS OpenSearch description and `/llms.txt`. ARD lists the OPDS feed, the API linkset and the `/mcp` server. Browser WebMCP tools
  are not a remote MCP server; do not advertise a server card or skills index without working resources.
- WebMCP: `frontend/src/scripts/webmcp.ts`, bundled into every page by `BaseLayout.astro`. It registers 5 tools through
  `navigator.modelContext.registerTool()` (`document.modelContext` in the current draft; both are tried):
  `search_catalog`, `search_book_text`, `list_sections`, `navigate`, `get_page_content`. They are client-side only: they
  fetch the same public SSR pages a visitor sees and parse the HTML (`/search/` results via `.book-card`, `#search-status`), so a markup
  change in `BookCard.astro` or `search.astro` must keep those selectors. `navigate` accepts only same-origin paths.
  One `AbortController` owns all registrations (aborted on `pagehide`, re-registered on a bfcache `pageshow`). Nothing
  happens in browsers without the API. Tool text returned to an agent is untrusted page content (`untrustedContentHint`)
- **Remote MCP server (`POST /mcp`, 2026-12-21)**: `rust/backend/src/mcp.rs` is a public, read-only MCP server
  (Streamable HTTP JSON-RPC, stateless, no SSE; `initialize`, `ping`, `tools/list`, `tools/call`). Tools:
  `search_catalog`, `search_book_text` (Luxir `search_passages`), `get_book`, `get_book_text` (cached OCR/EPUB text
  only), `list_sections`; all run as the anonymous guest with the same visibility filters and `no-store` (120 tool
  calls/min per IP). Caddy must route `/mcp` and `/mcp/*` to Rust (`@rust_mcp` in the production Caddyfile; roll back
  by deleting it). Analytics: `taratsa_mcp_tool_calls_total{tool,status}` on `/metrics`, one `MCP tool call` log line
  and one Umami `mcp-tool` event per call via the shared `src/analytics.rs` helper (`tool`, `status`, `client`,
  `client_version`, `country`, `results`; no query text or book content; `DNT: 1` and `UMAMI_URL=off` skip/disable it).
  Tests: `tests/mcp.rs` (protocol, catalog, visibility, cached text, Luxir mock, Umami payload, metrics)
  The endpoint is advertised in `/.well-known/ard.json` (`urn:air:taratsa.id:mcp:server`, `type: application/json`)
  and in `llms.txt` (`frontend/src/pages/llms.txt.ts`; live after the next frontend build).

- **Recently added feeds (`/feed.atom` and `/rss.xml`, 2026-12-03):** both routes serve the same 50 newest books (`FEED_LIMIT` in `utils/feed.ts`), ordered by `timestamp` (when added), never `pubdate` (Calibre's import-date placeholder for most books). `/feed.atom` is Atom 1.0; `/rss.xml` is RSS 2.0 for older readers. Both are linked from `BaseLayout.astro` with their standard discovery MIME type, use stable `tag:` book ids/guid values, plain-text 400-character descriptions, XML-illegal-character removal, and `max-age=900, s-maxage=900`. Their bytes are stable until the catalogue changes because each is built once per Astro process. `/feed.xml` and `/index.xml` remain retired old Calibre-Web paths, and neither new feed is in the sitemap (they are feeds, not pages); no Caddy change
- **Feed verification:** `bun test src/utils/feed.test.ts` covers Atom and RSS (16 tests). A throwaway image of the final Astro build returned 200, `application/atom+xml` for `/feed.atom` and `application/rss+xml` for `/rss.xml`; both were well-formed with 50 entries, and `/rss.xml/` returned 404. A real feed reader, W3C/RSS validator and Cloudflare caching were not checked

### Accessibility (WCAG 2.2 AA)
- Public statement: `/aksesibilitas/` (`frontend/src/pages/aksesibilitas.astro`, footer link, in the sitemap). It states
  "partially conformant" and lists what was NOT tested (manual keyboard run, screen reader, 200% zoom, both readers, no
  third-party audit). Do not upgrade the claim without that testing; update the date and the page count when you re-audit
- Audit (2026-11-28): axe-core, tags `wcag2a wcag2aa wcag21a wcag21aa wcag22aa best-practice`, 29 pages x light/dark
  against a throwaway image (`docker build -t pustaka-astro:a11y-test frontend`, run on the compose network): 0 violations
  after the fixes below. Axe finds only part of WCAG; the rest is unverified
- Conventions that came out of it: `--muted-soft` is now 4.5:1 (text may use it; it was 2.8:1); `BookGrid`/`BookCard`/
  `VideoCard` take `level` = the heading above the grid + 1 (default 2, pass `level={3}` under an `h2`); the card cover link
  is `aria-hidden` + `tabindex="-1"` because the title link beside it goes to the same URL; a line-clamped title clamps on
  the `<a>`, not the heading (a `-webkit-box` parent made the link's hit box 14 px); links inside `set:html` need
  `:global()` in scoped CSS; disabled pagers are `<span aria-disabled>`, never `<a href="#">`; accessible names of buttons
  must contain their visible text (WCAG 2.5.3); `scroll-padding-top` keeps focus below the sticky top bar; `.skip-link`
  targets `main#main`; EPUB-text headings never jump more than one level (`previousOutLevel` in the OCR page)
- Known open: the Flask-served EPUB/PDF reader shells (`read.html` has `user-scalable=no`, no `lang`, no `aria-label`;
  `readpdf.html` has `maximum-scale=1`; pdf.js UI is English) and the admin UI are not audited or fixed

### Structured Data (JSON-LD)

#### Book Pages
- `url`, `name`, `author` (Person array), `image`, `inLanguage`
- `description`, `isbn`, `datePublished`, `publisher`
- `bookFormat` (always `EBook` when the book has a file: Google rejects `Book`, which is not a schema.org BookFormatType), `aggregateRating`
- `inLanguage` and `og:locale` come from Calibre's ISO 639-2 codes (`ind`) mapped to ISO 639-1 / locale
  (`id`, `id_ID`) by `languageTag()` / `ogLocale()` in `frontend/src/data/index.ts`. Add new languages to
  `ISO_639_1` there. `BookLayout` passes the locale to `BaseLayout`, which emits the only `og:locale`
- `datePublished`, `book:release_date` and the visible "Tahun" row use `reliablePubdate()`
  (`frontend/src/utils/pubdate.ts`): Calibre fills `pubdate` with the import date when a book has none, so a
  date within 31 days before `timestamp` (or after it) is treated as a placeholder and omitted
- Book descriptions use a useful Calibre comment first. Single-word classification labels and short non-sentence comments
  are not used as the meta description; the fallback is title, authors, formats and the first three categories. The
  book page no longer emits `BreadcrumbList` JSON-LD because it has no visible breadcrumb navigation.

#### Video Pages
- `/video/<id>/` emits `VideoObject` JSON-LD with `name`, `description`, `thumbnailUrl`, `uploadDate`, `embedUrl` and
  the channel as publisher when known. The page uses the video's own thumbnail for `og:image` and `og:image:alt`.
  If the source description is missing, `utils/video-seo.ts` builds a short fallback from title, source and channel
  instead of the old placeholder sentence.
- `/video-sitemap.xml` is a Google video sitemap generated from the same video list and advertised in `robots.txt`.
  It only contains videos that have a stable thumbnail URL. `/video/?q=`, `?sort=` and `?page=` are `noindex,follow`
  with the canonical pointing at `/video/`; the unfiltered first page remains indexable.

#### Author Pages
- `name`, `image`, `description`, `sameAs` (Goodreads), `url`

### Indexing

- Legacy Calibre-Web URLs are deliberately left as 404 (`/author/stored/<n>`, `/category/stored/<n>`, `/formats/<sort>/PDF/<n>`,
  `/newest/<sort>/...`, `/read/<id>/text/*.xhtml`); they were ~80% of Search Console's "Not found (404)" sample. Two shapes
  are handled: `/book/<id>/<old-slug>/` 301s to the canonical slug (`pages/book/[id]/[slug]/index.astro`), and relative
  links inside EPUB text (`Section0006.xhtml`) are unwrapped on `/read/<id>/ocr/epub/` (`unwrapRelativeLinks`) so they stop
  being crawlable dead URLs
- The 404 page (`pages/404.astro`) helps a mistyped `/book/<slug>/` instead of ending there; the status stays 404 and the page
  `noindex`, so nothing new is indexable. `suggestForBookPath()` (`utils/search.ts`) reads the slug: a trailing `-<id>`
  names a book only if that book's title shares a word with the slug (so "...-1998" is not read as book 1998), which is
  shown as "Apakah maksud Anda buku ini?" followed by that book's "Buku serupa" (the corpus similarity from
  `src/data/books/<id>.json`). Without a matching id, the slug's words (3+ letters, no digits) search the catalog index with
  OR, so one garbled word does not empty the result: "Buku yang mungkin Anda cari", up to 12. A slug with no usable
  words, or any other path, gets the plain message. The words are free text from the URL and only ever rendered through
  `BookGrid`, which escapes them. Checked with `.../temuan-tim-gabungsdfsdfan-...-1998-unknown-492/`: book 492 plus its six
  similar books
- Astro runs with `trailingSlash: 'always'`: every internal `href` and `canonical` MUST end in `/` (`/author/`,
  `/category/<id>/`, `${authorPath(a)}/`). A slashless link 301s, and a 2026-11 audit found 56% of internal links were
  slashless, which wastes crawl budget and inflates Search Console's "Page with redirect". Do not link `/osd.xml`
  (Flask serves it only under `/opds/osd`; the head link was removed after returning 404)
- A sitemap `/read/<id>/ocr/<fmt>/` URL answered `noindex` in 2026-11 because Cloudflare served a stale copy of the
  "not processed" stub (origin: `private, no-store` + `Cloudflare-CDN-Cache-Control: no-store`; edge: `public,
  max-age=15552000`, `cf-cache-status: HIT`). The cause was a Cloudflare Cache Rule matching `/read/*`; see
  "Cloudflare caching" below
- The sitemap lists `/read/<id>/ocr/<fmt>/` only for books in `frontend/src/data/ocr-ready.json`, written by
  `seed.ts` from the OCR cache (`OCR_CACHE_DIR`, set by `build-frontend.sh`): entries of the current
  `CACHE_VERSION` (read from `cps/ocr_service.py`) that are `ready` and still match the library file's name
  and size. The file is `{pdf: {<book id>: "YYYY-MM-DD"}, epub: {...}}`: the date is the cache file's mtime (entries are
  replaced atomically, so it moves only when the text changes) and is that page's `<lastmod>`. It used to be the
  book's Calibre `last_modified`, which was older than the text for 14,268 of 20,639 pages (6,132 by more than 30
  days), so a recrawl was never prompted. Book pages keep Calibre's `last_modified` (verified 2026-11-26: it equals
  the date added for 20,446 of 20,759 books, so the 12,258 dated 2026-11-23/24 are two real bulk imports, not a
  bulk touch). Pages for unprocessed books render a `noindex` stub, so they stay out of the sitemap. New OCR results
  appear in the sitemap after the next `./build-frontend.sh`; without the cache dir the previous manifest is kept
- Image sitemap: each `/book/<slug>/` entry carries `<image:image>` for `/cover/<id>/og` ONLY when the book has a
  real cover (`has_cover` in `books.json`, from Calibre's `has_cover`; 9,703 of 20,769). The other 11,066 are served a
  generated title card (`cps/cover_placeholder.py`), which is text on grey; Google's image guidance says to avoid
  generic or text-only images, so they are left out. Videos, authors and clippings have no image entries (no own image).
- EPUB text pages (`/read/<id>/ocr/epub/`, "Baca EPUB (teks)") are crawlable plain SSR HTML. The book page links them
  for every EPUB whose text extracts (`/api/read/<id>/ocr/status/epub` extracts inline, no GPU, so `available` means
  "has extractable text"); a corrupt EPUB (no `container.xml`, no text) gets no link and its API/page answer 404, not
  503. Text is extracted on the first status/page request, so a newly added EPUB is linked and readable at once; only
  the sitemap needs `./build-frontend.sh` to list it in `ocr-ready.json`. The reader notice and "0.0 detik" meta
  are shown for PDFs only
- EPUB reader extraction preserves sanitized `id` attributes (needed for in-page footnote references/backlinks like
  `href="#fn15"` / `id="fn15"`). Bump `EPUB_EXTRACT_VERSION` in `rust/backend/src/ocr_status.rs` if extraction or sanitization
  changes: cached EPUB HTML is keyed by this version and otherwise won't be regenerated.
- Reader text spacing (`pages/read/[id]/ocr/[format].astro`): Tailwind's reset zeroes `p` margins, so
  `.ocr-reader__content p` sets `margin: 0 0 0.9em` (about 15 px gap). `.ocr-footnotes p` has its own tighter margin
  (0.35rem) with higher specificity and is unaffected; do not remove the `p` rule or the text runs together
  at desktop widths where the app shell leaves room (TOC left from 1360 px when headings exist, appearance right; three columns at 1720 px), with the text column fixed at 74ch. Rails are sticky and independently scroll if tall. On smaller widths the TOC is a disclosure above the text; appearance controls remain hidden rather than adding a second mobile toolbar.
- Reader settings on the same page, kept in `localStorage` and applied by an inline `<head>` script before first paint
  (no flash): text size `ocr-font-scale` (6 steps, 85-175%) and text alignment `ocr-text-align`. Alignment is a
  two-button toggle (icons, `aria-pressed`): left (default, stores nothing) or justify, which sets
  `data-ocr-align="justify"` on `<html>` and styles `p` with `text-align: justify; hyphens: auto` (the document is
  `lang="id"`, so the browser can hyphenate). Only paragraphs are justified; headings, footnotes and `pre` keep their
  alignment. Keep the allowed values in the inline script and the page script in sync
- Reading position bar (same page, EPUB and PDF text): a sticky bar (`.ocr-progress`, under the site top bar on narrow
  screens) shows the heading path of the section being read, like gwern.net's link chain: book title › chapter ›
  subsection, each a link to its heading (`#ocr-top` is the page `<h1>`), plus the percentage of the text scrolled
  and a 2 px line under the bar. Client script only (no extra request): the path comes from the `h2-h6[id]` headings the
  page already has (levels give the nesting), the current section is the last heading at or above where a jump to a
  heading lands (`scroll-margin-top`), found by binary search over heading offsets measured on load, resize and when the
  article is resized (text size, alignment, images). A document without headings shows only the title and percent.
  Chain items are created by the script, so their styles use `:global()` inside the Astro `<style>`
- Heading look (same page): the page title is the only `h1`, document headings are demoted one level, and Tailwind's reset
  gives `h3`-`h6` the body's size and weight, so `[format].astro` styles `h2`-`h6` as a size/weight ladder inside
  `.ocr-reader__content`; without it the heading structure was invisible (only `h2` had a size)
- Download buttons (same page toolbar, "Unduh .txt" / "Unduh .md"): built in the browser from the rendered article, so the
  file is exactly what the reader sees and nothing new is requested from Flask. The API returns only sanitised HTML, so a
  small DOM walker (script in `[format].astro`) writes Markdown (`#` headings by tag level, emphasis, links made absolute,
  `>` blockquotes and footnote boxes, `-`/`1.` lists, pipe tables, `---`) or plain text (same blocks, no marks; footnotes
  and quotes indented, tables as ` | ` rows). The file starts with the title, authors, the source URL and, for PDFs, the
  OCR warning. Heading levels in the file are the page's (demoted) levels, so the document's top heading is `##` under
  the book's `#`. File name `<title slug>-<pdf|epub>.<md|txt>`. Checked in Chromium against books 21620 (PDF), 8141
  (EPUB), 7958 (PDF and EPUB): no HTML tags left, Markdown length within 1% of the article's `innerText` for the last three
- **Resolved by 2026-12-16:** a first-bytes check of all 29,364 `data` rows found every `PDF` starting with `%PDF-` and every
  `EPUB` a zip, so the wrong-type files described below are gone from the library. The guard stays for new uploads.
  Four rows still list a file that is not on disk (books 2074, 2101, 2160, 24648; 2160 has only `metadata.opf`, 24648 an
  empty folder): the first checksum pass reports them as `missing`.
- A PDF format whose file is not a PDF (68 MP3, 2 MP4, 8 saved Google Drive "virus scan" HTML pages were uploaded under
  the PDF format) gets `OcrNoTextError("File is not a PDF")` from `_check_pdf_file()` (cps/ocr_service.py, looks for
  `%PDF-` in the first KB). `/api/read/<id>/ocr/status/pdf`, the POST queue and the page answer 404, so the book page
  offers no OCR button and the job is never queued. The files themselves are left alone (`library/` is never edited);
  the fix for them is to replace or delete the format in Calibre
- TurboOCR mode comes from `TURBOOCR_MODE` (default `ocr`; `auto` keeps a PDF text layer when present). New PDF
  requests target 200 dpi, reduced for oversized pages. Neither mode nor resolution invalidates existing OCR results.
- OCR coverage (2026-11-26): 20,672 of 20,774 PDF/EPUB formats have cached text (9,249 pdf, 11,423 epub). The remaining
  formats fail permanently and must not be queued again: 78 "PDF" files that are MP3/MP4/HTML (rejected by
  `_check_pdf_file`; no longer in the library, see above), 4 PDFs the OCR server cannot open (`INVALID_PDF`: 6972, 6967, 6966, 3820), 8365
  (`PDF_RENDER_FAILED` at page 102/110; Ghostscript rasterizes those pages fine, so it is the server's renderer),
  1 EPUB with no text layer at all (1339, 53 images only), 3 junk 2 KB EPUBs (7501-7503), and 2 PDFs over the OCR
  server's page limit (`PDF_TOO_LARGE`, default `MAX_PDF_PAGES` 2000: 17326 has 3,053 pages, 17813 has 2,595). Raise
  that limit on the server (a RAGFlow deployment at `TURBOOCR_URL`) before retrying those two. Queue work through
  `POST /api/read/<id>/ocr/<fmt>` (cap 5 pending), never many at once: the server is the bottleneck
- **An unreachable TurboOCR server is an outage, not a skipped book** (2026-12-09): on 2026-12-09 03:28 UTC port 8020 on the GPU
  host stopped answering, and the scheduled scan "completed" with `0 ready, 1275 skipped, 0 failed` in under 8 s, because every
  request failed in ~200 ms and `Unavailable` counted as a skip. `OcrError::is_server_unreachable()` (the request got no answer:
  `TurboOCR request failed`, now only the `.send()` error; a client-build fault has its own text) tells it apart from a file
  the server could not read. `OcrScan` now FAILS after `MAX_UNREACHABLE_RUN` (10; was 3 until 2026-12-21) such answers in a row with "OCR server
  unreachable: ... Start TurboOCR and run the scan again" (visible on `/tasks`), and the books it did not reach stay unattempted
  and are retried by the next scan. A reader-queue job that failed this way reports `reason: "server_unreachable"` in its
  state JSON, and `/read/<id>/ocr/<fmt>/` says the OCR server cannot be reached instead of the generic failure text. HTTP
  errors, an interrupted stream and incomplete pages are NOT in this class. Test: `rust/backend/tests/ocr_outage.rs` (own binary,
  because `TURBOOCR_URL` is process-wide); with the guard disabled it reproduces the "8 skipped, Success" result
- **Idle timeout and per-book retry** (2026-12-14): the scan's `TURBOOCR_IDLE_SECONDS` (then default 120 s, from `docker-compose.yml`)
  was the whole time allowed between stream bytes, but TurboOCR reads the uploaded PDF before it sends anything, so the
  150-186 MB PDFs (28549, 28643, 28731) and 45 MB scans got no answer and were counted as an outage. A direct request for
  28857 (2.5 MB, 31 pages) succeeded in 13.7 s on a direct request. The idle timeout now defaults to
  `TURBOOCR_TIMEOUT_SECONDS` in code and compose (2026-12-14: 7200 s, because 28274 has 5,624 pages at ~1 s/page; the
  idle itself is 900 s between stream bytes), and a book whose request got no answer is retried once after 1 s before
  it counts; `unanswered` counts requests (not books) and is reset only by a success or by a server answer, not by a
  file-not-found/no-text skip. Test: `tests/ocr_outage.rs` (3 requests, 3 attempt-log lines, stop at the second book).
- **TurboOCR's own limits** (2026-12-14, read from its `/capabilities` and the GPU host's compose): request body
  `MAX_BODY_MB=512` (largest book 186 MB, fine), `MAX_PDF_PAGES=2000` (default; 17326 3,053, 17813 2,595, 28274
  5,624, 28643 >2,000 answer `400 PDF_TOO_LARGE`), PDF page area `MAX_PDF_PAGE_PIXELS_MP=40` at `?dpi=100` (covers
  ~136x189 cm, not the cause; raising it costs VRAM), image side 16,384 px / 128 MP, batch 1,024. To OCR the four
  biggest books, raise `MAX_PDF_PAGES` to 8000 on that host and restart TurboOCR, then run
  `taratsa_backend ocr-scan 17326,17813,28274,28643` (about 1 s/page: 28274 alone ~1.6 h, the 2 h client budget).
  Not verified: a run above 2,000 pages. `PDF_RENDER_FAILED` on books that worked earlier the same day (28857) is a
  degraded renderer, not a limit; restart TurboOCR. Still open: 8365 streams 110/296 pages; server reports
  `PDF_RENDER_FAILED` for 28549, 28731, 28853, 28855, 28856, 28857 at any client timeout
- **`ocr-scan` subcommand** (2026-12-14, `fac092f64` + `main.rs`): `run_scan` is the scan loop with callbacks (newest book
  ID first, then older, with each book's formats in descending order), used by
  `OcrScan` and by `docker exec calibre-web-automated /usr/local/bin/taratsa_backend ocr-scan [ids]` (comma-separated
  book ids, omit for the whole library). It exists because the admin "Scan" button needs a browser session, and it retries
  the books an outage skipped. The CLI is not a queue task (`/tasks` shows nothing) and its pushes into Luxir go
  through the running server; progress prints one "Scanning ..." line per file and the final summary.
- **The OCR scan's `/tasks` message says what is NEW** (2026-12-12): "OCR scan complete: 27453 ready, 15 skipped" made a
  rerun look like a full pass, because a cache hit and a fresh extraction both counted as "ready". `scan_book_ocr` now
  returns `Scanned { source: Cached | Extracted, page_count, pages_routed_to_ocr, processing_time_ms }`
  (`ocr_extract::extract_book_ocr_sourced`), and `OcrScan` keeps a `Summary`. The final message reads
  `OCR scan complete: N new, M already cached, S skipped, F failed (of T files). New: #<book> <FMT> "<name>"[, P p]; ...
  (first 10, then "+N more"). PDF pages: X (Y by OCR), <server time> server time. Skipped: #<book> <FMT> (<reason>); ...
  (first 5)`; a rerun with nothing new says `no new files`. While running it shows `Scanning PDF: <name> (i of T, N new
  so far)`; a cancel reports the same counts; the outage error also says how many of the finished files were new. The
  server time covers PDFs only (an EPUB's time is local parsing). Names and reasons are cut to 60 characters on one
  line. The per-file detail beyond the first 10 is in `analysis/ocr_attempts.jsonl` (one line per real extraction) and
  the log (`[ocr] Skipped book ...`). Tests: `tests/ocr_scan_summary.rs` (a rerun names only the added file), the
  `ocr_job::tests` message tests.
- **TurboOCR `feat/pp-doclayout-v4` compatibility checked 2026-12-04**: the running server advertises GPU/layout/tables/autorotate, and the branch keeps the same `/ocr/stream` NDJSON protocol (`meta`/`page`/`page_error`/`error`/`end`), page fields, `blocks` `{class, content, order_index, bounding_box}` and the same 25 class labels. Our Rust parser therefore remains wire-compatible. Not tested on that feature branch's actual candidate image with a real PDF. Its V4 model/decoder is claimed as default; output differences/quality still need corpus validation before switching the server image.
- The Flask viewer shells (`/read/<id>/<fmt>` -> epub.js/pdf.js/etc.) send `X-Robots-Tag: noindex`
  (`add_security_headers` in `cps/web.py`); do not also `Disallow` them in robots.txt or crawlers never see it

### PDF compression audit and compression (2026-12-10, single book 2026-12-11)
- `GET /admin/pdf-audit` (admin; the dashboard's "Library jobs" has the link) shows the stored report and a "Run dry
  run" form with "Largest PDFs to audit" (default 500, `0` = every PDF); the form queues the cancellable queue job
  `PDFCompressionAudit` (`rust/backend/src/pdf_audit.rs`), which appears on `/tasks` as "PDF Compression Audit".
  Report: `<OCR cache dir>/../analysis/pdf_audit.json` beside `corpus.json`; it carries `library_total` and `limit`,
  a checkpoint every 10 books keeps a cancelled or crashed run useful, and an entry whose size and mtime are unchanged
  is reused, so a rerun parses only new or changed files.
- Scope and cost: a full pass is 12,570 PDFs / 228.7 GB. Parsing is fast in release (the 5,624-page 163.7 MB book
  28274 in 4.6 s; a 92-page 163 MB scan in 0.4 s), so the 2026-12-10 "stuck at 50/12570" was a tokenizer loop, not
  volume: `iterate_operators` had no arm for a bare `)` — inline-image bytes contain them — so `index` never advanced.
  It now skips every delimiter and advances on an empty token; a test covers `") Q"`. The single queue worker still
  runs nothing else during a pass, and disk reads under host load can make `0` slow; the default 500 largest (~66 GB)
  covers every book over 100 MB. The page shows "audited of library".
- Read-only: no PDF is written. `lopdf` parses the document, and the page's content operators (`q`/`Q`/`cm`/`Do`,
  including form XObjects) give each image's real placed size, so effective dpi is exact for full-page scans and for
  the small overlays where a MediaBox guess would be wrong. A content stream this parser cannot read falls back to
  pixel size against the MediaBox (a lower bound). Images are deduplicated by object id. `BitsPerComponent 1`,
  `ImageMask` and CCITT/JBIG2 count as monochrome and are never counted as savings.
- Model: target 300 dpi (TurboOCR's own fallback floor), saving = bytes x (1 - 1.05 x min(1, 300/dx) x
  min(1, 300/dy)). A file is a `candidate` when the saving is at least 1 MiB and 10% of the file; `text-only`,
  `no-gain`, `mono` bytes and per-file image bytes are reported for everything else. Encrypted files, files over
  512 MiB and unreadable files are skipped, never estimated. The 1.05 factor is the downsample-only quality budget:
  on book 349 (24.9 MB, 120 pages) it projects 2.88 MB (11.5%) from 11.1 MB of >300 dpi images, while Ghostscript
  at QFactor 0.4 wrote 18.75 MB (-25%) only because it also re-encoded the <=300 dpi pages. Not modelled:
  Ghostscript's structural savings (duplicate/unused objects) and quality loss from re-encoding untouched images.
- Limits: inline images (`BI ... ID ... EI`), JPX and other streams this code cannot decode are counted from their
  encoded bytes and an image above 300 dpi is still a candidate; a shared image drawn at several sizes uses its
  best placement (the higher dpi). The page shows the top 100 candidates; the report holds the audited PDFs (the
  largest N, or all).
- Single book: the page's "One book" form (book ID + "Audit this book" / "Compress this book") and the per-row Audit/
  Compress buttons on the candidate table. `POST /admin/pdf-audit/book/audit` re-audits one PDF **synchronously**
  (seconds; `audit_book`, merging the entry into the stored report) and `POST /admin/pdf-audit/book/compress` queues
  `PDF Compression: book <id>` (`PdfCompress`, cancellable: Ghostscript is killed on cancel). Both need admin + CSRF;
  the book must have a PDF format and the file must exist.
- Compression is a real Ghostscript pass (`gs_command`): colour and grey images above 300 dpi are downsampled
  (Bicubic, threshold 1.0), mono (`-dDownsampleMonoImages=false`) is left alone, `-sDEVICE=pdfwrite
  -dCompatibilityLevel=1.7`. gs 10.05.1 is in the runtime image (the Dockerfile already installed `ghostscript`).
  `compress_pdf` refuses and deletes the output when gs fails (stderr tail in the message), the page count changes, or
  the result is not smaller. Measured 2026-12-11: book 349 25.0 -> 18.75 MB (25%) in 103 s, 28395 163.7 -> 135.2 MB
  (17%) in 69 s, 28274 (5,624 p) 163.7 -> 25.6 MB (84%) in 20 min.
- **`/admin/pdf-audit` leads with changing files** (2026-12-15). The page opens with "Compress a book": a book ID, the
  "Also shrink large page images" checkbox (`lossy=1`) and two buttons, **Compress and replace PDF** (`replace=1`, after
  a confirm) and **Make a copy only**. The result list ("Compression results") and the candidate table follow; a
  candidate's "Compress…" link goes to `/admin/pdf-audit?book=<id>#compress`, which fills the form. The measuring tools
  (the library dry run, the summary and "Audit one book") sit in a closed `<details>` at the bottom, opened while an audit
  is running or just queued. Copy-only runs write `<app.db dir>/processed_books/pdf_compression/<id>/<name> -
  compressed.pdf` with `result.json` (`CompressionRecord`), served by `GET /admin/pdf-audit/compressed/<id>` as an
  attachment (`private, no-store`); stored copies are not pruned. Replace runs keep no copy (see the editor note).
  Test: `pdf_audit::tests::the_page_leads_with_changing_files_and_keeps_the_audit_behind_a_fold`.
- Tests: 13 in `pdf_audit::tests` (estimate, threshold, the operator tokenizer, synthetic full-page/monochrome/144 dpi
  PDFs, an end-to-end temp library whose report is reused on the second pass, the largest-N cap, single-book merge,
  the gs argument set, record round-trip, a failing and an empty-output fake gs) plus two ignored live tests:
  `live_sample` (`PDF_AUDIT_FILES=a.pdf:b.pdf`) and `live_compress` (`PDF_COMPRESS_FILE=a.pdf`, needs gs; run inside
  the image: `docker cp` the test binary into `calibre-web-automated` and `docker exec` it).
  On real books: 349 120p 11.1 MB hi-res / 2.88 MB projected; 14397 58p 0; 25386 11p 0; 8771 (40 of 456p) 0.
- LIVE 2026-12-11 (image `calibre-web:local`; rollback `calibre-web:pre-pdf-audit-fix-20261210`): the single-book
  routes answer 303 to login anonymously and the live `live_compress` ran in the image (349, 120 pages verified). An
  authenticated browser run of the buttons was not done.
- The audit is still an estimate model (see above) and the compressor is a plain Ghostscript pass; there is no
  quality comparison or per-page report for a compressed copy.

## Caching Configuration

### Book Downloads
- `/download/<id>/<fmt>` is never cached: it authorizes, counts the hit
  (`ub.update_download` + Umami), then 302s to
  `/files/<id>/<fmt>/<version>/<sig>/<name>` (`get_download_redirect()` in
  `cps/helper.py`). `version` = `last_modified-size`, `sig` = HMAC of
  id/format/version with the app secret key
- `/files/*` (`get_signed_file()`) serves the same bytes to everyone with
  `Cache-Control: public, max-age=31536000, immutable` and NEVER counts, so the
  CDN may cache it. A metadata/file change alters `version`, so stale copies are
  never served; an old link 302s back to `/download`
- A new file version needs NO purge: `/download` recomputes `version` and redirects to a new `/files` URL, which the
  edge fetches once. The old URL keeps serving its old bytes to anyone holding that exact link. `version` includes
  `last_modified`, so a metadata edit also creates a new URL (the file is fetched and cached again). Purge
  `/files/<id>/*` in Cloudflare ONLY when a book is deleted (cached copies stay reachable until evicted) or a file is
  replaced on disk without Calibre updating `last_modified`/size
- Kindle/Kobo clients and the Google Drive path skip the redirect and use the
  old direct `get_download_link()`
- **Cloudflare**: a dashboard Cache Rule must NOT match `/download/*`
  (a cached 200/302 there bypasses the counter). Cache `/files/*` only
- **PDF reader file** (`get_pdf_reader_url()` in `cps/helper.py`, used by `read_book()` -> `readpdf.html` `pdf_url`): the
  viewer loads the signed `/files/<id>/pdf/...` URL, NOT `/show/<id>/pdf`. `/show/*` is `private, no-store` by design, so
  every reader of a popular book re-streamed the whole PDF through Flask (book 4644, a 4.8 MB report that went viral:
  ~250 reader loads and ~200 file serves in 5 minutes from 165 IPs kept the single gevent loop at ~70% CPU and made
  `/healthz/live` take 1-4 s). `/files` is the same bytes, edge-cached (`cf-cache-status: HIT` on Range requests), supports
  Range, and never counts a download, which is right for viewing (counter stays at 185 across a reader session). Google
  Drive and books without a PDF format keep the `/show` URL. `/show/<id>/<fmt>` is still used by the other readers
  (txt, cbr, djvu, audio) and by the EPUB reader's routes. The reader PAGE (`/read/<id>/pdf`, ~55 KB, 30-300 ms) is
  still rendered by Flask on every load because it carries the session CSRF token and must not be cached
- **Search engines index the raw PDFs**: `/files/<id>/<fmt>` is the stable canonical URL (stored bytes, no export,
  `Cache-Control: public, max-age=3600`). The signed `/files/<id>/<fmt>/<version>/<sig>[/<name>]` downloads stay
  cacheable capability URLs, but their `Link: rel="canonical"` names the stable URL, so Google consolidates instead
  of following a version that changes with every metadata edit. No `X-Robots-Tag` on files; only the viewer shells
  carry it. EPUB is a ZIP container and is not a Google-indexable document format: its discovery surface is the
  HTML text page `/read/<id>/ocr/epub/` (linked from the book page and sitemapped when ready).
- The sitemap (`file-urls.json`, written by `seed.ts` from `metadata.db`; only visible books, pdf/epub only) uses the
  same stable URLs. ~27.4k file URLs. Cloudflare copies cached before the switch still carry the old signed canonical
  and headers, so purge `/files/*` after deploying a canonical-shape change.


### Cover Images
- `Cache-Control: public, max-age=86400` (1 day) from Caddy's `@covers` block; the URL carries no version, so a changed
  cover stays stale up to a day in browsers and at the edge. Cloudflare previously rewrote `/cover/<id>` to 14 days
  (see "Cloudflare caching")
- `Vary: Accept, Accept-Encoding`
- WebP served to supporting browsers via `?fm=webp` or `Accept` header
- **Cover WebP quality is explicit** (`WEBP_QUALITY` = 80 in `rust/backend/src/thumbnail_job.rs`; every writer goes through
  `thumbnail_job::convert_webp`/`write_thumbnail`: thumbnails, `cover.webp` on upload and on demand). ImageMagick's
  default quality wrote files about 1.7x the size of q75 on 40 real covers (1.5x for quality-88 JPEG sources, 2.7x for
  quality-100 ones; production thumbnails had a median of 36 KB at ~353x510). The on-demand original used a LOSSLESS
  encoder (`image`'s `new_lossless`), the library's `cover.webp` files (13.5k, 4.3 GB, median 154 KB) are the result. Only
  NEW files use q80: existing cache and `cover.webp` files are untouched until deleted, so regenerate on purpose (delete the
  `cover_<id>_r*.webp` and `cover.webp` you want redone; `library/` is never touched by agents, ask first). Placeholder
  cards stay lossless (flat colour, median 4.9 KB).
- **Thumbnail store is WebP-only (2026-12-11).** The nightly job pre-generates
  `cache/thumbnails/cover_<id>_r{1,2,4}.webp` from `cover.jpg` (via a temporary JPEG so the WebP recipe is unchanged)
  and removes a stale `.jpg` fallback instead of rewriting it; `cover.rs` generates that `.jpg` on demand for clients
  that do not accept WebP (`Accept: */*` counts as accepting it). The `thumbnail` rows stay (generated_at, resolution
  set, delete bookkeeping); their `filename`/`format` columns are legacy and unread — `.jpg` is the file extension and
  `image/jpeg` the MIME type, so the old `jpg` vs `jpeg` split has no behaviour. The legacy UUID- and `book_*`-named
  files and the stale placeholder cards were deleted (83,175 + 35,624 files): `cache/thumbnails` 9.0 GB -> 2.5 GB
  (49,517 WebP, zero JPEG) and `cache/placeholders` 385 MB -> ~3 MB; public jpgs are no longer pre-written.
- **AVIF was benchmarked and NOT adopted (2026-12-04)**: 150 covers, Pillow 12.3, SSIM on luma. At the same SSIM AVIF is
  about 0% (sm 255h), +1% (md 510h) and -7% (lg 1020h) the bytes of WebP q75, with 2-8x the encode time (31/50/88 ms vs
  4/12/39 ms) and 1.5-2x the decode time; matching WebP's size needs AVIF q40-50, which lowers SSIM (p10 0.89-0.93 vs 0.96).
  Revisit only for `lg`/the full cover, with `Accept: image/avif` negotiation and its own cache. Not measured: a
  perceptual metric (SSIMULACRA2), page load on throttled networks.
- **The nightly "Generate Cover Thumbnails" task was the busiest thing in the app** (found 2026-11-28 by sampling threads: the
  Flask web thread used 2% of a core, the task worker `Thread-4` 85% for ~5 minutes at 04:00 UTC, while it generated 7 files
  for 13,159 books). Cause: `thumbnail` (44,030 rows) had no index, and the task runs about four lookups per book
  (`get_book_cover_thumbnail` x3 for the WebP pass, `get_book_cover_thumbnails` x1), each a full scan of 5.1 ms (15.5 s of
  the 25.1 s profiled for 1,000 books was inside `sqlite3.Cursor.execute`). `ub._ensure_thumbnail_index()` now creates
  `ix_thumbnail_entity (type, entity_id)` at startup (`CREATE INDEX IF NOT EXISTS`, ~0.01 ms a lookup). Measured on copies of
  `app.db`, the library and the cache (writes stubbed, the scratch app's own task queue disabled): the full pass over all
  13,159 books went from an estimated 331 s to 50 s, 9 thumbnails to update either way. The remaining 50 s is SQLAlchemy ORM
  overhead (one query per check, 53k queries); loading the thumbnail rows once per run would remove most of it, and was not
  done. The index is NOT unique on purpose: 517 (book, resolution, format) groups are duplicated by earlier runs (499 `jpeg`),
  and deleting them is a data fix. LIVE since 2026-11-28 ~04:30 UTC (image `calibre-web:legacy-index`, rollback
  `calibre-web:pre-legacy-index`): the index exists in production and `EXPLAIN QUERY PLAN` uses it. The first 04:00 run
  after the deploy is 2026-11-29; its duration was not measured yet.
- **Generated covers**: a book with no cover (`has_cover = 0`, or its `cover.jpg` is missing) gets a title + publisher
  card from `cps/cover_placeholder.py` (Pillow only, bundled Open Sans, neutral grey card, near-black type, no colour,
  2:3, import-linter contract `cover-placeholder-is-pure`). It is rendered on demand by `get_cover_on_failure()` in
  `cps/helper.py` at the SAME URLs as real covers (`/cover/<id>`, `/cover_thumb/<id>[/sm|md|lg]`, `/opds/cover/<id>`),
  so every consumer (Astro cards, book page, search, OG image, sitemap image, OPDS) needs no special case and
  `seed.ts` always emits `/cover_thumb/<id>` and `/cover/<id>/og`. Each card is rendered ONCE and kept on disk:
  `cover_placeholder.render_persisted()` writes `cache/placeholders/<sha256(title \\0 publisher \\0 height \\0 fmt)[:32]>.<webp|jpg>`
  (atomic tmp + rename; a failed write only costs a re-render), and the Rust backend computes the same name
  (`cover::placeholder_name`) and serves that file itself (2026-11-28), so a repeat costs Flask nothing and a crawler
  sweep does not re-render thousands of cards. The hash recipe is a contract between `cover_placeholder.cache_name` and
  Rust: change one without the other and Rust just misses and proxies (Flask re-renders), never serves a wrong card.
  Placeholder responses carry no ETag/Last-Modified/`Accept-Ranges`, so Range and conditional requests are ignored
  (checked live); `/cover*` answers `max-age=86400` + `Vary: Accept, Cookie`, `/cover_thumb*` `max-age=604800` +
  `Vary: Accept-Encoding, Cookie` (the thumb route overrides). Only an unknown/invisible book id still
  gets the static `generic_cover.jpg`, so nothing about hidden books leaks. A retitled or republished book gets a NEW
  file name; the old one is left behind (nothing prunes `cache/placeholders` yet). To change the look edit
  `cover_placeholder.py` (the whole template is that one file); a new look reaches browsers/CDN within a day. Titles
  are HTML-unescaped and `_` turned into spaces (several coverless titles are slugs or contain `&amp;`).
  Checked 2026-11-28 on a throwaway image with copies of `app.db`/`metadata.db` (no book files): 2,702 responses over 120
  coverless books × 10 URL shapes × both `Accept` values, plus HEAD, `Range` and `If-None-Match`, were identical between
  Flask and Rust in status, headers and bytes. A cached card takes Flask 22-54 ms and Rust 2-7 ms. LIVE since 2026-11-28
  ~05:55 UTC (image `calibre-web:placeholder-live`, rollback `calibre-web:pre-placeholder`; no Caddy change, `/cover*` was
  already Rust-first). On production, the first request for a card took 100 ms and was proxied to Flask (one access-log
  line, the card stored), the second was answered by Rust in 3.7 ms with no Flask request, and both bodies were
  byte-identical. Cards for books real traffic asked for appeared in `cache/placeholders` within minutes of the deploy.
  A Cloudflare edge copy of a card stays for up to a day (`age` 14134 s observed), so an old-looking card right after a
  deploy is the edge, not the origin. Flask's access log reports ~666 bytes more than the card's `Content-Length` for
  these proxied responses; the bodies are identical (checked with `cmp`), so it is a logging artefact, not a difference.
- **Error responses are not cacheable at the origin** (changed 2026-11-20, after the 2026-11-18 outage): the `/cover*`
  rule in the production Caddyfile sets `Cache-Control: public, max-age=86400` only inside `handle_response` for
  `status 2xx`, and `no-store` for 3xx/4xx/5xx. A plain `header @covers >Cache-Control ...` applied to every status, so
  Cloudflare cached ~160 cover 500s for a day after Flask had recovered. Write it as `header >Name "v"` inside
  `handle_response ... { ...; copy_response }`: `header_down`, `copy_response_headers` or a bare `header Name` either do
  not apply there or emit two `Cache-Control` lines. Test a Caddyfile change on throwaway ports with the production
  image (`caddy-caddy:latest`) against Flask before reloading (backup: `/home/devuser/backups`)
- **Cloudflare still has its own TTL by status code.** A 404 cover answered `no-store` +
  `Cloudflare-CDN-Cache-Control: no-store` by the origin was still served from the edge as `cf-cache-status: HIT` with
  `max-age=14400`. Whether the same applies to 5xx was NOT tested (a 500 cannot be produced safely on production), so
  after any backend outage `curl -I` a few cover URLs without a query string and purge by URL if they show a cached
  error. Check Cloudflare's Cache Rule "books cover caching" for per-status Edge TTLs
- `Onion-Location` appears twice on every Flask response behind Caddy: Flask adds it from `ONION_LOCATION` and the
  `pustaka.taratsa.id` Caddy block adds it too. Pre-existing and harmless; drop one source to tidy it

### Cloudflare caching
Cache policy lives in Caddy and the app, not in Cloudflare (decided 2026-11).
- NO Cloudflare Cache Rule, Page Rule, Transform Rule or Browser Cache TTL override may match `/read/*`, `/download/*`,
  `/show/*`, `/send/*`, `/api/*`, `/ajax/*`, `/admin*`, `/login`, `/me`, `/opds*`, `/kobo/*`. The origin already sends
  `private, no-store` + `Cloudflare-CDN-Cache-Control: no-store` for them. A rule matching `/read/*` made the edge
  serve ONE cached reader shell to every visitor (same CSRF token, same saved bookmark) and rewrote the browser TTL
  to 180 days; on `/download/<id>/<fmt>` that header lets a browser skip the server, so the counter misses repeats
- Verify after any Cloudflare change: `curl -I` on `/read/<id>/pdf`, `/read/<id>/ocr/pdf/` and `/download/<id>/pdf`
  must show `private, no-store` and no `cf-cache-status: HIT`; two anonymous fetches of `/read/<id>/epub` must carry
  different `csrf_token` values
- Already cached correctly at the edge: `/files/*` (immutable, 1 year) and `/_astro/*`. Extensionless `/cover*` and
  `/series_cover*` are `DYNAMIC` unless a Cache Rule "Eligible for cache, respect origin headers" matches them
- Resolved 2026-11-17: the 180-day `cache-control` on `/read/*` and `/download/*` (and 14 days on `/cover/*`) came from
  three Cloudflare "Modify Response Header" overrides ("override books download/cover/read caching ttl"), a separate
  list from Cache Rules. They are disabled; do not re-enable them. Keep the Cache Rules `books caching` (`/files/*`,
  immutable) and `books cover caching` (Edge TTL = origin header) ENABLED: `.epub` files and extensionless `/cover*`
  URLs are `DYNAMIC` (uncached) without them

## Environment Configuration

Copy `.env.example` to `.env` and configure:
```bash
HARDCOVER_TOKEN=      # Optional: Hardcover API token
WEBHOOK_TOKEN=        # Optional: Frontend rebuild webhook token
```
