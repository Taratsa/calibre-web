# Calibre-Web Fork Notes

## Repository Info
- This is a forked repository from upstream (https://github.com/janeczku/calibre-web)
- Branch: `taratsa` (custom modifications for Taratsa deployment)

## Deployment Pipeline

### Docker Stack
Services defined in `docker-compose.yml`:
- `calibre-web-automated` - Flask app (Calibre-Web backend)
- `rebuild-watcher` - Watches Calibre DB, auto-rebuilds frontend on changes

Backend base image: `python:3.15-slim-bookworm` (GA, set via the
`PYTHON_VERSION` ARG in `Dockerfile`). The `builder` and `runtime` stages share
that ARG, so a version change keeps the `/lsiopy` venv ABI-compatible; never pin
the stages to different Python versions.

```bash
docker compose build        # Build all images
docker compose up -d        # Start all services
docker compose logs -f      # View logs
docker compose up -d --build rebuild-watcher  # Force rebuild watcher
```

### Flask App (`calibre-web-automated`)
Serves API endpoints: `/admin/*`, `/login*`, `/logout`, `/me`, `/register*`, `/remote_login*`, `/read/*`, `/show/*`, `/download/*`, `/send/*`, `/ajax/*`, `/table`, `/downloadlist`, `/cover/*`, `/series_cover/*`, `/opds`, `/opds/*`, `/kobo/*`, `/.well-known/*`, `/metrics`, `/feed.xml`, `/osd.xml`, `/index.xml`, `/robots.txt`, static files under `cps/static/`.

- **Health check**: `curl --max-time 25 /healthz/live`, interval 30 s, timeout 30 s, 4 retries. Flask is ONE gevent loop,
  so a traffic spike or a bulk import makes the endpoint answer in 1-4 s and now and then past the old 10 s timeout (2 of
  5 consecutive checks timed out on 2026-11-24 with CPU at 100%). Slow is not dead; nothing restarts a container on
  `unhealthy` here, so the check is a status signal, not a trigger. Diagnose a busy Flask by thread: the `python3`
  main thread is the web loop, `Thread-N` is the task worker (OCR, thumbnails, duplicate scans)
- **Language codes stay Calibre's** (`cps/isoLanguages.py`): the library stores ISO 639-2 terminologic codes (`nld deu
  fra msa zho ces ...`), and Calibre's own `canonicalize_lang()` accepts exactly those (it returns None for the
  bibliographic aliases `dut ger fre may chi cze ...`; all 424 codes in `rust/backend/src/language_names.tsv` pass it). By decision
  (2026-11-24) the upload path does NOT translate aliases: an upload whose metadata says `dut` is reported as "'dut' is
  not a valid language" and gets no language. An earlier version mapped the 20 aliases to their terminologic twins;
  every target was a Calibre-valid code, so it stored nothing foreign, but it was removed to keep the app strictly on
  Calibre's own vocabulary. The `hermes` bulk import is the source (116 such errors in 2 hours): fix it to send
  `nld`/`deu`/`fra`/`msa`, or set the language in Calibre afterwards

### Rebuild Watcher (`rebuild-watcher`)
- Polls `metadata.db` every 5 seconds for changes
- Debounces 10 seconds before rebuilding
- Runs `seed.mjs` + `astro build` in Docker
- Outputs to `./frontend/dist/`
- Environment variables (see `.env.example`):
  - `CALIBRE_DB_PATH` - Path to metadata.db
  - `APP_DB_PATH` - Path to app.db
  - `FRONTEND_OUTPUT` - Output directory
  - `WEBHOOK_TOKEN` - Token for rebuild webhook
  - `DEBOUNCE_SECONDS` - Wait after DB change (default: 10)
  - `POLL_INTERVAL_SECONDS` - DB check frequency (default: 5)

### Static Frontend (Astro)
Built by `rebuild-watcher` or manually via:
```bash
./build-frontend.sh
```

Output served by Caddy from `/srv/frontend/dist` (mapped from `frontend/dist/`).

- **`frontend/src/data/books/` is NOT tracked** (changed 2026-11-27, `.gitignore`). The ~24.5k per-book JSON files are
  reseed output (`seed.mjs`, rewritten wholesale on every run), and committing them made a reseed commit ~15,000
  changed paths: `commit.draft()` ran for 5+ minutes at 90% CPU and 1-2 GB three times (2026-11-24, 11-25, 11-27).
  They still exist on disk and are baked into the image by `./build-frontend.sh`, so nothing changes at runtime.
  A fresh clone has NO `books/` directory: run `./build-frontend.sh` (or `node scripts/seed.mjs`) before building the
  frontend image. The other snapshots (`books.json`, `authors.json`, `book-slugs.json`, `legacy-book-slugs.json`, ...)
  stay tracked; `book-slugs.json` is copied into the Flask image. Old commits keep the per-book history

### Video Transcripts (`/video/<id>/`)
- The video page renders a collapsible "Subtitel" section from
  `frontend/src/data/video-transcripts/<id>.json` (`{lang, lines: [[sec, text]]}`);
  absent/empty file means no section. Loader: `frontend/src/data/video-transcripts.ts`
- Generate with `bun run enrich:video-transcripts` (needs `yt-dlp`; YouTube
  blocks datacenter IPs, so run from an unblocked IP or pass `--cookies cookies.txt`).
  Resumable; no-caption videos get `lines: []` (`--retry-empty` to retry)
- Transcripts are read at SSR time from `src/data` (copied into the runtime image),
  so new files need an image rebuild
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
- **Location**: `cps/helper.py:1245-1246`
- Anonymous downloads are now tracked (user_id=0)
- Previously only authenticated users were tracked
- Hot Books section now includes all downloads
- user_id=0 rows reference the `__anonymous__` sentinel user (id=0), inserted
  idempotently at startup by `_ensure_anonymous_downloads_user()` in `cps/ub.py`
- **Counter policy (decided 2026-10-18)**: bot/crawler downloads COUNT (no UA
  filtering), historical counts are kept as-is (no rebaselining), no scheduled
  reseed of `popular.json`, and incomplete/aborted transfers COUNT (the
  increment runs when the response is built, before streaming finishes)
- **FK policy**: foreign keys are enforced ONLY on the dedicated download
  counter engine (`PRAGMA foreign_keys=ON` via the connect listener in
  `cps/ub.py`), which is why the `__anonymous__` row must exist. App-wide
  enforcement stays OFF: `audit_log` and other children keep referencing
  deleted users, so global FK would break `_delete_user`.
- `/downloadlist` excludes user_id=0 from its per-user join (and the alphabet
  list) and renders the anonymous total as its own bucket instead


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

### OPDS in Rust (2026-11-29, written: deploy pending)
- `rust/backend/src/opds.rs` serves the anonymous guest's feeds: `/opds`, `/opds/`, `/opds/osd`, `/opds/new`, `/opds/rated`, `/opds/stats`,
  `/opds/books[?offset]`, `/opds/books/letter/<x>`, `/opds/author[?offset]`, `/opds/author/letter/<x>`,
  `/opds/author/<id>`, `/opds/publisher`, `/opds/publisher/<id>`, `/opds/category[+letter]`, `/opds/category/<id>`,
  `/opds/series[+letter]`, `/opds/series/<id>`, `/opds/formats`, `/opds/formats/<fmt>`, `/opds/ratings[/<id>]`, `/opds/language[/<id>]` and `/opds/search…`; `/opds/stats`
  returns read-only JSON counts from `books`, `authors`, `tags` and `series`. The four `/opds/cover…` aliases go
  through `cover.rs` (Flask's `get_book_cover(book_id)`: always the original JPEG, no `Accept` negotiation). Everything
  else under `/opds/` stays on Flask through `opds_guard.rs`, which keeps the 2FA refusal.
- **Byte parity, not just equivalence**: the Atom output copies the templates' Jinja white space (block tags at column 0,
  `trim_blocks` off), MarkupSafe escaping and werkzeug path quoting; gettext strings come from the app's own catalogs
  (`messages.mo`, read by a small MO parser, `en`/`id` only; any other negotiated locale goes to Flask). Compared
  against live Flask on 50 URLs (root, osd, new + offsets, letters incl. `%22`/`%23`, author/publisher/category/series/
  formats indexes and datasets, covers, proxied feeds), 0 body or status differences, with and without
  `Accept-Language: id-…`. On the search feed: same bytes on 16 queries (multi-word, wildcards, `+`, quotes, empty).
- **The guest gate (`opds::gate`) refuses: a cookie, `Authorization`, reverse-proxy login, anonymous browsing off, Google
  Drive, a restricted column, **any custom column** (Flask prints it in every entry), a guest with archived books, a
  locale outside `en`/`id`, and the feeds not ported (`hot` deletes download rows, `discover` is random,
  `shelfindex` is per-user; `readbooks`/`unreadbooks` are retired to a Rust 404, see below). `/opds/stats` is the public JSON count
  endpoint; it reads `books`, `authors`, `tags` and `series` read-only. A failed query or an odd offset
  (`?offset=abc`, Flask 500) goes to Flask too; `/opds/rated` is now the deterministic public exception and filters
  `ratings.rating > 9` with the same guest visibility query.
- **Search** ports `search_query` + `get_search_results`: LIKE over title, every author word, tags, series, publishers,
  ordered by `books.sort`, with `limit+1` total estimate. It narrows the scan with the trigram index (`books_fts` in `app.db`),
  which `fts_index::ensure_fresh` (port of `_rebuild_fts_index`, same schema, row SQL and `COUNT(*)|MAX(last_modified)`
  fingerprint, `metadata.db` attached read-only) rebuilds in Rust when the fingerprint is stale (~1.8 s for 24.6k books on
  a copy; a fresh check ~9 ms). Only an index that cannot be built or read falls back to the plain LIKE scan. A Rust `lower()` (Unicode, like
  `create_functions`' `lcase`) is registered on the metadata connection. Warm: ~15 ms vs Flask ~220 ms.
- **OPDS 2.0** answers the same URLs when `Accept` ranks `application/opds+json` above `application/atom+xml` (a bare
  `*/*` stays Atom): `navigation` for index/letter/entity feeds, `publications` for book and search feeds, Readium
  metadata (`@type` Book, `identifier` urn:uuid, `author`, `language` as BCP47 via the 11-code Calibre map,
  `modified`/`published` in RFC3339, `subject`, `belongsTo.series`, `description`), `images` and an acquisition link
  with `http://opds-spec.org/acquisition/open-access` (the spec's short `download` relation is absent from the published
  schema's enum). Pagination is `numberOfItems`/`itemsPerPage`/`currentPage` plus first/previous/next/last links. Every
  Rust JSON feed validated with ajv against `specs.opds.io/schema/feed.schema.json` (and the Readium graph it
  references). An empty result has no publication to list, so the feed offers the templated search link as `navigation`
  (the schema requires one non-empty collection). `/opds/osd` has no 2.0 form and stays Atom.
- Capability limits (documented, not worked around): `/opds/hot` and `/opds/discover` are not ported even for a guest
  whose sidebar shows them.
  `/opds/language` and `/opds/language/<id>` are Rust's only when the sidebar has the language bit (Flask 404s otherwise) and
  the id is a plain decimal; names come from the ISO table for the `en`/`id` locale (`Unknown` for a code outside it), sorted by
  name; a guest bound to one language gets only that row, and a missing row goes to Flask. Tested only, not compared with live Flask.
  `/opds/ratings` and `/opds/ratings/<id>` are Rust's only when the sidebar has the rating bit (Flask 404s otherwise) and
  the id is a plain decimal; labels are Flask's `{} Stars` over a ten-place Decimal (`4.0000000000 Stars`, `0E-10 Stars`).
  The navigation list is tested only, not compared with live Flask (the live guest sidebar has no rating bit). `/opds/rated` is Rust's only when the guest's sidebar has the best-rated bit (Flask 404s otherwise, so
  Rust hands the request over); it lists books with a rating above 9 (`ratings.rating > 9`, i.e. more than four stars),
  newest `timestamp` first. OPDS 2.0 is Rust-only output: Flask never produced it, so there is no parity baseline.
- The production Caddyfile already sends `/opds /opds/*` to Rust first with Flask as failover (its comment there still
  says "OPDS feeds and downloads stay Flask's" — stale, update on the next Caddy edit).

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
- **Passages from inside the books on the catalog page** (2026-11-27): a plain query (no advanced criteria, page 1) with
  fewer than 5 catalog matches also asks Manticore (`searchFulltext`, the same call as `/search/text/`) and shows the
  best 3 passages under "Juga ditemukan di dalam teks buku", with a link to the full list ("Lihat N buku"). A Manticore
  failure only hides the block (logged as `[fulltext]`); the catalog result never waits on it beyond the 6 s timeout of
  `fulltext.ts`. The rendering helpers (`highlight`, `where`) live in `frontend/src/utils/fulltext-snippet.ts`, shared
  with `search/text.astro`. Checked live: "pembebasan nasional rakyat tertindas" has 0 catalog hits and shows 3 passages
  plus "Lihat 24 buku" (the same 24 as `/search/text/`); "Keluarga Besar" (7 catalog hits) and a nonsense word show none.

### Backend search (OPDS, `/ajax/listbooks`, legacy UI)
- `cps/db.py:search_query()` keeps the `ILIKE '%term%'` OR-query as the
  source of truth, now narrowed by a trigram FTS5 prefilter
- The index lives in `app.db` (`books_fts` + `books_fts_meta`), never in
  `library/`; `CalibreDB._rebuild_fts_index()` attaches `metadata.db`
  read-only and rebuilds (~200 ms) when the fingerprint
  `COUNT(*)|MAX(last_modified)` of `calibre.books` changes (checked per
  search, so external Calibre edits are picked up)
- Parity invariant: for eligible terms every LIKE hit is an FTS hit
  (verified exhaustively over the catalog vocab), so the FTS ids only narrow
  the scan and an empty candidate set skips it entirely (miss queries ~25 ms)
- Terms with LIKE wildcards (`%`/`_`), words shorter than 3 chars, or
  control characters bypass the prefilter (trigram cannot cover them); any
  index/FTS error falls back to plain LIKE
- Searchable custom columns disable the prefilter (they are not indexed);
  with them configured the query is exactly the old LIKE query

### OPDS search pagination
- `/opds/search/<path:query>` returns `config.config_books_per_page` entries
  per page with `rel="next"`/`rel="previous"` links (`?offset=N`); it no
  longer renders every hit in one Atom page
- `/opds/search?query=...` 302-redirects to the path variant (canonical;
  `feed.xml` builds next/prev from `request.path`, which would drop `?query=`)
- `cps/templates/feed.xml` supports a `link_query` base for those links

### Full-text search (inside the book text, Manticore)
- `/search/text/` (Astro, SSR, `noindex`) searches the OCR/EPUB text itself and shows the best passage per book with
  highlighted matches, where in the book it sits ("sekitar 45% dari buku", chunk number / last chunk of that format,
  `lastChunks()`) and a link to `/read/<id>/ocr/<fmt>/`. There is no format filter (removed 2026-12-05: it narrowed
  books only and the page now also shows videos; a stray `?format=` is ignored). The catalog search (`/search/`, titles/authors/tags) is separate and unchanged. The same
  query also searches video titles and subtitles (2026-12-05): one page, one query box, no corpus switch. Book and
  video results render on the same result page in two groups ("Teks buku", then "Video & subtitle"), each with its
  own count line, hits and pager (`page` pages books, `vpage` pages videos; both indexes are 20 per page, 25 pages
  max). The syntax help is shared. Ranking is not merged across the
  two indexes because `weight()` scores are index-local and not comparable
- **Search UI (shared)**: `components/SearchTabs.astro` ("Katalog" / "Di dalam teks") sits above the form on both pages and
  carries the current `q` to the other mode, so the same words can be re-run. The sidebar box is ONE input with two
  submit buttons ("Katalog" = form action `/search/`, also the Enter default; "Di dalam teks" = `formaction="/search/text/"`)
  plus the "Pencarian lanjutan" link. The catalog results page links "Cari "<q>" di dalam teks"; the empty state says
  the catalog only covers titles, authors and categories. The text start page shows example queries, a collapsible
  syntax help (open only before the first search) and the number of searchable books (`searchableBooks()`, one cheap
  query, start page only). Controls are at least 36-44 px high (measured at 390/820/1365); `autofocus` only on an empty
  search. The advanced panel on `/search/` is grouped into fieldsets (Judul dan pengarang / Jenis buku / Urutan), shows
  a count badge of active criteria on its summary, and has its own "Terapkan" button so the submit does not scroll away
- Engine: **Manticore Search 32.1.3** (`manticore` service in `docker-compose.yml`, container `pustaka-manticore`,
  volume `manticore_data`, `mem_limit: 3g`). It has NO authentication, so it only joins the internal `search_net`
  network (Flask + Astro + Manticore, no route out, no published port); never publish 9308. The decision came from a
  benchmark on the real corpus (745,872 chunks): 1.0 GB index (Meilisearch 8.9 GB, FTS5 2.05 GB), 138 s build
  (Meilisearch 803 s), replacing one book in ~80 ms (Meilisearch 66 s), 237 q/s with 8 clients. Rejected: SQLite FTS5
  (23 q/s and p95 1.9 s at 2x size, one gevent worker would block), Meilisearch (index size, 10-word query cap, 65,535
  positions per field, slow updates)
- **Layout and writer are Rust since 2026-11-30**: `rust/backend/src/fulltext.rs` (pure: table `text_chunks(body, book,
  fmt, seq)`, one document per ~900 characters cut on paragraph boundaries, id = `book*1_000_000 + format*500_000 +
  seq` (EPUB=0, PDF=1), so one format or one book is a contiguous id range deleted without a scan; table options
  `min_infix_len=2` (needed for `fuzzy=1`), `index_exact_words=1`), `src/manticore.rs` (reqwest: 2 s connect, 8 s
  query, 120 s write, bulk 1000, one lock per book) and `src/fulltext_index.rs` (the rebuild). `tests/data/fulltext.json`
  holds Flask's own chunker output for nine documents (`cps/fulltext.py` is deleted); the splitter itself lives in the
  shared `rust/text_html` crate, also used by the corpus statistics, so both cut a document the same way. Reader:
  `frontend/src/utils/fulltext.ts` (server-side only, `MANTICORE_URL`)
- **Parity, checked on the real corpus**: book 19235 (PDF, 3.97 MB text) indexed by Rust through its internal endpoint
  produced 2,961 chunks whose ids, `book`/`fmt`/`seq` attributes and bodies are identical to `cps/fulltext.chunk_text`
  of the same cached text (hash equal). A second replace of the same book left the same rows; `delete-format` cleared
  the range. On a three-row synthetic library the admin button's job reported 2 indexed, 1 without text, 1 removed and
  Manticore ended with exactly the two live books
- Index upkeep (derived data; the OCR cache stays the source): `extract_book_ocr()` calls
  `cps/fulltext_client.replace_format_later()` right after it caches fresh text (a daemon thread, never fails the OCR
  job); `delete_whole_book()` and a deleted format call `delete_*_later()`. Those are HTTP pushes to
  `POST /internal/fulltext/{replace,delete-book,delete-format}` on the Rust process beside Flask (127.0.0.1:8084,
  `RUST_BACKEND_URL` overrides). The endpoints are **loopback only** (Caddy reaches the process from another container,
  so a 127.0.0.1 peer proves a local caller; anything else gets 403) and the writer reads the cache itself, so Flask
  and Rust cannot disagree about what was indexed. A failed push is logged and healed by the next full rebuild
- The rebuild: the dashboard button "Rebuild Full-Text Index Now" posts `/fulltext/run`, answered by Rust
  (`src/fulltext_index.rs`: admin + CSRF `X-CSRFToken`, one job at a time, 409 while one runs, `GET
  /admin/fulltext/status` returns `{running,total,done,progress,indexed,skipped,removed,message}`). It walks every
  PDF/EPUB `data` row, indexes BOTH formats of a book, skips formats without cached text, then removes the books that
  have left the library. 4 writers (`buffer_unordered`), the measured optimum. ~250 s for 8,386 formats. After a bulk
  reindex run `optimize index text_chunks option cutoff=1, sync=1` (~140 s) to merge to one disk chunk (1.19 GB). A
  write while Manticore is down is lost until the next full rebuild
- OCR cache housekeeping: a cache file is `<book id>-<sha256 of the request>.json`, so a `CACHE_VERSION` bump, a layout
  version bump or a changed source file writes a NEW name. `extract_book_ocr()` calls `_prune_superseded()` right
  after a successful `_save_cache()` and deletes the other files of the same book and format (a file that does not
  parse is left alone; a failed delete is logged, never fails the job). Before this (2026-11-26) nothing deleted them:
  1,544 stale files (231 MB of 1.6 GB) were removed by hand. Books never re-extracted keep their old-version file, and
  files of books deleted from the library are not pruned. The cache is large because it IS the text: 1.22 G characters
  (EPUB 11.4k files 149 MB; PDF 9.4k files 1.14 GB, median file 10 KB, p90 176 KB, largest 4 MB), HTML markup only 7%
- Query syntax (`matchExpression()` in `frontend/src/utils/fulltext.ts`, the only copy): all words must be in ONE passage,
  `"exact phrase"`, `-word`, `-"phrase"`; 7+ plain words need 60% of them (a pasted sentence); every Manticore
  operator is stripped; max 200 characters, 12 words. When a SHORT query's exact words match nothing (6 terms or
  fewer; a phrase counts as its words) it is retried with `fuzzy=1, distance=1` (typo tolerance; distance 2 made
  "zzzxqj" match a real book). Longer queries skip the retry: their quorum already tolerates missing words, and
  expanding every term made a 12-word sentence take 3.2 s. Counts are exact (`count(distinct book)`) but only the top
  500 books can be paged
- Failure: `/search/text/` answers 503 + `Cache-Control: no-store` when Manticore is down (middleware.ts only rewrites
  200 HTML), and the rest of the site keeps working. Do not add `/search/text/` to the sitemap; it is `noindex`
- Limits: OCR damage in the text ("provinsinusa", "diff erance") is found only when typed that way; no stemming (the
  word "buruh" does not match "perburuhan"; use fuzzy or a longer word); snippets are plain chunks, not page-accurate
  anchors (the reader has no passage anchors, so a hit opens the book's text page)

### Video and subtitle search (same page as the text search, 2026-12-04; results combined 2026-12-05)
- `pages/search/text.astro` queries both corpora for the same `q` in parallel: `frontend/src/utils/fulltext.ts` and
  `frontend/src/utils/video-fulltext.ts` (same `matchExpression()` and exact-then-`fuzzy=1, distance=1` rules, same
  20/25 paging). SSR, `noindex`. One result per video (`group by video_key within group order by weight() desc, kind
  asc`), best passage, highlighted snippet; a subtitle hit links to the watch URL at `?t=<seconds>s`, a title hit says
  so. Counts are `count(distinct video_key)`. A failing corpus shows its own notice and the other corpus still renders;
  503 + `no-store` only when EVERY configured index fails. `pages/search/video.astro` is only a 301 to
  `/search/text/` (query and page kept, `corpus` dropped), and `SearchTabs.astro` has two tabs
- A SEPARATE Manticore table `video_chunks(body, video_id, video_key, kind, ts, seq)` (same `min_infix_len=2,
  index_exact_words=1` options), because `text_chunks`' id scheme, `searchableBooks()` and `lastChunks()` assume every
  row is a book. id = `key*100_000 + kind*50_000 + seq` (`fulltext::video_chunk_id`); `kind` 0 = title, 1 = subtitle
  line; `key` is 1-based over the video ids sorted ascending; one document per subtitle line (max 710 characters seen),
  longer text is cut at 900 characters
- Source is the read-only mounted seed data (`frontend/src/data/wordpress-videos.json` +
  `video-transcripts/<id>.json`, directory from `VIDEO_DATA_DIR`, else the parent of `BOOK_SLUGS_PATH`), read by
  `rust/backend/src/video_index.rs` and STRICT: a malformed catalogue or transcript file fails the run instead of
  indexing less. The index is rebuilt wholesale (`truncate` + bulk insert, ~13 s for 3,702 videos / 90,026 passages
  on a scratch Manticore) by the admin button "Rebuild Full-Text Index Now" (`POST /fulltext/run`, after the books),
  as the same visible "Full-text Index" task. It does NOT follow a reseed by itself: run the button after new
  transcripts or videos. Until the first run the table does not exist: book results still render and the video group
  says its search is unavailable. `/search/video/` is a 301 to `/search/text/`, so old links still work
- Checked 2026-12-04 on a scratch Manticore 32.1.3 (`cargo test --release --test video_index_live -- --ignored` with
  `MANTICORE_URL`/`VIDEO_DATA_DIR`) and a throwaway Astro image: 302 videos for "reformasi", 20 results per page, no
  horizontal overflow at 390 and 1365 px. NOT checked on production

### `/tasks` history
- Visible tasks are stored in `app.db` (`task_history`, `task_history_sequence`; created by the backend at start-up) on
  create, start and finish, so the list survives a restart. A task that was waiting or running at a restart is marked
  failed with "Interrupted by backend restart" and is NEVER re-run. Hidden (`forget_when_done`) tasks are deleted.
  There is NO retention limit: every row loads into memory at start-up and renders on `/tasks`, so the list grows
  without bound. Add paging or a cap when it gets long. If the history cannot be loaded or an ID cannot be reserved,
  the queue falls back to memory only (logged)

## Static Files Location
| Path | Location | Served By |
|------|----------|-----------|
| `cps/static/` | In Docker container | Flask |
| `frontend/public/` | `/srv/frontend/public/` | Caddy |
| `frontend/dist/` | `./frontend/dist/` | Rebuild watcher output |

**Important**: Changes to `cps/static/` require Docker rebuild. Changes to `frontend/public/` require frontend rebuild.

## Upstream Sync
- When syncing from upstream, committed changes are preserved
- If upstream modifies the same lines, merge conflicts may occur and need manual resolution
- DO NOT use `git reset --hard upstream/main` - this will wipe local modifications
- Safe sync: `git fetch upstream && git merge upstream/main`

## Important Notes

### DO NOT Touch
- **NEVER modify or delete files in `library/` folder** - these contain production book files 

### Modified Files
- `cps/helper.py` - Server-side Umami analytics, WebP conversion, anonymous download tracking
- `cps/web.py` - Trailing slash route for book detail pages, WebP detection
- `cps/opds.py` - OPDS feed endpoints
- `cps/db.py` - Trigram FTS5 search prefilter (index in app.db, auto-rebuild on catalog change) + LIKE fallback
- `cps/templates/feed.xml` - `link_query` pagination base for OPDS search next/prev links
- `cps/text_analysis.py`, `cps/text_analysis_store.py`, `cps/tasks/text_analysis.py`, `cps/sentiment_lexicon.json` and
  `rust/taratsa_text/` - Corpus text statistics and the book-page tone line for `/data` (see Corpus Statistics)
- `cps/templates/layout.html` - Umami tracking for downloads
- `cps/templates/detail.html` - JSON-LD structured data, canonical URL
- `cps/templates/author.html` - JSON-LD structured data
- `cps/templates/readpdf.html` - PDF viewer configuration
- `docker-compose.yml` - Docker services definition
- `docker/entrypoint.sh` - Custom init replacing s6-overlay (user setup, first-boot DB init, non-root exec)
- `scripts/rebuildd.sh` - supervisor for `pustaka-rebuildd` (the only frontend rebuild trigger; `@reboot` cron, no systemd)
- `Caddyfile` - Caddy proxy configuration (on host)
- `frontend/src/pages/search.astro` - MiniSearch-backed search page (counts, empty state)
- `frontend/src/utils/search.ts` - In-process search index (`searchBooks`); `frontend/src/utils/liveSearch.ts` deleted as dead code

### Key Features
- Umami analytics tracking for downloads (browser + server-side)
- Browser error tracking (Umami v3.5+, `data-errors="true"` on the tracker in `BaseLayout.astro`): uncaught JS errors
  and unhandled promise rejections are grouped under Umami's Monitoring → Errors. The self-hosted server must be on
  v3.5+ (migration `27_add_error_tracking`)
- Umami `epub-read` / `pdf-read` events (`book_id`, `format`, `title`) fired on load by the standalone
  reader pages `read.html` / `readpdf.html` via the shared `cps/templates/umami_reader.html` partial
  (these pages do not extend `layout.html`, so they load the Umami script themselves)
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
- Canonical URLs for SEO. Numeric `/book/<id>/` URLs 301-redirect to the slug
  form: Caddy's `@legacy_book` matcher sends them to Flask (`web.show_book`),
  which resolves the ID via `frontend/src/data/book-slugs.json` (generated by
  `seed.mjs`). The Flask container mounts the whole `frontend/src/data` directory read-only at
  `/app/calibre-web/seed-data` and `BOOK_SLUGS_PATH` points at the file inside it, and `_get_book_slugs()`
  (`cps/web.py`) re-reads it whenever its mtime changes - so seed regenerations take effect without rebuilding the
  backend image. Mount the directory, never the single file: a single-file bind mount follows the inode, so a git
  stash/checkout/pull (which replaces the file) leaves the container on a deleted copy and new books 404 on
  `/book/<id>/` until a restart (happened 2026-11-25, ids 21585-21617).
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
  would ignore the manual toggle, so it is not used. The Flask templates (`cps/templates`, legacy UI) and the JSON-LD
  `logo` keep the black PNG. Regenerate the white copy if the logo changes (Pillow: keep alpha, set RGB to 255)

### Smart Duplicate Detection System & Management
- **Endpoint**: `/duplicates` (sidebar link, admin/edit users only)
- Detection combines hybrid SQL candidate prefiltering + Python fuzzy title/author
  normalization (`cps/duplicate_index.py`, data layer, no UI deps)
- Configurable matching rules (`duplicate_settings` row id=1 in app.db): title,
  author, language, series, publisher, format; scan method (hybrid/python/sql);
  scheduled incremental scans (crontab via APScheduler in `cps/schedule.py`);
  optional auto-resolution with strategies newest/oldest/merge/highest_quality_format/
  most_metadata/largest_file_size and a cooldown
- Persistent per-book index (`duplicate_book_key`) + cached groups
  (`duplicate_index_cache`) enable incremental scans (books added since last scan)
  and post-ingest check hooks (upload/edit/delete in `cps/editbooks.py` queue a
  hidden incremental `TaskDuplicateScan`)
- Bulk imports: `notify_book_changed()` (`cps/duplicate_index.py`) is DEBOUNCED. It collects the changed ids and queues
  ONE incremental scan after `SCAN_DEBOUNCE_SECONDS` (20 s) without another change, and never later than
  `SCAN_MAX_DELAY_SECONDS` (120 s) after the first, so an import of N books costs about N x 3 s / 120 s scans instead
  of N. The scan is queued from a daemon `threading.Timer`; ids pending at a crash are lost, but the index is already
  marked pending and the startup `queue_full_scan_if_stale()` heals it. If a scan is still WAITING in the worker queue it
  absorbs the ids (`TaskDuplicateScan.add_book_ids()`, closed under a lock when the scan starts). An incremental scan
  whose index is behind the library by more books than it covers (`has_valid_duplicate_index_baseline()` false), or
  whose batch exceeds `MAX_INCREMENTAL_BOOK_IDS`, rebuilds the index in place (`_full_scan()`, ~5 s) instead of marking
  it "pending: manual scan required" and exiting. History: before this, 251 of 285 scans in 30 minutes exited at "no
  valid duplicate index baseline" and the index stayed 424 books behind; a first version without the debounce still
  queued 40 scans for 80 uploads
- Known race: the scan reads through the process-wide `ub.session` while uploads commit on it, so a scan that overlaps
  an upload commit can fail with "This session is in 'prepared' state" (logged, the task fails, the next scan heals the
  index; 5 of ~40 scans failed that way during an 80-upload import, no 500s and no failed uploads). Zero occurrences in
  the 7 h before the change, when scans exited early; the likely reason is that they now hold the session for seconds
  instead of milliseconds [INFERENCE]. The structural fix is a private short-lived `Session` for the scan's reads, like
  the dedicated write path (`_app_transaction()`); about 20 `ub.session` call sites in `cps/duplicate_index.py`
- One-click dismiss/undismiss per user (`DismissedDuplicateGroup`), batch
  preview + execute resolution (`cps/duplicate_resolve.py` — kept free of UI code
  so background tasks can use it), backups of deleted books under
  `<app.db dir>/processed_books/duplicate_resolutions/`, audit-log entries
  (`action="duplicate_resolution"`)
- Deletion reuses stock helpers (`helper.delete_book` + `editbooks.delete_whole_book`);
  the lazy `duplicate_resolve -> editbooks` import is a documented
  import-linter ignore (the Python app and its import-linter config were deleted)
- UI: `cps/templates/duplicates.html` + `cps/static/js/duplicates.js`
- Background scan task: `cps/tasks/duplicate_scan.py` (`TaskDuplicateScan`)
- Background resolution task: `cps/tasks/duplicate_resolve.py`
  (`TaskDuplicateResolve`). **Resolution MUST NOT run in a request handler**:
  the WSGI server is cooperative gevent with no threadpool
  (`cps/server.py`, `spawn=Pool()`), so a multi-minute resolution that copies
  and deletes whole book folders blocks every other request and Cloudflare
  answers 524. `POST /duplicates/execute-resolution` queues the task and
  returns `{queued, task_id}` immediately; the UI polls `/duplicates/status`
  (`resolving` flag) and reloads when it clears. A second request returns 409
  while one is running/queued.
- `/duplicates/invalidate-cache` internal endpoint is CSRF-exempt

### EPUB Reader (Readium ts-toolkit)
- **The readium publication routes are served by Rust for the anonymous visitor since 2026-11-27 ~23:4x WIB**
  (`rust/backend/src/readium.rs`, a port of `cps/readium.py`; `@rust_readium` in the production Caddyfile, backup
  `Caddyfile.pre-readium.2026-11-27`). Manifest/positions bytes equal Flask's (Python `json.dumps` shape: key order,
  `", "`/`": "` separators, `ensure_ascii`, `repr` floats; 600 pairs identical over 300 EPUBs, 558 resource members
  identical). Clean XHTML/SVG members are served with their exact bytes; a member that would be sanitised
  (`<script>`, `on*`, `srcdoc`, `javascript:`), every `text/html` member, unparsable markup, a cookie that does not
  verify and the guest ACL gates are proxied to Flask, whose lxml rewrite cannot be reproduced byte for byte; a verified
  cookie is served with that user's filters (see the session-cookie bullet). Changing the manifest shape means changing
  `pyjson.rs` and `readium.rs` together, then rerunning the Flask comparison.
- **Flask's session cookie is verified in Rust** (`rust/backend/src/session.rs`, 2026-11-27 ~00:5x WIB):
  `URLSafeTimedSerializer(secret, salt="cookie-session", key_derivation="hmac", digest_method=sha1)` with the payload
  zlib-compressed (leading `.` on the base64 text) and the 31-day age check, plus the `user_session` row check from
  `cps.usermanagement.load_user`. Readium and both OCR routes use it for logged-in users; a cookie that does not verify,
  `SECRET_KEY_FALLBACKS`, or any unresolved case is proxied to Flask rather than answered as a guest. Changing the
  signer, the salt, the session lifetime or the revocation columns means changing Flask and Rust together and rerunning
  the itsdangerous comparison (`SESSION_TEST_COOKIE` in `tests/files.rs`).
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
- Statistics are derived from the OCR/EPUB text cache, never from the files: `cps/text_analysis.py` (the Python seam:
  stopwords, constants, `CorpusBuilder`), `cps/text_analysis_store.py` (storage), `cps/tasks/text_analysis.py`
  (`rebuild_corpus`, `TaskTextAnalysis`)
- The computation is the plain Rust library `rust/taratsa_text` (crate `taratsa_text`, `rlib`; its PyO3/maturin module was
  removed 2026-12-02): `CorpusBuilder.add()/result()/book_text()/author_text()` plus `html_to_blocks()`, which the full-text
  index (`rust/backend/src/fulltext.rs`) also uses. The backend's `analysis_job.rs` drives it on the task worker's blocking
  thread; the similarity pass runs on a rayon pool of at most 6 threads so the web loop keeps a core. `src/constants.rs` is
  the only place the tuning constants are defined; the stopword and lexicon JSON files sit beside it and are embedded.
  Change a rule there, then bump `ANALYSIS_VERSION`. `cargo test` in the crate covers the text pipeline. Measured
  2026-11-24 over 14,936 cached documents: 159 s end to end, 1.3 GB peak RSS (the earlier pure-Python implementation:
  759 s, 3.4 GB), with `corpus.json`, `book_text.json` and `author_text.json` byte-identical between the two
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
  Full-text reindex: the Manticore writes dominate, so `TaskFulltextIndex` hands each document to 4 writer threads
  (1 writer 2,087 chunks/s, 4 writers 3,336, 8 writers 3,434 on a populated table; bulk size 1000 vs 5000 made no
  difference) and locks per book instead of globally: 303 s -> 181 s. `optimize index text_chunks option cutoff=1,
  sync=1` afterwards still takes ~145 s and is not parallelisable
- Tone line on the book page ("Sentimen kata"): `profile.sentiment` = `{score, positive, negative}` or `null`, where
  `score` = (positive - negative) / hits in [-1, 1]. Words come from `cps/sentiment_lexicon.json` (hand-curated
  Indonesian evaluative words, single tokens, under this repository's licence - InSet has no licence and VADER's
  lexicon is English); the rules are VADER's design (`rust/taratsa_text/src/sentiment.rs`): a negator within the 3
  previous words flips the sign, a booster within 2 doubles the hit, a contrastive conjunction ("tetapi", "but") ends
  the negation scope. Scored per sentence. Only Indonesian/Malay books (Calibre `ind`/`msa`, or untagged) are scored:
  an English book scored by this vocabulary is noise. Fewer than `SENTIMENT_MIN_HITS` (50) hits means `null`, so
  leaflets and thin OCR get no line. Measured on 400 books: median 2.5% of tokens are polarity hits, 237/400 books
  pass the gate, ratio quartiles -0.10 / +0.10 / +0.28. It measures WORD VALENCE, not the book's argument (a
  nationalist or religious register skews positive, a report on violence negative); the page always prints the counts
  and says it is a rough estimate. The profile also carries `trend`: 16 sections from start to end of the book, each
  the same ratio over that section, `null` where a section has fewer than `SENTIMENT_TREND_MIN_HITS` (5) hits; the
  value is an empty list when fewer than 8 sections qualify, and the page then draws no graph. `emotions` is
  `[[code, hits], ...]` over Plutchik's eight (`cps/sentiment_lexicon.json` -> `emotions`: anger, fear, sadness, joy,
  trust, surprise, disgust, anticipation; a word may carry several), most frequent first, empty below
  `SENTIMENT_EMOTION_MIN_HITS` (30); a negated emotion word ("tidak takut") is dropped, not flipped. The page shows the
  top three as shares of all emotion words. Sentence-level sanity check against human labels (IndoNLU, MIT): `smsa`
  test 500 sentences -> 64% accuracy / 0.61 macro-F1 (majority baseline 42%), `emot` 440 tweets -> 16-22% / 0.28-0.33
  (majority baseline 25%), rising to 21.6% / 0.33 with the love words (cinta/mencintai/tercinta/kekasih -> joy,
  sayang/menyayangi -> trust) and affix stripping. So it is a book-level aggregator, not a sentence classifier; a
  fine-tuned IndoBERT (published ~93% smsa / ~72% emot) is the only large accuracy jump, at days of CPU for the library. No Rust crate covers Indonesian emotions (the crates are English polarity
  or NPC affect models; NRC's emotion lexicon is English and research-only), so the mapping lives in the lexicon file. A BERT/rust-bert scorer was rejected: ~120-290 CPU hours for the library plus
  1-2 GB of weights, against milliseconds for the lexicon
  Two token rules (2026-11-26 audit of book 21708, "Symposion ...": 567 positive / 515 negative was labelled
  "cenderung negatif"): a reduplicated token (`kesulitan-kesulitan`) scores as its base word, because the hyphenated
  form matched nothing and the lexicon only holds bare forms; and `salah` followed by `satu`/`seorang`/`sebuah`/a
  small number ("salah satu" = "one of") is neutral (`partitive_heads`/`partitive_tails` in the lexicon; 64% of all
  `salah` in a 4,000-book sample was this phrase, 8.9% of every negative hit). The page label says "cenderung
  negatif" only when negative words are the majority (positive share < 0.5), "cenderung positif" from 0.70, and
  "berimbang" between; an older corpus-quartile cut-off (0.53) labelled 336 of 6,090 books "negatif" while they had
  more positive than negative words. Not done, and measured as the next biggest error: old-spelling Indonesian
  (`jang`, `dj`, `tj`; about 1,500 books) misses the lexicon, English books (about 2,400) are not scored, and
  `perang`/`benar`/`terang` are scored out of context; English books are also left unscored by design
- Sentence tone ("Nada kalimat (model)", same page, separate from "Sentimen kata"): a multilingual transformer reads a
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
  81.8 macro-F1 Indonesian, 82.6 English (the lexicon: 57.6 / 14.1); on Indonesian rewritten to Van
  Ophuijsen spelling 76.2 (lexicon 43.7). NusaX is review text, so these are direction, not book-level accuracy;
  no human-labelled sentences from this library were scored yet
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
  `SENTENCE_TONE_VERSION` in `rust/taratsa_text/src/constants.rs`, not `ANALYSIS_VERSION`; `seed.mjs` regex-reads it
  there). The task sets `progress` per book and its message reads "Scoring sentence tone: N of M books", because the
  store is only rewritten every 200 books; before 2026-11-30 it stayed at 0% for the whole multi-day pass. Sampling is
  deterministic per book (the 60
  sentences with the smallest hash of book id and index), so a rerun scores the same sentences. `score` = mean
  (positive probability - negative probability) over the sample, calibrated across the library (shift so the median
  book is 0, scale so the middle half reaches about +-0.25, clip +-1, scale capped at 4). `positive_share` = share of
  non-neutral sentences called positive, `null` below 30 sentences. The page shows "cenderung positif" from +0.25,
  "cenderung negatif" at or below -0.25, otherwise "berimbang". `seed.mjs` (`loadSentenceTone()`) merges the record
  into `books/<id>.json` as `text.tone`; a missing or version-mismatched file means no line, never a stale one.
  Re-run the task and then `./build-frontend.sh` to publish new tone numbers
- **A book can have `text` with only `tone`** (2026-11-28 500 on `/book/<slug>/`): `seed.mjs` builds `text` from the corpus
  profile AND the tone record, so a book scored by the classifier but not yet in the corpus rebuild (630 books on that
  day, mostly the recent `YPKP 1965` and similar uploads, e.g. ids 21712-21722 and 8842) gets `text = {tone}` with no `top`, `distinct`,
  `phrases`, `words`, `similar` or `sentiment`. The book page read `text.top.length` and threw, so every one of those pages
  answered 500 (Astro log: `undefined is not an object (evaluating 'text.top.length')`) while Caddy logged an empty 500.
  Every `BookText` field except `tone` is now optional in `types.ts` and the page reads the lists through `?? []`. Checked
  on a throwaway image: all 630 tone-only books answer 200 (the running image: 500 for 40 of 40 sampled), and 258 normal
  pages are byte-identical to the running image. Any NEW use of the corpus fields on the book page must tolerate a
  `text` without them; a corpus rebuild (Compute Text Analysis Now) + `./build-frontend.sh` gives these books the full block.
  LIVE 2026-11-28 02:37 UTC as image `pustaka-astro:local` (the tested `pustaka-astro:fix-tone-only`; rollback
  `pustaka-astro:pre-tone-only-fix`), deployed on its own with `docker compose up -d --no-build --no-deps astro-frontend`
  so no other uncommitted frontend change shipped. The target URL answers 200; 120 random tone-only books answer 200 from
  the origin. A recreate of the Astro container gives about a second of 502 on `/book/<slug>/` (two seen)
- Model emotions ("Emosi dominan (model)", same page, next to the lexicon's "Emosi dominan"): one RoBERTa per
  language, both MIT. Neither repo ships ONNX, so the Dockerfile's `models` stage (Python 3.12, torch 2.15,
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
  patched. Bump `ANALYSIS_VERSION` whenever a metric or its definition changes (an older file is then ignored until
  the next rebuild)
- **OCR statistics on `/data`** ("Kecepatan OCR" panel, `CorpusAnalysis.astro`, written 2026-12-06, deploy pending): the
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
  it is a separate file from the public `corpus.json` and has no API route). `seed.mjs` (`loadAnalysis()`) merges the
  profile into `src/data/books/<id>.json` as `text` (type `BookText`); a file whose version differs from
  `ANALYSIS_VERSION` is ignored. Profile = `words` (tokens), `longer_than` (% of the library's books with fewer
  words), `top` (12 most FREQUENT non-stopwords), `distinct` (12 by count x log(books / books using the word): frequent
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
  (`storeIsUsable` in `scripts/entity-index.mjs`): bumping the version must not blank the entity lists on book pages for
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
  events, laws and years across the books the entity job has processed. `seed.mjs` writes `src/data/entity-index.json`
  and `src/data/entity-pages.json` through `scripts/entity-index.mjs` (`buildEntityIndex`, tested in
  `entity-index.test.mjs`); the shared `scripts/slug.mjs` is the one slug implementation (book and name URLs).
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
- **Whole-text entity extraction (2026-12-09, `ENTITY_VERSION` 6, written: run pending approval)**: `entities::book_sentences()`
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
- **Entity extraction statistics (2026-12-09, written: deploy pending)**: like OCR, the job now logs one line per book it
  actually read to `<OCR_CACHE_DIR>/../analysis/entity_attempts.jsonl`
  (`{at, book, version, outcome, sentences, chars, requests, wall_ms[, reason]}`, `crate::entity_stats`); a book skipped
  because its stored record is current is not logged. `wall_ms` is the caller's span from a book's first request to its last
  answer (remote queue and network included), not GPU time. `analysis_job::build_corpus` attaches a summary as the `entities`
  object of `corpus.json` beside `ocr`: books, failed, sentences, million_chars, requests, per-book means,
  book_seconds_median/p90, busy_hours (sum of per-book spans, which on the parallel run exceeds the elapsed time, so it is NOT
  server time the way `ocr.busy_hours` is), sentences_per_second (sentences over that sum), failure causes (server unreachable /
  refused / unreadable / other) and a per-day series `[day, books, sentences, busy_hours]`. GPU utilisation on the NER host is not
  observable from this process and is deliberately not estimated. An `entities` key is absent until a run logs something; the
  panel is not built yet.

- **Entity directory (`/entitas/`, 2026-12-08)**: `pages/entitas/index.astro` lists the top 20 of each of the six kinds
  from `getEntityNames()` (`src/data`, built from `entity-pages.json`, so it covers every name with a page, not only the
  homepage ten), each linking to its name page, with "Semua N →" to the full list. `pages/entitas/[kind]/index.astro` is
  that full list, 100 names a page with `?page=N` (years chronological, the rest by mentions); an unknown kind is a 404.
  The homepage section links "Lihat semua entitas →" and each column title to its kind page. The sidebar's Koleksi group
  links `/entitas/` (after Bahasa). The Rak disclosure is CLOSED by default and opens only on a `/shelf/` page, so it cannot
  hide the page the reader is on. `/entitas/` and the six kind pages are indexable and in the sitemap; the individual name
  pages stay `noindex,follow` (see below).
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
  `seed.mjs` (`loadAnalysis()`, shared with the book profiles) writes it to `src/data/author-text.json` (always written,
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
  fragments, bundled as `cps/text_analysis_stopwords.json`. Malay is left out on purpose: it contains content words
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

### Rust backend rewrite (branch `rewrite/rust-backend`)

- Strangler rewrite, not a big bang: Flask stays the live backend and Caddy switches routes one at a time. The crate
  is `rust/backend/` (axum + tokio + rusqlite), see its `README.md` for the design and the environment variables.
- **The builder normalizes source mtimes before Cargo runs** (`find rust -type f -exec touch {} +` in `Dockerfile`).
  `target/` lives in a BuildKit cache mount, and Docker copies sources with their own timestamps; when those are older
  than the cached artifacts (git checkout/archive), Cargo skips the rebuild and the image silently ships an old binary.
  That happened on 2026-12-07: image `fcf4ee` answered 404 on `/entities/run` while the source had the route. Verify a
  backend deploy by curling a route the change added, never by the image tag or a successful build.
- **Rust writes only on explicitly ported routes.** `app.db` and Calibre's `metadata.db` remain Flask-owned, but Rust
  writes the anonymous download counter (`downloads` user 0), authentication session/recovery state, book-manager
  delete/merge metadata and cleanup state, and book rows/files from `/api/webhook/upload`. It does not alter Calibre's
  schemas or password hashes. Other database and library operations remain Flask-owned. Settings are re-read from
  `app.db` at most once per second; Rust counts only downloads it answers itself, so Flask fallback requests do not
  double-count. Umami events run in the background (`UMAMI_URL=off` disables them).
- **Signed URLs stay byte-identical to three other copies**: `_file_signature` in `cps/helper.py`,
  `frontend/scripts/seed.mjs` and `src/signing.rs`. `version` is `last_modified` as UTC (the first
  `YYYY-MM-DD HH:MM:SS` of the stored text; a `+00:00` suffix is ignored, as SQLAlchemy's `TIMESTAMP` does) plus the
  `uncompressed_size`. Change all three together or the sitemap, the `Link: rel="canonical"` header and the served
  bytes stop agreeing.
- **`/files` embeds metadata like Flask**: with `config_embed_metadata` and a Calibre binaries directory (production
  has both) each response is a fresh `calibredb export`, so two requests for the same PDF differ only in the
  `xmp:MetadataDate` calibre writes. EPUBs come out byte-identical. Exports are bounded by `MAX_EXPORTS` (default 1) and a
  5 minute timeout, the staged copy is unlinked once the response holds the file open, and a failed export serves the
  stored file, exactly as Flask does.
- **`calibredb export` locks the whole library, so two exports can never overlap** (2026-11-27). A loser used to fall
  back to the stored file, which can differ from an export (book 7: 7,533,766 vs 7,584,735 bytes) under a `/files` URL the
  CDN keeps for a year. Both exporters therefore wait for the lock: Rust retries 12 x 500 ms and then hands the request
  to Flask instead of serving the stored file; `do_calibre_export()` (`cps/embed_helper.py`) does the same. Keep that in
  any new export code. `/files/*`, `/download/*`, `/cover*` and `/series_cover/*` are answered by Rust behind Caddy with
  Flask as failover (see `rust/backend/README.md`, "Rollout").
- **`/opds/download/<id>/<fmt>/` has a Rust implementation for the anonymous guest** (`rust/backend/src/opds_download.rs`,
  2026-11-28, LIVE since 07:26 UTC: `@rust_download` and the old host's `@rust_paths` list `/opds/download/*`, Rust first
  with Flask as the failover; image `calibre-web:opds-rust`, rollback `calibre-web:pre-opds-rust`, Caddyfile backup
  `Caddyfile.pre-opds-rust.2026-11-28`). It streams the book instead of redirecting and runs
  the same `calibredb export` as `/files` through `src/export.rs` (the original, maintained Calibre 9.19 binary of the
  image, not a reimplementation), counting user 0 like `ub.update_download`. Checked on a throwaway pair of containers with
  copies of both databases and 10 real books (5 PDF, 5 EPUB, 2.4 KB to 527 KB) from the library: status, headers (minus
  `Set-Cookie`, `ETag`, `Last-Modified`) and body equal; EPUB bytes identical, PDFs differ only in the 8 bytes of
  `xmp:MetadataDate` that every export rewrites; each request counted exactly once by each side; upper-case and dotted
  formats, `Range` (206), `HEAD`, unknown book/format and non-numeric id (404) and a bad `Range` (416) equal. Differences
  on purpose: no `Set-Cookie` (Flask opens a throwaway guest session), and an opaque `ETag`/`Last-Modified` from the
  staged copy (werkzeug's `ETag` contains the random name of the staged file, so it never matched between two requests).
  Timing for the 310 KB PDF: Rust 1.3-1.6 s, Flask 1.6-1.7 s, because `calibredb` start-up and export dominate (the
  port saves the gevent loop, not CPU). Anything with a cookie or `Authorization` (real OPDS clients using Basic auth)
  stays on Flask.
- **Deliberately 501 from Rust**: Google Drive libraries and `kepub` with embedded metadata (production uses
  neither). A wrong Caddy rule then fails loudly instead of serving a different file.
- **404s and 500s carry Flask's `NO_CACHE_HEADERS`** (`no-store, no-cache, must-revalidate` plus
  `Cloudflare-CDN-Cache-Control: no-store`), so the edge never keeps an error that a later request should not see.
- **`/read/<id>/pdf` has a Rust implementation for the anonymous visitor** (`rust/backend/src/reader.rs`, `locale.rs`,
  2026-11-27): byte-identical to Flask on 800 real books and 7 `Accept-Language` shapes. LIVE since 2026-11-27 ~21:28 WIB
  (`@rust_reader` in the production Caddyfile, backup `Caddyfile.pre-rust-reader.2026-11-27`; p50 13 ms vs Flask p95 0.9 s).
  The vendored pdf.js is 6.5.438 (upgraded the same day for GHSA-hq66-cqwq-w95j). `readpdf.html` is compiled into the Rust
  binary (Dockerfile copies it into the builder), so after editing it rerun the Flask-vs-Rust comparison.
  Anything with a cookie or credential, and every case it cannot reproduce exactly, is proxied to Flask. The guest's role
  and filters are read fresh per request (not through the 1 s settings cache). `locale_table.txt` is generated from the
  app image's Babel by `rust/backend/tools/gen_locale_table.py`; regenerate it when `cps/translations` changes.
- **`/api/read/<id>/ocr[/<fmt>]` and `/api/read/<id>/ocr/status[/<fmt>]` have a Rust implementation for the anonymous
  visitor** (`rust/backend/src/ocr_status.rs`, `pyjson.rs`, 2026-11-27): on an OCR cache hit they answer Flask's status
  object and its `jsonify` document body (`private, no-store`); misses (202 job state, EPUB extraction), 404s and odd
  shapes are answered by Rust too (2026-12-01: no proxy). A cookie that does not verify is the anonymous visitor, `Authorization`
  is ignored, reverse-proxy login / a restricted column / Google Drive answer 501 `no-store`, a missing viewer role is 403,
  a book the identity archived is 404, anonymous browsing off answers 401 JSON. Identical to Flask on 1,186 of 1,200 real pairs; the largest document (3.4 MB) answers in
  4-10 ms. LIVE since 2026-11-27 ~22:35 WIB (`@rust_ocrstatus`; backup `Caddyfile.pre-ocr-document.2026-11-27`), with
  Astro's `BACKEND_URL=http://calibre-web-automated:8084` so the book page and text reader call Rust directly. The cache
  file name is rebuilt from the file's size/mtime and the version constants that `build.rs` reads out of
  `cps/ocr_service.py`: after changing `CACHE_VERSION`, `EPUB_EXTRACT_VERSION` or `PDF_LAYOUT_VERSION` there, rebuild the
  image or every request falls through to Flask. **Ordering:** point `BACKEND_URL` at `:8084` only AFTER the Rust routes
  exist; Rust has no catch-all, so an unported path answers its own 404 (that made both OCR text pages 404 for ~15 min on
  2026-11-27).
- **`/static/*` has a Rust implementation** (`rust/backend/src/static_files.rs`, 2026-11-27) that matches Flask on 5,053
  comparisons over all 837 files of `cps/static` (headers and body, validators, ranges, odd paths) and serves about 3x
  the throughput. It is LIVE (since 2026-11-27, `@rust_static` in the production Caddyfile, Rust first with Flask as the
  upstream fallback). Anything it cannot reproduce (misses, odd paths, unknown types, other methods, 412/416) is proxied to Flask.
- **Cover routes** (`/cover/*`, `/cover_thumb/*`) have a Rust fast path for anonymous, unfiltered local libraries:
  it reads existing local source JPEG/prebuilt WebP and Flask thumbnail-cache files. Cookies, Authorization,
  reverse-proxy auth, hidden anonymous browsing, restricted columns and Google Drive still go to Flask. Missing
  thumbnails, placeholder cards and on-demand WebP conversion stay in Flask and fill the shared cache.
  `/series_cover/*` and `/download/*` remain Flask.
- **Cover `Accept` and file headers** match the tested Werkzeug cases: `MIMEAccept.__contains__` ignores `q=0` and
  honors wildcards. For existing source and thumbnail cache files, ETags, Last-Modified, Range, HEAD, 304 and 412
  match Flask. ETag mtime is rendered through Python-compatible floating-point formatting.
- Check with `cargo fmt --check && cargo clippy --release --all-targets && cargo test --release` in `rust/backend`.

### Plain Flask UI (logged-in pages)
- **LIVE since 2026-11-27** (image `calibre-web:plain-ui`, rollback `calibre-web:pre-plain-ui`; the earlier Rust `/static` image is
  `calibre-web:rust-static`). It was checked by running the packaged image against copies of the sandbox databases: 20
  logged-in pages answered 200 with the right titles and no template errors. Production itself was checked only for
  `/login`, `/opds`, `/healthz/ready`, a cover thumbnail and an anonymous download (all 200/302) and a clean error log; no
  admin session was used there, so the admin pages were not clicked through on the live data.
- The Flask pages a logged-in user sees (login, book lists/search, book edit, profile and user editor, admin dashboard,
  config/database/email/scheduled tasks, tasks, duplicates, clippings, audit log) extend `cps/templates/plain_layout.html`
  and use ONE stylesheet, `cps/static/plain.css` (same neutral/red tokens as the Astro site). They load no Bootstrap
  and no jQuery; the only third-party script is the existing Umami tag. Routes, endpoint names, form field names, CSRF
  and permission checks are unchanged: only the `render_template` target moved to the `plain_*.html` files
- Measured on the login page: 14,096 B HTML plus the Bootstrap/jQuery bundle before; 2,965 B HTML (1,354 B gzip),
  6,324 B CSS and a 2,394 B `favicon.png` (was a 408 KB `.ico`) after
- The old templates (`layout.html`, `index.html`, `user_edit.html`, ...) are still in the tree for the pages not yet
  moved (shelves, detail page, reader, OPDS, Kobo auth). Do not mix the two layouts in one page
- Upload is the header file input in `plain_layout.html`: it posts `btn-upload` with the CSRF token to `/upload/books`
  (`upload_admin.rs`) and follows the JSON `location`. `POST /upload` with the old `btn-upload` field answers 410
- `/admin` and `/admin/` redirect an admin to the dashboard `/admin/view` (`admin.admin_root`, `cps/admin.py`). Stock
  Calibre-Web had no page at that URL (a commented-out route would have answered 403) and this fork answered 404, which
  looked like a broken admin. Anonymous visitors go to `/login`; any other signed-in user gets `plain_admin_limited.html`
  (200, 2026-11-30, replacing a bare 403 "Forbidden" page): links only to what the account's roles allow (Manage Books
  and Duplicates need the edit role; Tasks, Profile and `/me/2fa` for everyone). The admin-only pages themselves
  (`/admin/view`, users, config, audit log, clippings) still answer 403. Rendered per role against copies of the
  databases (admin 302 to `/admin/view`; Guest, `yarasiju` edit role, `hermes`, `AAA` 200 with the right links); needs
  a Flask image rebuild to go live
- Jinja filters `formatfloat`, `last_modified`, `shortentitle` and `formatdateinput` exist only inside the running app
  (`cps/jinjia.py`); compiling these templates with a bare `jinja2.Environment` fails on them. Check a template by
  rendering the route. Flask caches templates when not in debug, so restart the process after editing one
- Not carried over from the old book editor: metadata-provider swaps and the Kobo token modal
- **The bulk user table was retired (2026-11-30, user decision)**: `/admin/usertable` and its AJAX (`/ajax/listusers`,
  `/ajax/editlistusers/<param>`, `/ajax/deleteuser`, `/ajax/getlocale`, `/ajax/getdefaultlanguage`,
  `/ajax/user_table_settings`), `prepare_tags()`, `cw_babel.get_user_locale_language()`, `user_table.html`, the
  "Edit Users" button of both dashboards and the `#user-table` code of `static/js/table.js` were deleted. Nothing was
  ported: the library has 6 accounts, so inline and bulk editing across users was not worth a second UI. Users are
  edited one at a time at `/admin/user/<id>` (roles, sidebar, locale, default language, tag/column restrictions, delete,
  reset password) and created at `/admin/user/new`; `_delete_user()` keeps its last-admin and Guest guards for that
  editor. The per-field audit rows (`action="edit"`) the bulk editor wrote are now written only by the per-user editor.
- **The legacy book table was retired the same day (user decision)**: `/table`, `/ajax/listbooks`,
  `/ajax/table_settings`, `/ajax/editbooks/<param>`, `/ajax/sort_value`, `/ajax/simulatemerge`,
  `/ajax/displayselectedbooks`, `/ajax/archiveselectedbooks`, `/ajax/readselectedbooks`, `/ajax/deleteselectedbooks`,
  `/ajax/mergebooks`, `/ajax/xchange` and `/ajax/getcustomenum` are gone, with `book_table.html`, the "Books List"
  sidebar entry, `db.AlchemyEncoder`, `CalibreDB.get_checkbox_sorted()` and the book-table half of `static/js/table.js`
  (322 lines left: the domain allow/deny tables, the restriction modal, the task table and the author/title sort
  inputs). `/admin/books` (Rust) is the replacement for search, field edits, archive, read, merge and delete; the one
  feature with no replacement is "swap author and title" (`/ajax/xchange`). `constants.SIDEBAR_LIST` stays so stored
  `sidebar_view` bits and `ADMIN_USER_SIDEBAR` keep their meaning (a stored bit 1<<17 is simply ignored), and the
  `db.LIST_RELATIONSHIPS["ajax"]` loader set stays because the plain manager uses it. The 14 legacy templates no
  route rendered (`admin.html`, `audit_log.html`, `book_edit.html`, `config_db.html`, `config_edit.html`,
  `duplicates.html`, `email_edit.html`, `index.html`, `login.html`, `schedule_edit.html`, `search.html`,
  `search_form.html`, `tasks.html`, `user_edit.html`) and the four scripts only they loaded (`duplicates.js`,
  `edit_books.js`, `get_meta.js`, `password.js`) were deleted (checked: no quoted reference left in `cps/` or
  `rust/backend`, no `extends`/`include` of them, every remaining `render_template` name exists). `epub_themes.css` and
  `listen.css` were already unreferenced and are left. **LIVE since 2026-11-30 ~04:2x UTC** (image `calibre-web:local` from a clean `git archive HEAD`
  at `13ca04f87`, rollback `calibre-web:pre-retire-tables`; no Caddy change, the paths were already Flask's). Checked
  after the recreate: `/table`, `/admin/usertable`, `/ajax/listbooks`, `/ajax/listusers`, `/ajax/editbooks/title` and
  `/ajax/xchange` answer 404 from the origin; `/admin/view`, `/admin/user/1` and `/tasks` still redirect anonymous callers
  to `/login`; public `/`, `/search/`, `/opds/new` 200. NOT checked: a logged-in admin opening the dashboard (the
  "Edit Users" button is gone) or saving a user.
- **htmx in the admin UI** (2026-11-28): `plain_layout.html` loads the vendored `static/js/libs/htmx.min.js` (2.0.4, 0BSD,
  50.9 KB, 16.4 KB gzip) ONLY for logged-in users, so an anonymous visit to a Flask page carries no extra script, and sets
  the CSRF token once as `<body hx-headers='{"X-CSRFToken": ...}'>` (Flask-WTF accepts that header; a POST without it is a
  400, checked). Convention: a polling or refreshing panel is a Jinja PARTIAL included by the full page and returned by a
  fragment route, so a row has ONE template and the first paint works without script; the fragment route keeps the page's
  `login_required` and role check. The server ends a poll: `/duplicates/resolving` answers `HX-Refresh: true` once the
  task is gone. Done: `/tasks` (`plain_tasks_rows.html`, `GET /tasks/rows` every 5 s, `POST /tasks/<id>/cancel` admin-only,
  `hx-confirm`) and the duplicate-resolution status line (`plain_duplicates_resolving.html`). The old JSON endpoints
  (`/ajax/emailstat`, `/ajax/canceltask`) stay for the legacy `tasks.html`/`table.js`. Changes to `cps/static/` and
  templates need a Docker image rebuild.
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
- Caddy and rollout (LIVE 2026-11-28, image `calibre-web:htmx-admin`, rollback `calibre-web:pre-htmx-admin`, Caddyfile backup
  `Caddyfile.pre-admin-paths.2026-11-28`): `/admin/*` already went to Flask. `/tasks` and `/duplicates` were NOT in `@flask`
  (they 404'd on `pustaka.taratsa.id`, Astro answered); `/tasks /tasks/* /duplicates /duplicates/*` are now in it, and an
  `@adminpages` matcher (tasks, duplicates, `/admin/books*`) sets `Cache-Control: private, no-store` and
  `Cloudflare-CDN-Cache-Control: no-store`. Checked after the reload: anonymous `/tasks` 302 to login, `/duplicates` 401, both
  `private, no-store`; `/`, `/search/`, `/book/<id>/`, `/read/<id>/epub`, `/cover_thumb/<id>` unchanged. An anonymous
  `curl` to `/admin/books` gets Cloudflare's own `403` (`cf-mitigated: challenge`) before it reaches the origin: that is
  a Cloudflare challenge rule, so the admin pages need a browser session that has passed it (not changed here).
- **The legacy host `old-pustaka.taratsa.id` goes through Rust and no longer serves the admin UI** (2026-11-28, Caddyfile
  backups `Caddyfile.pre-old-host-rust.2026-11-28`, patch `Caddyfile.old-host-rust.patch`; both in `/home/devuser/backups`).
  Before this it proxied everything to Flask, and in 7.2 h one client (74.7.242.24) made 29,839 of its 33,203 requests
  (20,026 `/cover_thumb/N/sm`, 1,824 EPUB `/files`), which was almost all of Flask's remaining load; the main host's
  traffic was already on Rust. Now `/cover* /cover_thumb* /series_cover*`, `/static/*`, `/files/*`, `/download/*`,
  `/read/<id>/(pdf|epub)`, `/api/read/<id>/ocr*` and `/show/readium/<id>/*` go Rust first with Flask as upstream fallback and
  failover (same `lb_policy first` block as the main host); everything else (author/category/publisher lists, the numeric
  book pages, `/newest`, `/formats`, search redirect) still reaches Flask. Admin and login paths (`/admin`, `/login`,
  `/logout`, `/me`, `/register`, `/remote_login`, `/tasks`, `/duplicates`, `/table`, `/downloadlist`, `/ajax`, `/shelf`,
  `/send`) answer `307` to the same path on `pustaka.taratsa.id` (decided: the admin UI lives on the main host only).
  Rust vs Flask on `Host: old-pustaka.taratsa.id`, before the switch: 55/55 cover requests (real covers, WebP, placeholder
  cards), 4/4 static files, 12/12 PDF shells, 10 manifests, 6 position files and 16 OCR status calls byte-identical; EPUB
  shells identical except the random CSRF token; `/download` redirects 20/20 identical and 14/14 EPUB bodies identical. NOT
  identical: the `ETag` and `Last-Modified` of `/files` (each response is a fresh `calibredb export`, and Flask's own ETag
  differs between two identical requests), and PDF bodies by the embedded `xmp:MetadataDate`. A parity script that calls
  `/download` writes the download counter: the 2026-11-28 check added ~45 hits to 20 books on production (do such checks
  against a copy of `app.db`). A 403 with `cf-mitigated: challenge` from this host is Cloudflare, not the origin.

### Authentication (login, 2FA, Turnstile) - Rust, LIVE since 2026-11-28 ~10:45 UTC
- Image `calibre-web:auth-rust`, rollback `calibre-web:pre-auth`; Caddyfile backup
  `/home/devuser/backups/Caddyfile.pre-auth-2026-11-28-1045` (the two blocks to delete are marked there). Live check:
  public `/login` answers 200 in 13 ms from Rust with the Turnstile widget, a POST without a token is refused with
  "Verifikasi bot gagal", `/me/2fa` 303s to the login, `/opds/new` still returns Flask's Atom feed through the guard.
  Confirmed in the admin's browser the same day: the Turnstile widget solves and the password step passes, and the
  account `adminzxc` enrolled at 11:00:36 UTC (`twofa_enabled_at`, 10 recovery codes, an `2fa_enabled` audit row) and
  logged in with a code. Once an account is enrolled, Basic auth on `/opds/*` is refused for it (403); an OPDS client
  configured with that account's password stops working by design - anonymous browsing (`config_anonbrowse=1`) and
  accounts without 2FA are unaffected
- **Flask no longer authenticates anything.** `POST /login`, `POST /login/2fa` and the 2FA pages are answered by
  `rust/backend` (`login.rs`, `twofa.rs`, `auth_page.rs`); Caddy routes `/login /login/* /me/2fa /me/2fa/*` to Rust
  first with Flask as the failover. Flask's own `login_post` still exists but is unreachable through Caddy, so a
  password alone can never mint a session any more. LDAP/OAuth logins (`config_login_type != 0`) answer 501 `no-store` and the
  "Forgot password?" mail is retired (a form with `forgot=forgot` answers 404; the button is no longer rendered): nothing
  proxies to Flask any more (2026-12-01). `/me` with LDAP/OAuth, reverse-proxy login or Kobo sync on is 501 too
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
  The profile page (`plain_user_edit.html`) links to it with a plain `<a href="/me/2fa">`, because the route is Rust's
  (the link's msgid has no catalog entry yet, so it shows English until the next Babel update)
- **Lost the app AND every code**: no web path, by design (a password-only reset would reopen the door 2FA closes). Run
  on the host, with shell access: `docker exec calibre-web-automated /usr/local/bin/taratsa_backend reset-2fa <username>`
  (case-insensitive; clears secret, codes and replay step; writes an `audit_log` row `2fa_reset`; the account then
  logs in with its password alone and can enrol again at `/me/2fa`). Exists only in an image built after 2026-11-30
- **Turnstile** (`turnstile.rs`) sits on the login form only: `TURNSTILE_SITE_KEY` / `TURNSTILE_SECRET_KEY` in `.env`
  (both required; without them the widget is absent and the check is skipped, so a misconfiguration cannot lock the
  admin out). The login pages' CSP adds `https://challenges.cloudflare.com` (`security::AUTH_PAGE`)
- **Basic auth is a second door and is closed**: Flask's `requires_basic_auth_if_no_ano` (OPDS) logs in with
  username+password and sets a session cookie that the admin pages accept (verified: `curl -u` on `/opds/` then
  `/admin/view` answered 200). `opds_guard.rs` therefore refuses Basic auth for an account with 2FA enabled (403 with a
  message) and proxies everything else to Flask unchanged, so wrong passwords keep Flask's own 401. Caddy sends
  `/opds /opds/*` to Rust first. The old host needs no guard: its session cookie is host-scoped and its `/admin*` paths
  307 to the main host
- **Coverage**: `rust/backend/tests/auth.rs` drives the router: CSRF (missing token = 400), wrong password, unknown
  account, the minted cookie accepted as the user on `/me/2fa`, the `user_session` row, the 2FA challenge, TOTP replay
  refusal, the rate limit, full enrolment (start → QR → confirm → ten codes → next login needs 2FA) and the OPDS guard.
- **Flask-vs-Rust parity, 2026-11-28** (throwaway pair on copies of the sandbox `app.db`/`metadata.db`, 23 checks, 0
  mismatches): a session cookie minted by Rust's `POST /login` was accepted by Flask on `/me` and `/admin/view`, and so
  was the one minted after the second step — so the signature, the `_id` identifier, the retained `csrf_token` and the
  `user_session` row all agree. A TOTP code computed in Python (hmac-sha1, dynamic truncation) confirmed enrolment in
  Rust and later logged in; the confirmation code was then refused as a replay, as RFC 6238 §5.2 requires (a person
  enrolling has to wait for the next 30 s window to log in with a code). The sealed secret stored by Rust was opened by
  Flask's own `.key`/Fernet. Rust refused `Authorization: Basic` on `/opds/new` for the 2FA account while Flask alone
  answered it 200 — the hole the guard closes. `src/totp.rs` keeps three Python-computed RFC 6238 vectors as a test. NOT checked: a real browser with Turnstile (the widget only appears when `TURNSTILE_*` is set), a real
  authenticator app, and this against production data. **Open gap (2026-11-28)**: `RUST_LOG` is unset, so
  `tracing_subscriber`'s `EnvFilter` defaults to `error` and every auth event logged at `info`/`warn` (successful
  logins, invalid codes, refused Basic auth, rate-limit hits) is dropped; Flask's own "logged in" line is gone with its
  login route. `rust/backend/src/main.rs` now defaults the filter to `info` when `RUST_LOG` is unset (that fix ships with
  the next backend image rebuild); `.env` needs no change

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

### Author rename and the Edit button (Rust, LIVE 2026-11-28 ~12:33 UTC; image `calibre-web:ocr-post`, rollback `calibre-web:pre-ocr-post`)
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
  (`whoami.rs`, `private, no-store`, answers from the verified session: `{"edit":bool,"admin":bool}`) and reveals the
  link to `/admin/book/<id>`. A forged marker shows nothing and anonymous readers make no extra request. The target
  route is Flask's `edit_required` (admin or edit role).
- **OCR POST bug (found 2026-11-28)**: the OCR routes in `ocr_status.rs` were GET-only, so `POST /api/read/<id>/ocr/<fmt>`
  (the "Proses dengan OCR" button) got axum's own 405 and the page said "Gagal menghubungi server". Caddy only fails over
  on connection errors, so Flask never saw it. Every non-GET method on those paths is now answered by Rust
  (405, or 501 for an anonymous POST), tested in `tests/files.rs`. A Rust route that matches a path MUST handle or proxy every method Flask
  accepts there.
- **Caddy**: `/admin/authors /admin/authors/* /api/whoami` are in `@rust_auth` (Rust first, Flask failover, before
  `@flask`); applied 2026-11-28 (backup `/home/devuser/backups/Caddyfile.pre-author-admin.2026-11-28`, patch
  `Caddyfile.author-admin-whoami.patch`). Checked through Caddy: anonymous `/api/whoami` 200 `{"edit":false,"admin":false}`,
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
- Caddy: `/api/suggest` is in `@rust_auth` (Rust first, Flask failover), like `/api/whoami`.

### Book manager in Rust (`/admin/books`, LIVE 2026-11-28)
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
  the Manticore chunks (best effort) and audits each book. 8 books took **0.21 s** through the manager on the sandbox.
  The thumbnail cache FILES of deleted books are left for the nightly task.
- **Caddy**: `@rust_manager` sends `/admin/books /admin/books/*` to Rust first with Flask as the failover, applied with
  image `calibre-web:webhook` (2026-11-28; backups `Caddyfile.pre-rust-webhook.2026-11-28`,
  `Caddyfile.pre-webhook-main.2026-11-28`; earlier rollback image `calibre-web:pre-webhook`). Checked through Caddy:
  anonymous `/admin/books` 303 to the login, `/admin/books/rows` 303, `/api/whoami` 200 `{"edit":false,"admin":false}`,
  `/api/suggest` 401, `POST /api/read/21623/ocr/pdf` 200, `/`, `/search/`, `/login` 200, `/admin/view` 302. NOT checked: a
  logged-in edit on production data (the sandbox comparison in this section is what proves the writes).

### Upload bot API (`/api/webhook/*`, LIVE 2026-11-28)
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

### Upload button (`POST /upload/books`, Rust, LIVE since 2026-11-30 ~07:45 UTC)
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
  way to create a book. `cps/api.py` keeps `file_handling_on_upload` for the bot. `/upload/books` is in the Caddy `@rust_auth` matcher in the
  patch `/home/devuser/backups/Caddyfile.upload-rust.patch` (tested file `.tested`, NOT applied).
- **Live** (image `calibre-web:local` from a clean `git archive HEAD` at `310e0df31`, rollback `calibre-web:pre-upload-rust`;
  Caddyfile backup `/home/devuser/backups/Caddyfile.pre-upload-rust.2026-11-30`). Checked after the recreate: anonymous
  `POST /upload/books` answers Rust's 401 JSON, `GET /upload/books` 405, Flask's own `POST /upload` still answers 400 (CSRF)
  for the add-format form, public pages 200, no tracebacks. NOT checked on production: a logged-in upload through the
  button (Cloudflare challenges curl on `/admin*`; the throwaway-image browser run below is what proves the flow).
- Verified: 7 integration tests in `tests/webhook_upload.rs` (several files in order with one result each, a refused file
  between two good ones, one audit row per stored book, anonymous 401, upload-role 403, bad CSRF 400 storing nothing, the
  single-file redirect, the manager page carrying the control and the row fragment not); the whole suite green. Against a
  throwaway image on copies of both databases: a real EPUB (28 KB) and an 86 MB PDF stored with folder, cover, data row,
  author link and audit row (0.3 s and ~2 s), a `.exe` refused with its message. In headless Chromium: the panel showed
  "66%" mid-flight, then "Upload done: <title>" with a link, the refusal text, "1 of 2 uploaded" and Close.

### Duplicate subsystem (analysis, 2026-12-01)
- Duplicate detection is active and must be ported, not retired: production has 24,526 indexed book keys, 132 cached groups and
  275 historical `duplicate_resolution` audit rows. The duplicate-scan schedule is currently off, but manual scan and
  resolution remain used features.
- Port order: Rust status/page/dismiss/undismiss and scan enqueue first; the scan will reproduce the existing key contract
  (`duplicate-index-v1`, lowercase title/primary author/language/series/publisher, sorted lowercase formats, SHA-256 of the
  enabled `(field,value)` list) and write the existing `duplicate_book_key`/`duplicate_index_cache` rows. Resolution stays
  behind Flask until its preview and backup/delete semantics are characterized against the already Rust-owned book cleanup;
  no destructive resolution route is being switched by the first patch.

### Legacy routes and retirement boundary (audit, 2026-12-01)
- Numeric `/book/<id>` and `/author/<id>` redirects are already Rust-first and parity-tested (`legacy.rs`, 3,873 Flask
  comparisons). No Flask fallback (2026-12-01): cookies and `Authorization` do not change a redirect, unknown IDs and shapes
  Flask does not route answer Rust's 404 page, a percent-encoded path is decoded first, reverse-proxy login answers 501,
  anonymous browsing off sends a visitor without a session to `/login?next=` (`legacy::gate`), other methods are 405, and the
  old host `old-pustaka.taratsa.id` gets the same redirects (the page Flask rendered there is retired).
- `/stats` is now Rust (`stats.rs`): authenticated read-only catalogue counts from `metadata.db`, private/no-store, and no
  Python/OS version leakage. The public Astro `/data/` page remains the richer replacement. It is not deployed yet.
- `/basic` now has a Rust compatibility redirect (`legacy_basic.rs`): anonymous valid `?query=` requests go to `/search/?q=`
  and `/basic_book/<id>` requests go through the canonical slug map (an unknown id lands on `/search/`, a non-numeric id is
  404, a malformed `page` is ignored, cookies and credentials are ignored, other methods are 405); nothing falls back to Flask. The old simple-theme config is still `config_theme=1`, but no public Astro page links to `/basic`.
- Shelf routes are now Rust (`shelf_admin.rs`): public/private shelf visibility, create/edit/delete, order, add/remove and
  public display with the account's language/tag filters. Flask parity corrections: admin-only accounts do NOT bypass the
  shelf-edit role/ownership rule, anonymous users can read public shelves when anonymous browsing is enabled, add rejects a
  duplicate link, remove distinguishes an already-removed link, and the book existence check is against `metadata.db`.
  Writes use app.db transactions, `touch_external`, and audit rows; the old search-result bulk add/remove actions remain
  Flask fallback because their selection IDs lived only in Flask process memory. The public Astro snapshot still has 8
  shelves/486 links, and the main-host Caddy patch will send `/shelf/*` to Rust after route tests.
- **Public-only product boundary (2026-12-01):** anonymous browsing is the supported visitor experience for reading and
  accessing the library; public users do not need accounts, profiles, bookmarks, read/archive state or legacy reader AJAX.
  Keep admin accounts and the Rust admin/authentication surface for maintenance, uploads and configuration. `config_anonbrowse`
  remains enabled and public registration is disabled. The legacy `/ajax/bookmark/*`, `/ajax/toggleread/*`,
  `/ajax/togglearchived/*` and `/ajax/view` endpoints are not visitor requirements and should not be ported merely for the
  new PDF/EPUB readers; the anonymous Rust EPUB shell deliberately sets `useBookmarks=false`.
- **Legacy/account-only route retirement (2026-12-01):** Rust's `retired_legacy.rs` answers every method on `/send/*`, `/downloadlist`, `/table`, the retired book/user/bookmark/read/archive/view AJAX endpoints, the typeahead JSON endpoints, `/metadata/*`, the account read-state OPDS feeds `/opds/readbooks` and `/opds/unreadbooks`, stale XML `/feed.xml`, `/osd.xml`, `/index.xml` and `/opensearch.xml`, plus dead `/ajax/emailstat` and `/ajax/getcomic/*` (with base, trailing-slash and catch-all spellings) with a plain `404 Not found` and `Cache-Control: no-store`. The public-only product has no read state, so the anonymous guest (user 0) never stands in for it; every other `/opds/*` route, including active `/opds`, `/opds/osd` and `/opds/shelfindex`, is unchanged. It does not claim Astro's public `/sitemap.xml` or `/robots.txt`, the active admin `/ajax/updateThumbnails`, the already-retired `/ajax/verify_token`, or public download/files/read paths.
- Kobo is inactive (`config_kobo_sync=0`, zero `kobo_synced_books`; four historical reading-state rows remain); OAuth has no
  active provider table/rows; LDAP is inactive (`config_login_type=0`); Google Drive is disabled (`config_use_google_drive=0`).
  The Flask startup no longer registers the Kobo, OAuth or Google Drive blueprints and no longer initializes LDAP; their
  underlying guarded helpers remain for now because active Flask editor/web paths still import cleanup/Drive branches. This
  is not a Python-stage removal or a live deploy.
- **Rust-only runtime and route audit (2026-12-02):** OCR extraction/cache misses, corpus analysis, sentence tone, FTS5 maintenance, Prometheus `calibre_*` metrics, metadata backup marking, app.db init, covers/placeholders, reader shells, files/downloads, Readium sanitising, static files, OPDS feeds/downloads, admin/auth/profile, legacy URLs and upload/editor routes are now Rust-owned. Unsupported inactive branches answer explicit no-store 404/410/501/503 responses; no request falls through to Flask. OPDS remains public: no account is required even when `config_anonbrowse` is off; optional Basic credentials identify a user, and valid credentials for a 2FA account are refused with 403.
- `Dockerfile` now has a Rust builder and Debian runtime; Python is retained only in the model-export stage at image build time. The runtime contains no `cps/`, `cps.py`, Python venv or Flask server. `docker/entrypoint.sh` runs `taratsa_backend init-db` on first boot and then execs Rust. The production/compose Caddy cutover patches are unapplied; apply them only after separately approving the Caddy reload/deployment.

- **Full book editor (restored 2026-12-03, Rust; not deployed until the image is rebuilt):** `GET`/`POST /admin/book/<id>` (`rust/backend/src/legacy_editor.rs`, saves in `bookedit::save_full`) is a real editor again. It was retired on 2026-12-01 (410 on POST) and the manager's "Full editor" link pointed at a redirect. One form saves title, authors, categories, series and index, publication date, publisher, languages, rating (0.5-5 stars), description and identifiers in ONE transaction and ONE folder move (a title and an author change together must not move the folder twice from a stale path). A field the form does not carry is left alone, so a partial post never wipes data. Anything invalid (an unknown language, `-1` or `1e3` as series index, a date that is not `YYYY-MM-DD`, a rating outside 0.5-5) refuses the whole save before the first write. An unchanged author list never moves a folder (1,006 library folders do not match their first author). Description goes through `clean_string` (the same sanitiser as the upload path); identifiers are one value per type, case-insensitive, the last wins, a `data:` value is cut at the first comma. A cover upload (`btn-upload-cover`, needs the upload role) is converted by ImageMagick `convert` from the bytes (not the client's type) to `cover.jpg`, sets `has_cover`, and drops the cover thumbnail rows and `cache/thumbnails/cover_<id>_r*` files. **The cover path has no test and was never run** (the dev host has no ImageMagick; the production image does): try it once on a copy before relying on it. `detail_view` redirects to `/book/<id>/`; otherwise the editor re-renders with the result inline (there is no flash store). Anonymous requests go to login, accounts without the edit/admin role get 403, and POST needs a CSRF token (field or `X-CSRFToken`). `POST /admin/book/<id>/delete` (whole book, `books_delete`) and `/admin/book/<id>/delete/<format>` (one format; never the last one) need the delete role and CSRF; the paths sit under `/admin/book/` so the existing `@flask` Caddy matcher (`/admin/*`) already reaches Rust and no Caddy change is needed. **Explicitly refused, never handed to Flask:** `POST /admin/book/convert/<id>` answers 501 (no converter is configured), `cover_url` answers 501 (it needs an SSRF-safe fetcher), the metadata-search box is not rendered (`/metadata/*` is retired), custom columns and Google Drive libraries answer the manager's 501. `POST /upload` (the Upload Format form) is unchanged. The manager's row link is "Full editor" and points here; `/admin/books?q=<numeric id>` is an exact id lookup.
- **Inactive public route retirement boundary (2026-12-01):** `/register` is disabled by `config_public_reg=0`, `/remote/login`,
  `/verify/<token>` and `/ajax/verify_token` are disabled by `config_remote_login=0`, and `/kobo/*` is disabled by
  `config_kobo_sync=0`. These are not public-user features and are not ported. Keep the Flask matcher only as a compatibility
  fallback until the Python runtime is removed; a future Caddy cutover may return explicit 404/410 responses for these paths.
- **Rust maintenance action boundary (2026-12-01):** `/ocr/scan`, `/analysis/run`, `/sentiment/run`, `/metadata_backup` and
  `/reconnect` now have explicit Rust admin/CSRF gates and return `501 Not Implemented` without mutation. The dashboard no
  longer advertises them. OCR, corpus, sentence-tone and metadata-backup producers remain unavailable in the Rust-only
  maintenance surface until separately ported; this is intentional, not a silent Flask queue fallback.
- **Public OCR retirement boundary (2026-12-01):** anonymous POST requests to `/api/read/<id>/ocr[/<fmt>]` and status
  variants return Rust `501` JSON with `no-store`; they do not queue Flask OCR work or mutate the cache. Cached anonymous
  GET/status/document routes remain available. Requests carrying credentials or reverse-proxy identity still fall back to
  Flask for maintenance compatibility. OCR scan actions are separately explicit `501` maintenance responses.

### Queue task scope (`rust/backend`, written 2026-11-30)
- The first real queued job is being wired as `thumbnail_job.rs`. Before using it, the byte-level comparison found the
  exact Flask/Wand local-cover recipe: `convert <cover.jpg> -filter Lanczos -resize <even_width>x<height>! -define
  jpeg:preserve-settings <uuid>.jpg`; without `jpeg:preserve-settings` CMYK files differ. The shared public files remain
  `cache/thumbnails/cover_<book>_r<resolution>.jpg|webp`; DB rows remain `<uuid>.jpg` under the two-character cache
  subdirectory. A full pass must not create rows for a missing cover. The job is written and unit-tested, but not yet
  connected to the admin button or scheduled runner.
- `thumbnail_admin.rs` queues the full local pass from `POST /ajax/updateThumbnails` (admin + CSRF, the existing
  dashboard button's response shape); it refuses when scheduled cover generation is disabled or another cover task is
  active. `/tasks` and `/ajax/updateThumbnails` are in the tested but unapplied
  `/home/devuser/backups/Caddyfile.tasks-rust.patch`.
- `schedule_admin.rs` serves `GET`/`POST /admin/scheduledtasks`: start hour, duration, thumbnails, reconnect, metadata
  backup and OCR flags. It validates hour 0-23 and duration 1-60, writes one transaction with `touch_external`, audits
  `config`/`scheduled_tasks`, and returns `?done=1`; its write is the queue scheduler re-arm point. Timed dispatch and
  metadata/OCR jobs are the next slices.
- Series thumbnails, Google Drive covers, metadata backup, OCR, text analysis, sentence tone and duplicate work remain
  separate slices; no queue route claims to run them yet.

### Tasks page (`/tasks`, Rust, written 2026-11-30; deploy pending)
- `rust/backend/src/tasks_admin.rs` answers `/tasks`, `/tasks/rows` and `POST /tasks/<id>/cancel` from `jobs::Queue`: same
  five-second polling, admin/all versus user/own visibility, six statuses, progress, runtime and CSRF-protected admin
  cancel. The rows include a normal POST cancel form; the fragment can be swapped by htmx when the remaining task pages
  move to Rust.
- Tests: `tests/tasks_admin.rs` (3: page and fragment visibility, cancel/CSRF, anonymous 303 and non-admin 403).
  The route is implemented but not deployed; its Caddy entry will be added with the first actual job.

### Frontend reseed automation (`rust/rebuildd`, 2026-11-28)
- **The old flow was manual**: the Astro image bakes `frontend/src/data` at build time, so a book added or edited in
  Calibre reached the site only after someone ran `./build-frontend.sh` (seed + image build + recreate). Measured on
  the production host: seed **28 s**, Astro image build **40 s** with a warm Docker layer cache, recreate **~11 s**
  (the first recreate measured ~1 s; the real automated run took 11 s of 502 on the Astro pages). Regardless of Docker cache the first pull/build after a
  dependency change is minutes; the numbers assume the normal case, where only `src/data` moved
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
  styles,utils,scripts}`, `middleware.ts`, `astro.config.mjs`, `Dockerfile` must be empty, else the run is skipped and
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
- NOT verified: the change DETECTION on a real edit (testing it would mean writing `library/metadata.db`, which is off
  limits); the debounce, the watch of `metadata.db`'s WAL and the dirty-tree guard are covered by unit tests and the dry
  runs, the build path by the real run above
- **Why `commit.draft()` hung on reseeded data (diagnosed 2026-11-30)**: omp's `commit.draft()` line-attributes every
  changed text file itself and ignores `.git/info/attributes`, so the `binary` attribute used earlier did nothing. Cost
  is superlinear in changed lines: `popular.json` alone (1.3 MB, ~40k changed lines) took 666 s in a clean throwaway
  repo, the 11 reseed files together 963 s; the same files minified to one line drafted in 0.26 s. `seed.mjs`'s
  `writeJson()` therefore writes MINIFIED JSON (`JSON.stringify(data)`, no indent): a reseed changes about one line per
  file. The first commit after the switch still shows each pretty-printed file as one huge deletion (measured 0.7 s,
  because the new side is one line). A file above omp's size cut-off (`books.json`) is a single whole-file unit anyway.
  If a draft ever stalls again, check `~/.omp/logs/omp.<date>.<pid>.log` for `ui.loop-blocked` with `cgt`/`y2e` at 100%
  and `git status` for pretty-printed data files. Escape hatch for old pretty-printed snapshots:
  `git update-index --skip-worktree frontend/src/data/<file>.json` (undo with `--no-skip-worktree` before committing data).
  The files stay tracked (only `book-slugs.json` is needed by the Flask image build, the rest let the Astro image build
  without the live DBs); commit data with `git add frontend/src/data && git commit` and code with `commit.draft()`

### User admin in Rust (`/admin/user/*`, LIVE since 2026-11-30 ~06:20 UTC)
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
- **Live** (image `calibre-web:local` from a clean `git archive HEAD` at `d20350225`, rollback `calibre-web:pre-user-rust`;
  Caddyfile backup `/home/devuser/backups/Caddyfile.pre-users-rust.2026-11-30`, patch `Caddyfile.users-rust.patch`): Caddy
  sends `/admin/user/new /admin/user/* /admin/resetpassword/*` to Rust first with Flask as failover. Checked after the
  recreate: every new route answers 303 to `/login` from the Rust origin when anonymous, `/me`, `/admin/view` and
  `/admin/config` still answer from Flask, public pages 200, `rust_changes` exists (stamp 0), no tracebacks. NOT checked:
  a logged-in save, create or delete on production data, a password-reset mail through the real SMTP server, and the
  Flask refresh hook against production traffic (it was checked on a copy).

### Audit log, log viewer and debug pack in Rust (`/admin/audit_log`, `/admin/logfile`, `/admin/debug`, LIVE since 2026-11-30 ~06:40 UTC)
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
- **Live** (image `calibre-web:local` from a clean `git archive HEAD` at `bec91aed7`, rollback `calibre-web:pre-logs-rust`; Caddyfile
  backup `/home/devuser/backups/Caddyfile.pre-logs-rust.2026-11-30`, patch `Caddyfile.logs-rust.patch`). Checked after the
  recreate: all five paths answer 303 to `/login` from the Rust origin when anonymous, `/admin/view`, `/admin/config` and
  `/admin/scheduledtasks` still answer from Flask, public pages 200, no tracebacks. NOT checked: a logged-in view of the
  three pages. `audit_log` has no index on `created` (22,932 rows; the deepest page took 163 ms): add one if it grows past
  ~200k rows. The query itself was run against production's real rows (read-only).
- Moved out of this unit: the domain allow/deny lists and the path chooser stay on Flask with the config page, and
  `/admin/scheduledtasks` waits for the job queue because saving it re-arms `schedule.register_scheduled_tasks`.

### UI configuration page (`/admin/viewconfig`, Rust, LIVE since 2026-11-30 ~09:44 UTC)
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
- **Live** (image `calibre-web:local` built from a clean `git archive HEAD` at `99f924b6c5`, rollback
  `calibre-web:pre-viewconfig-rust`; Caddyfile backup `/home/devuser/backups/Caddyfile.pre-viewconfig-rust.2026-11-30`;
  patch `Caddyfile.viewconfig-rust.patch`, applied). Checked after the recreate: anonymous `/admin/viewconfig` answers
  Rust's 303 to the login, `/admin/view` still comes from Flask, public pages 200, no tracebacks. NOT checked: a
  logged-in edit on production (no browser session here; the throwaway-image checks below are what prove the writes).
- Tests: `tests/viewconfig.rs` (5: gate, rendered values and column filtering, a full save with stamp and audit, refused
  forms writing nothing, CSRF, the template lists add/save/remove by index).

### Job queue (`rust/backend/src/jobs.rs`, written 2026-11-30; tasks page wired, jobs pending)
- Decision (2026-11-30): **a thin in-process queue, not a queue library.** What `/tasks` and every task rely on is Flask's
  own semantics, which no library provides: the six `STAT_*` codes (Waiting 0, Fail 1, Started 2, Success 3, Ended 4,
  Cancelled 5), a progress fraction, a message, `hidden`/`self_cleanup`, a cancel that works on a waiting AND a running
  task, and "keep the newest 20 finished". The schedule is bespoke too (a start hour plus a duration window, and an
  "end scheduled task" job that cancels whatever is still running). A library would be wrapped in those ~300 lines
  anyway; `apalis` with SQLite adds a second SQLite driver, Redis/Postgres-backed queues add a service this stack does not
  have, all for about two jobs a day.
- `jobs::Queue` (`AppState::queue()`, started on first use): one worker, tasks run in order on `spawn_blocking`; a panic fails
  the task with a message and the worker continues; `cancel()` marks a waiting task `Cancelled` (it never starts) and a
  running cancellable one `Ended`, raising the flag the task polls with `Ctx::cancelled()`; `cancel_scheduled()` is
  `schedule.end_scheduled_tasks`. Nothing is persisted: every job it is for is idempotent and re-runnable (thumbnails,
  metadata backup, OCR cache, corpus rebuild, full-text index), so a restart costs a re-run, not data.
- What production actually runs (checked 2026-11-30, not assumed): the nightly window is 04:00 for 10 minutes with cover
  thumbnails and the metadata backup on; reconnect, series covers and OCR scan are off; the duplicate scan schedule is off;
  no user has a Kindle address (mail/convert are unused). The 48 h container log shows only a thumbnail run and a clean-up.
  So of Flask's 23 `WorkerThread.add` sites about six jobs matter: cover thumbnails, metadata backup, temp clean, OCR scan,
  corpus rebuild, duplicate scan/resolve. `TaskEmail`, `TaskConvert`, `TaskUpload` and `TaskReconnectDatabase` have no
  Rust equivalent on purpose.
- State of the production thumbnail cache: 13,445 books have a cover; 1,234 are missing at least one JPEG resolution, and
  there are no rows for deleted books. The next piece is the thumbnail job, which has to produce files byte-compatible with
  what Flask and `cover.rs` read (`cache/thumbnails/<uuid>.jpg|webp`, rows in `app.db`'s `thumbnail` table).
- `thumbnail_job.rs` is written (not wired or deployed): local covers only, the three JPEG resolutions, the shared
  `<uuid>.jpg` rows/cache and `cover_<book>_r<resolution>.webp` files. Its ImageMagick command was compared byte-for-byte
  against Flask on real sRGB and CMYK covers: `-filter Lanczos -resize {even_width}x{height}! -define
  jpeg:preserve-settings` reproduces the existing JPEG; no row is created for a missing cover, and Drive/series remain
  Flask-owned.
- `thumbnail_admin.rs` now queues the full local pass from `POST /ajax/updateThumbnails` (admin + CSRF, the existing
  dashboard button's response shape); it refuses when scheduled cover generation is disabled or another cover task is
  active. `/tasks` and `/ajax/updateThumbnails` are in the tested but unapplied
  `/home/devuser/backups/Caddyfile.tasks-rust.patch`.
- Tests: 7 in `jobs.rs` (order and users, cancel of a waiting and a running task, a panic, hidden and self-cleaning
  tasks, the retained-dead limit, the window's end cancelling only scheduled tasks).
- `/tasks`, `/tasks/rows` and `POST /tasks/<id>/cancel` are now Rust (`tasks_admin.rs`): same 5-second polling, admin/all
  versus user/own visibility, six statuses, progress, runtime and CSRF-protected admin cancel. Tests cover the page,
  fragment, cancel, anonymous 303 and non-admin 403. The cancel controls are ordinary POST forms; htmx can still swap
  the returned `<tbody>` later when the remaining Rust task pages use it.

### Basic configuration page (`/admin/config`, Rust, LIVE since 2026-11-30 ~15:35 UTC)
- `rust/backend/src/config_admin.rs` serves `GET`/`POST /admin/config`: server port, cert/key files, update channel,
  trusted hosts; log level, logfile, access log and its file; feature flags (unicode filenames, embedded metadata,
  uploads and their formats, anonymous browsing, public registration and e-mail usernames, magic-link remote login, Kobo
  sync/proxy/external port, Goodreads, Google Books key, reverse-proxy login and its header); external binaries (Calibre
  dir, converter settings, kepubify, unrar); security (rate limiter and backend, extension/content check, session
  protection, password policy and its five rules).
- **The login type and the LDAP/OAuth credential forms stay on Flask** until those flows are ported: the page shows the
  login type as a hidden field and refuses a POST that changes it, with a message. This is the one intentional gap.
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
- **Live** (image `calibre-web:local` from a clean `git archive HEAD` at `a4bde1234`, rollback
  `calibre-web:pre-config-rust`; Caddyfile backup `/home/devuser/backups/Caddyfile.pre-config-rust.2026-11-30`; patch
  `Caddyfile.config-rust.patch`, applied). Checked after the recreate: anonymous GET and POST `/admin/config` answer
  Rust's 303 to the login, `/admin/dbconfig` likewise, `/admin/view` still Flask, public pages 200, no tracebacks. On a
  throwaway container from the same image with copies of both databases: the page rendered production values (port 8083,
  `/dev/stdout`, the 29 upload formats, `/usr/bin`, password policy on with length 8, login type 0), and a save of those
  same values answered `?done=1` with one audit row.
- **A bug found by that same-values save**: the Calibre-directory check required `ebook-meta`, which Flask's
  `SUPPORTED_CALIBRE_BINARIES` does not list, so `/usr/bin` (symlinks into `/app/calibre`) was refused. Fixed in
  `a4bde1234`; only `ebook-convert` and `calibredb` are required now.
- Caddy patch: `/home/devuser/backups/Caddyfile.config-rust.patch` and the tested file `.tested`.
- Tests: `tests/config_admin.rs` (4: the gate and rendered values, a full save with stamp/audit and the magic-link
  token cleanup, a port change reporting `?restart=1`, and seven refused forms that write nothing plus a bad CSRF).

### Database configuration page (`/admin/dbconfig`, Rust, LIVE since 2026-11-30 ~11:35 UTC)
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
  case) is stripped first. Google Drive libraries stay on Flask (downloading `metadata.db` from Drive is `gdriveutils`').
- Flask's "database not configured" gate now redirects to `/admin/dbconfig`; the gdrive flow's redirects and the error
  page link there too.
- **Live** (image `calibre-web:local` from a clean `git archive HEAD` at `712d670ee2`, rollback
  `calibre-web:pre-dbconfig-rust`; Caddyfile backup `/home/devuser/backups/Caddyfile.pre-dbconfig-rust.2026-11-30`;
  patch `Caddyfile.dbconfig-rust.patch`, applied). Checked after the recreate: anonymous GET and POST `/admin/dbconfig`
  answer Rust's 303 to the login, `/admin/view` still comes from Flask, public pages 200, no tracebacks, rebuildd up.
  On a throwaway container built from the same image with copies of both databases: the page rendered
  `/calibre-library`, and a POST with the same path answered `?done=1` while downloads (29,223), cover thumbnails
  (44,888) and the stored uuid stayed exactly as they were, with one `config`/`database` audit row.
- Caddy patch: `/home/devuser/backups/Caddyfile.dbconfig-rust.patch` and the tested file `.tested`.
- Tests: `tests/dbconfig.rs` (4: gate + rendered path, a same-library save that clears nothing, a different library that
  asks first and clears only on `confirm=yes`, and invalid paths/CSRF writing nothing).

### Mail settings page (`/admin/mailsettings`, Rust, LIVE since 2026-11-30 ~10:40 UTC)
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
- **Live** (image `calibre-web:local` from a clean `git archive HEAD` at `5dea7cac12`, rollback
  `calibre-web:pre-mail-rust`; Caddyfile backup `/home/devuser/backups/Caddyfile.pre-mail-rust.2026-11-30`; patch
  `Caddyfile.mail-rust.patch`, applied). Checked after the recreate: anonymous GET/POST `/admin/mailsettings` answer
  Rust's 303 to the login, `/admin/view` still comes from Flask, public pages 200, no tracebacks, rebuildd still up. NOT
  checked: a logged-in save or test mail on production (no admin browser session here; the integration tests cover both,
  and the test mail needs a real server — production still points at the unconfigured `mail.example.org`).
- Tests: `tests/mail_admin.rs` (4: gate, rendered values with no password, a full save with the sealed column opened by
  Fernet plus stamp and audit, an empty password keeping the stored one with five refused forms and the Gmail refusal, a
  Gmail account shown a note without the form).

### Reseed and rebuild button (`POST /admin/rebuild`, Rust, LIVE since 2026-11-30 ~09:44 UTC)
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

### Clippings Admin (`/admin/clippings`)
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
- Public site (Astro, `/kliping/` list + `/kliping/<id>/` detail): `frontend/scripts/seed-clippings.mjs` (run by
  `seed.mjs`, so `./build-frontend.sh`; reads `CLIPPINGS_DIR`, `data/clippings` on the host) snapshots ONLY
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
- The homepage `/` answers with a `Link` header (`api-catalog`, `service-desc`, `service-doc`, `describedby`), set in
  `frontend/src/middleware.ts`; Astro serves `/`, so the one in Flask's `web.index()` never reaches visitors. Keep the
  targets in step with the `<link>` tags in `BaseLayout.astro`
- WebMCP: `frontend/src/scripts/webmcp.ts`, bundled into every page by `BaseLayout.astro`. It registers 5 tools through
  `navigator.modelContext.registerTool()` (`document.modelContext` in the current draft; both are tried):
  `search_catalog`, `search_book_text`, `list_sections`, `navigate`, `get_page_content`. They are client-side only: they
  fetch the same public SSR pages a visitor sees and parse the HTML (`/search/` results via `.book-card`, `#search-status`), so a markup
  change in `BookCard.astro` or `search.astro` must keep those selectors. `navigate` accepts only same-origin paths.
  One `AbortController` owns all registrations (aborted on `pagehide`, re-registered on a bfcache `pageshow`). Nothing
  happens in browsers without the API. Tool text returned to an agent is untrusted page content (`untrustedContentHint`)

- **Recently added feeds (`/feed.atom` and `/rss.xml`, 2026-12-03, written: deploy pending):** both routes serve the same 50 newest books (`FEED_LIMIT` in `utils/feed.ts`), ordered by `timestamp` (when added), never `pubdate` (Calibre's import-date placeholder for most books). `/feed.atom` is Atom 1.0; `/rss.xml` is RSS 2.0 for older readers. Both are linked from `BaseLayout.astro` with their standard discovery MIME type, use stable `tag:` book ids/guid values, plain-text 400-character descriptions, XML-illegal-character removal, and `max-age=900, s-maxage=900`. Their bytes are stable until the catalogue changes because each is built once per Astro process. `/feed.xml` and `/index.xml` remain retired old Calibre-Web paths, and neither new feed is in the sitemap (they are feeds, not pages); no Caddy change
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
  `seed.mjs` from the OCR cache (`OCR_CACHE_DIR`, set by `build-frontend.sh`): entries of the current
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
- A PDF format whose file is not a PDF (68 MP3, 2 MP4, 8 saved Google Drive "virus scan" HTML pages were uploaded under
  the PDF format) gets `OcrNoTextError("File is not a PDF")` from `_check_pdf_file()` (cps/ocr_service.py, looks for
  `%PDF-` in the first KB). `/api/read/<id>/ocr/status/pdf`, the POST queue and the page answer 404, so the book page
  offers no OCR button and the job is never queued. The files themselves are left alone (`library/` is never edited);
  the fix for them is to replace or delete the format in Calibre
- TurboOCR page mode comes from `TURBOOCR_MODE` (default `ocr`: every page is OCR'd; `auto` keeps a PDF text layer when
  present). The cache key has no mode, so changing it does not redo cached books. To redo books on purpose, call
  `scan_book_ocr` with `ocr_service._load_cache` stubbed to return None (the new text replaces the old atomically and
  only after a successful run). Books added since 2026-11-18 were refreshed this way
- OCR coverage (2026-11-26): 20,672 of 20,774 PDF/EPUB formats have cached text (9,249 pdf, 11,423 epub). The remaining
  formats fail permanently and must not be queued again: 78 "PDF" files that are MP3/MP4/HTML (rejected by
  `_check_pdf_file`), 4 PDFs the OCR server cannot open (`INVALID_PDF`: 6972, 6967, 6966, 3820), 8365
  (`PDF_RENDER_FAILED` at page 102/110; Ghostscript rasterizes those pages fine, so it is the server's renderer),
  1 EPUB with no text layer at all (1339, 53 images only), 3 junk 2 KB EPUBs (7501-7503), and 2 PDFs over the OCR
  server's page limit (`PDF_TOO_LARGE`, default `MAX_PDF_PAGES` 2000: 17326 has 3,053 pages, 17813 has 2,595). Raise
  that limit on the server (a RAGFlow deployment at `TURBOOCR_URL`) before retrying those two. Queue work through
  `POST /api/read/<id>/ocr/<fmt>` (cap 5 pending), never many at once: the server is the bottleneck
- **An unreachable TurboOCR server is an outage, not a skipped book** (2026-12-09): on 2026-12-09 03:28 UTC port 8020 on the GPU
  host stopped answering, and the scheduled scan "completed" with `0 ready, 1275 skipped, 0 failed` in under 8 s, because every
  request failed in ~200 ms and `Unavailable` counted as a skip. `OcrError::is_server_unreachable()` (the request got no answer:
  `TurboOCR request failed`, now only the `.send()` error; a client-build fault has its own text) tells it apart from a file
  the server could not read. `OcrScan` now FAILS after `MAX_UNREACHABLE_RUN` (3) such answers in a row with "OCR server
  unreachable: ... Start TurboOCR and run the scan again" (visible on `/tasks`), and the books it did not reach stay unattempted
  and are retried by the next scan. A reader-queue job that failed this way reports `reason: "server_unreachable"` in its
  state JSON, and `/read/<id>/ocr/<fmt>/` says the OCR server cannot be reached instead of the generic failure text. HTTP
  errors, an interrupted stream and incomplete pages are NOT in this class. Test: `rust/backend/tests/ocr_outage.rs` (own binary,
  because `TURBOOCR_URL` is process-wide); with the guard disabled it reproduces the "8 skipped, Success" result
- **TurboOCR `feat/pp-doclayout-v4` compatibility checked 2026-12-04**: the running server advertises GPU/layout/tables/autorotate, and the branch keeps the same `/ocr/stream` NDJSON protocol (`meta`/`page`/`page_error`/`error`/`end`), page fields, `blocks` `{class, content, order_index, bounding_box}` and the same 25 class labels. Our Rust parser therefore remains wire-compatible. Not tested on that feature branch's actual candidate image with a real PDF. Its V4 model/decoder is claimed as default; output differences/quality still need corpus validation before switching the server image.
- The Flask viewer shells (`/read/<id>/<fmt>` -> epub.js/pdf.js/etc.) send `X-Robots-Tag: noindex`
  (`add_security_headers` in `cps/web.py`); do not also `Disallow` them in robots.txt or crawlers never see it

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
- **Search engines index the raw files**: `/files/*` and `/show/<id>/<fmt>` both answer with
  `Link: <https://pustaka.taratsa.id/files/<id>/<fmt>/<version>/<sig>>; rel="canonical"` (`_signed_file_url()` in
  `cps/helper.py`, no filename in the canonical form), so the `/show`, `/download` and filename variants all point at
  ONE cacheable URL; without it Search Console reported "Duplicate without user-selected canonical" for ~925 crawled
  `/files`/`/show` PDF/EPUB URLs. Google indexes both PDF and EPUB. `X-Robots-Tag: noindex` is limited to the viewer
  shells (`web.read_book`) and the `/show/readium/` chapter assets. `/files` copies are edge-cached for a year, so a
  header change there reaches crawlers only after a purge (`/files/*` or Purge Everything)
- The same canonical URLs are in the sitemap (`file-urls.json`, written by `seed.mjs` from `metadata.db` + the
  `flask_settings.flask_session_key` in `app.db`; only visible books, pdf/epub only). Sitemap inclusion and the
  `rel="canonical"` header must always name the same URL. The Node copy of `_file_version`/`_file_signature` in
  `seed.mjs` must be changed together with `cps/helper.py`; it relies on the app container's `TZ=UTC` when turning
  `last_modified` into an epoch. ~20.7k file URLs, 75.5k sitemap entries in 2 chunks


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
  `seed.mjs` always emits `/cover_thumb/<id>` and `/cover/<id>/og`. Each card is rendered ONCE and kept on disk:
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
