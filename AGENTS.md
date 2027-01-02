# Calibre-Web Fork Notes

## Repository Info
- Fork of upstream (janeczku/calibre-web); branch `taratsa`.
- Python app is gone: no `cps/`, no Flask/Python in the runtime image. Backend `rust/backend` (axum); routes, design
  and env vars in `rust/backend/README.md`.

## Deployment Pipeline

### Docker stack (`docker-compose.yml`)
- `calibre-web-automated` — stable TCP gateway on `:8084` (same `calibre-web:local` image, `taratsa_backend gateway`);
  nginx and Astro keep this address while the Rust backend (`calibre-web-backend` service, no fixed container name)
  rolls to a replacement replica. `scripts/deploy-backend.sh` pins the gateway to the old replica, scales the
  backend to 2, waits for the new replica healthy, atomically switches `docker/gateway/backend-target`, then sends SIGTERM to
  the old replica (graceful HTTP drain, `stop_grace_period: 300s`). See `DEPLOY.md`.
- Backend image: `Dockerfile` Rust 1.101.0 builder (rustup inside `rust:1.100.1-trixie`; no 1.101.0 image published
  yet) compiled with Forge → `debian:trixie-slim`; Python only in the model-export stage baking ONNX tone/emotion/NER
  models. Host toolchain pinned **1.101.0** by `rust-toolchain.toml`.
- `astro-frontend` — Astro SSR (`frontend/`), public site. No fixed container name: `pustaka-astro:4321` is the
  `astro-gateway` service (`taratsa_backend gateway`, target file `docker/gateway/astro-target`) in front of it.
  `scripts/rollover.sh` (also used by `deploy-backend.sh`) replaces a replica without dropping requests; Astro runs on
  our own `Bun.serve` adapter (`frontend/adapter/`, not `@astrojs/node`; `astro preview` unsupported), which drains on
  SIGTERM; `build-frontend.sh` still waits 30 s before stopping the old one and nginx `upstream astro` has
  `keepalive_time 10s`. Restart the app with `./build-frontend.sh` or `docker compose restart astro-frontend` (brief
  outage); `docker restart pustaka-astro` only restarts the gateway. Logs: `docker compose logs astro-frontend`.
  `rebuildd` runs at most hourly (`~/.config/pustaka/rebuildd.env`), so new books can take an hour to appear.
- **Web server is nginx** (container `nginx`, replaced Caddy): config `/home/wibi/apps/nginx/conf/`
  (`pustaka/pustaka.conf`, `pustaka/pustaka-main.inc` routes, `to-calibre.inc`/`to-astro.inc` with restart retry via
  `retry.js`, `upstreams.conf`). It reaches the apps on the `caddy_net` network. Every "Caddy"/Caddyfile/`@flask`
  mention further down is historical: apply routing, header and Cloudflare-peer rules to the nginx files.
- `luxir` — full-text index (nightly, `docker/luxir/Dockerfile`); `:9400` data, `:9402` admin; no published port,
  internal `search_net` only.
- nginx retries GET/HEAD while the recreate `rebuildd` does after each reseed; `pustaka-astro` has `init: true`
  (stop 0.6 s vs 10.5 s without it), do not remove it.
- `scripts/rebuildd.sh` (host) reseeds `frontend/src/data` from live DBs, rebuilds the Astro image and recreates
  `pustaka-astro` after 90 s of library quiet (see "Frontend reseed automation").

```bash
docker compose build                 # backend + Astro images
docker compose up -d
docker compose logs -f
./build-frontend.sh                  # seed + Astro image + recreate (rebuildd runs this)
```

- **Health check**: compose curls `/healthz/live` (30 s interval, 25 s timeout); nothing restarts on `unhealthy`.
  Slow answer = host IO or slow SQLite/search dependency.
- **Language codes stay Calibre's** (`rust/backend/src/language_names.tsv`): library stores ISO 639-2 terminologic
  codes (`nld deu fra msa ...`); `canonicalize_lang()` rejects aliases (`dut ger fre ...`); upload does NOT
  translate them, so `dut` is refused. Fix `hermes` to send `nld`/`deu`/`fra`/`msa`.

### Forge (Rust build backend)
Forge (https://github.com/0xtlt/forge; docs: README, `docs/{cli,docker,ci,architecture,benchmarks}.md`; MIT/Apache-2.0) is
a drop-in rustc codegen backend (no LLVM) plus a `forge` CLI wrapping Cargo and a shared content-addressed store.
- **Image build (since 2026-12-21):** `Dockerfile` builder is `rust:1.100.1-trixie` + `rustup toolchain install 1.101.0` (the forge binary needs glibc 2.38;
  bookworm has 2.36), installs the pinned release with upstream `install.sh` (`ARG FORGE_VERSION=v0.3.0`; the script
  checks the archive SHA-256, `forge setup` verifies the backend's OpenSSH signature), and runs
  `forge +1.101.0 build --release --locked`. `.cargo/config.toml` sets `-C target-cpu=native` for
  `x86_64-unknown-linux-gnu` (this host builds only for itself; artifacts use this CPU's AVX-512/VAES/SHA-NI/etc.
  and get SIGILL on older CPUs); both cargo and Forge read it, and the Dockerfile copies it into the builder;
  `[env]` also sets target-named
  `CFLAGS_x86_64_unknown_linux_gnu`/`CXXFLAGS_x86_64_unknown_linux_gnu = -march=native` for cc-rs C/C++ deps
  (bundled SQLite, zstd). `FORGE_VERSION=v0.3.0` ships prebuilt plugins for stable **1.101.0** (default), **1.100.1**, **1.99.1** and
  **nightly-2026-11-13**, and a plugin matches an exact rustc build. Bump `rust-toolchain.toml` and `FORGE_VERSION`
  together. Forge refuses a plugin under a group-writable directory (`scripts/fast-rust.sh setup` sets `go-w`).
  A toolchain without a plugin silently builds with LLVM;
  `--no-llvm-fallback`/`FORGE_NO_LLVM_FALLBACK=1` makes that an error; `forge doctor` reports the toolchain/plugin
  match. `forge --version` prints forge's version then Cargo's. Rollback image: `calibre-web:pre-forge-20261221`
  (or revert the `FROM` line and `forge build` step).
- **Store:** `~/.forge/store` is a BuildKit cache mount beside the registry, cargo-git and target cache mounts. It is
  content-addressed (BLAKE3 blobs under `v2/blobs`, manifests per unit under `v2/units`), keyed by compiler, target,
  flags and features, so another Forge release or toolchain misses everything. Cache only `forge store path`, never
  `target/`; `forge store gc --max-size N` caps it (default gc drops units unused 30 days), `forge store status` and
  `forge store verify` inspect/quarantine, `forge store explain` and `--explain-misses` say why a unit was rebuilt.
  Optional S3-compatible L2 cache (`[store.s3]` in `$FORGE_HOME/config.toml` or `FORGE_STORE_S3_*`; non-link units only).
  Reflink clones when store and target share a filesystem, else copies (`FORGE_STORE_LINK_MODE=auto|hardlink|copy`).
- **Never mix plain `cargo` and `forge` in one target dir** (forge#1202: `RUSTC_WRAPPER` is not part of Cargo's
  metadata hash, so each overwrites the other's units): separate `CARGO_TARGET_DIR`, or separate jobs. Host dev loop:
  `scripts/fast-rust.sh check|test ...` runs forge in a trixie container (host glibc 2.36), state under
  `~/.cache/pustaka-forge`; `setup` once, `doctor`/`shell`/any forge arg pass through. It passes `+<channel>` from
  `rust-toolchain.toml`, so dev builds use the pinned toolchain. `scripts/fast-rust.sh test` adds `--fast` by default (one process per test, parallel); pass `--no-fast`
  or set `FAST_RUST_NO_FAST=1` for Forge's plain harness. Local `cargo fmt --check`,
  `cargo clippy --release --all-targets`, `cargo test --release` remain plain cargo.
- **LLVM fallback:** build scripts always stay on LLVM; proc-macros/host libs are compiled by Forge by default on Linux
  glibc (one that fails to load or crashes rustc twice reverts); any other crate Forge cannot compile falls back one
  crate at a time, logged once per build as `forge: warning: <crate>: <reason>` and remembered. `--llvm` compiles all
  with LLVM; `--no-llvm-fallback` fails the build instead (release gates). On stable toolchains Forge scopes
  `RUSTC_BOOTSTRAP=1` to its own wrapped rustc/rustdoc calls only (never main Cargo, build scripts or fallback crates).
- **Codegen knobs:** release executables get Forge's own whole-program LTO by default (`FORGE_LTO=auto`; `0` off,
  `local`, `1`); `FORGE_TURBO=true` enables preview speedups (excluded from store keys): `FORGE_FAST_NOOP` direct no-op
  seal, `FORGE_CGU_CACHE` per-CGU function cache, `FORGE_LINKER=auto` (wild/mold/rust-lld; default rust-lld on Linux
  glibc). `FORGE_POWER=auto|eco|max` (max in headless Linux/CI), `FORGE_JOBS`, `FORGE_THREADS` (`-Zthreads`, `1` off),
  `FORGE_SCHEDULER=0` (disables the shared per-machine CPU budget), `FORGE_VERBOSE=1`. PGO (Forge's own, no LLVM
  tools): `FORGE_PGO_GEN=<abs dir> forge build --release`, run the binary, `FORGE_PGO_USE=<dir> forge build --release`.
- **CLI extras:** any Cargo command passes through (`forge build/test/check/clippy/run/...`, `forge +toolchain`);
  `forge watch` (inotify, no polling; `-x` chains commands); `forge test --fast` (one process per test, parallel,
  `--retries/--timeout/--junit/--filter`, exit 100 on failure, no doctests); `forge size`/`bloat` (section/crate/function
  sizes, `--diff`); `forge timings [--html]` (per-crate phases, store hits, critical path); `forge audit` (RustSec;
  `--licenses`, `--sbom cyclonedx|spdx`, `--deny-warnings`); `forge unused`; `forge outdated`; `forge du` (real target
  disk use); `forge dist`/`cross` (reproducible archives + `SHA256SUMS`, many targets); `forge docker
  init/build/prepare/cook` (generates a multi-stage Dockerfile with a cached dependency layer, `cook` = cargo-chef
  equivalent, plus forge-store cache mounts; it builds Forge from source by default — not used here, our Dockerfile
  installs the pinned release). `forge worktree seed` clones dependencies built in another worktree via CoW.
  Hosts with Foundry's `forge`: install with `--bin-name rforge` (`FORGE_BIN_NAME`); our image has no Foundry.
- **Measured 2026-12-21** (identical 4-CPU `rust:1.100.1-trixie` containers, backend only): cold build forge 5m29s vs
  cargo 7m13s, one-line edit 47 s vs 2m18s, binary 34.5 vs 43.9 MB; `forge test --lib` equals `cargo test --lib` (396
  passed, 2 ignored); no fallback warnings. In-image build 3m09s, binary 43.8 MB. NOT checked: run-time performance of
  Forge-generated code under production load (vendor claims -21 to -28%), tests beyond `--lib`.

### Frontend data and builds
- **Styling: plain CSS, no Tailwind** (removed 2026-12): reset + utility classes in `src/styles/base.css` (cascade
  layers, so unlayered site CSS wins). A new utility class must be added there.
- **Font: Gill Sans**, as on taratsa.id (Astro `fonts` in `astro.config.ts`, `--font-sans`). Licensed from Monotype and
  this repo is public: NEVER commit the files. `scripts/fetch-fonts.ts` downloads them (pinned SHA-256) into the
  git-ignored `src/assets/fonts/` before `dev`/`build`, so an image build needs taratsa.id reachable.
- **All seed output is bind-mounted, not baked**: `docker-compose.yml` mounts `./frontend/src/data` read-only at
  `/app/src/data` in `pustaka-astro`; `frontend/.dockerignore` excludes `src/data/*.json`, `books/`, `clippings/`,
  `video-transcripts/`. Image holds code only (`src/data/*.ts` bundled, stay); reseed = seed + restart; build runs
  only on CODE changes. Fresh clone must seed first: `./build-frontend.sh` or `bun run seed` (`frontend/`, Bun >= 1.3,
  `bun:sqlite`). Per-request data appears at once; memoised `readDataJson` snapshots only after restart (hence
  `build-frontend.sh` recreates).
- Astro build/SSR is Bun, not Node: `frontend/Dockerfile` pinned `oven/bun:1.5.0-slim` (host Bun 1.5.0 too; raise
  both together), runs `bun run build`. **Server compiled ahead of time** (Bun 1.5 `bun compile`, experimental): `aot`
  stage runs `bun compile ./dist/server/entry.mjs --asset dist/client --outfile /app/server-aot`; runtime holds only
  that executable (no `node_modules`/`dist`); Bun base stays for the `bun -e` healthcheck. Type errors fail the build.
  Warns on `@napi-rs/image` loader/non-constant `require()`; check `docker compose logs astro-frontend` after deploy. Rollback:
  `pustaka-astro:pre-aot-20261220` or a runtime stage with `dist` + prod `node_modules` running
  `bun ./dist/server/entry.mjs`.
- **Type check: `bun run check`** (`astro check` in `frontend/`; exit 1 on error, CI-usable). Type-checks `.astro`
  (`tsc`/Oxlint don't), runs `astro sync` first. `typescript` pinned `^6.0.3` (`@astrojs/check` 0.9.12 rejects TS 7).
  `tsconfig.json` sets `types: ["bun", "bun-types/test-globals"]`. Run after changing `.astro` files or `BookSummary`.
- Images: `@astrojs/image-napi` 0.1.0 is the `astro:assets` service; `src/utils/og-image.ts` uses `@napi-rs/image`
  1.16.1 (not sharp). No `<Image>`/`getImage`: covers are `/cover_thumb/<id>` (Rust WebP, CDN), video thumbs remote,
  logo in `public/`; `<Image>` would bypass that cache.
- OG PNGs cached in process (`renderBookOgImageCached`), LRU-bounded by `OG_CACHE_MB` (default 64, `0` disables).
  Key = SHA-1 over id, title, authors, first 3 tags, `cover_url`; dies with process (reseed recreates).
  `FilterType.Adaptive`; Cloudflare Polish still recompresses.
- **Cover-less OG cards** (`cardOgTemplate`/`renderCardOgImageCached` in `utils/og-image.ts`, shared LRU; responses
  `utils/og-response.ts`): `/og/home.png`, `/og/entitas.png`, `/og/entitas/<kind>.png`, `/og/entitas/<kind>/<slug>.png`
  render title, subtitle, count line, path. `BaseLayout` takes `ogImage`/`ogImageAlt` (set per page). Unknown
  kind/name → 404. NOT checked visually.
- **JSON snapshots are read at run time, not imported** (`frontend/src/data/load.ts`, `readDataJson(name, keep)`).
  `import x from '~/data/*.json'` bundles one JS module and keeps source/parse state resident beside parsed objects.
  Every consumer calls `readDataJson`, memoised per name; pass `keep: false` for files only needed to build something
  smaller (`ocr-ready`, `file-urls` for the sitemap, `wordpress-videos`, `entity-pages`). NEVER add a new `.json`
  import for a snapshot in `src/data`. Sitemap caches finished XML (`getCachedSitemapXml`).
- **`books.json` carries only what pages read from the index**: `slugBase`, `url`, `author_sort` no longer written
  (`bookPath()` rebuilds path from `slug`; `seed.ts` keeps `slugBase` for slug map). Still read: `timestamp` (sorts,
  search, stats, feeds), `last_modified` (OG ETag, feeds, sitemap), `identifiers` (ISBN, JSON-LD), `publishers`
  (grouping in `data/index.ts`); `cover_og_url`/`has_cover` only by image sitemap, derivable from `id`+`cover_url`.

### Video Transcripts (`/video/<id>/`)
- Collapsible "Subtitel" from `frontend/src/data/video-transcripts/<id>.json` (`{lang, lines: [[sec, text]]}`);
  absent/empty = no section. Loader `frontend/src/data/video-transcripts.ts`.
- `bun run enrich:video-transcripts` (needs `yt-dlp`; YouTube blocks datacenter IPs, use unblocked IP or `--cookies
  cookies.txt`). Resumable; no-caption videos get `lines: []` (`--retry-empty`). Read at SSR time via bind mount;
  video search index needs the admin button.
- **Browser fallback when yt-dlp is blocked**: Chromium tab (eval `browser`) opens `watch?v=<id>`, clicks "Show
  transcript"; read `transcript-segment-view-model` (`.ytwTranscriptSegmentViewModelTimestamp`, `[role="text"]`),
  group ~280-char paragraphs. `lang` guessed from stopwords. Internet Archive (`type: "archive"`) has no transcript.

### Video Catalogue (`/video/`, `/video/<id>/`)
- Three sources in `frontend/src/data/videos.ts`: WordPress crawl (`bun run crawl:videos`), Arsip Mei 1998
  (`bun run import:videos-mei98`, `scripts/import-mei98-videos.ts`), MasasilaM films
  (`bun run import:films-masasilam`, `scripts/import-masasilam-films.ts`).
- Mei 1998 (`collection: "mei-1998"`, `postId: 0`): Logos gives selection (ID, title, date); source gives the rest
  (YouTube oEmbed `v.yt`/`type: "youtube"`; `archive.org/metadata/<id>` `v.ia`/`type: "archive"`, thumbnail
  `archive.org/services/img/<id>`). Non-public IA items skipped with warning. `crawl:videos` keeps other collections;
  `import:videos-mei98` is idempotent.
- MasasilaM (42 films, `collection: "masasilam-film"`, `postId: 0`): played video = FIRST non-trailer entry of
  `GET /api/films/<slug>`'s `videoSources`; ID from `thumbnailUrl` or `directUrl`, else `POST
  /api/films/<slug>/watch/authorize` → `msl_wsid`+`watchJti`, `GET .../watch/config` with `X-Watch-Jti` (gate ~3
  calls/10 s; `GATE_GAP_MS` 4 s). Description = synopsis, `date` = release YEAR (`tahunRilis`); `catalogueUrl`/
  `rightsNote` → "Katalog film"/"Catatan hak cipta"; related from same collection. Dead oEmbed skipped; existing film
  in another collection kept.
- Channels: `bun run import:channel -- --channel @jakartanicus --collection jakartanicus`
  (`scripts/import-channel-videos.ts`): `yt-dlp --flat-playlist` on Videos/Live (not bot-checked), then each watch
  page for date/description (`videoDescriptionHeaderRenderer.publishDate`,
  `expandableVideoDescriptionBodyRenderer.attributedDescription`). Resumable (saves every 25, skips existing). 1,151
  entries; listing has no dates (approximate_date unusable); descriptions empty.
- **Summaries** (`frontend/src/data/video-summaries.json`, `{id: text}`): generated once (2026-12-24, omp small model,
  from title + subtitle) for videos without a provider description; used by meta description, JSON-LD, sitemap and page
  (labelled "Ringkasan dibuat otomatis"). No generator script in the repo: newly imported videos keep the fallback line.
- **Unavailable videos**: `bun run check:video-availability` (`frontend/`) rewrites `video-unavailable.json` (thumbnail
  404 and oEmbed 403/404). Those pages keep their text but have no thumbnail, player, `VideoObject` or sitemap entry.
  Rerun when GSC reports video sitemap errors, then `docker compose restart astro-frontend`. The crawl artefact `videoseries` is
  dropped in `videos.ts`.
- Detail pages embed `youtube-nocookie.com` or `archive.org/embed/<id>`; non-embeddable YouTube (`embeddable: false`)
  links thumbnail to YouTube. YouTube descriptions:
  `bun run enrich:video-descriptions -- --collection mei-1998 --concurrency 1 --delay-ms 2500` (429 after burst;
  `yt-dlp` "not a bot" on datacenter IPs).

## Download Tracking

### Anonymous Downloads
- Rust counts every anonymous download as user 0 (`download.rs`, same upsert as `ub.update_download`, connection has
  `PRAGMA foreign_keys=ON`); user 0 is the `__anonymous__` sentinel created at app.db init (`appdb_init.rs`).
- Counter policy: bot/crawler downloads COUNT (no UA filter), historical counts stay, no scheduled `popular.json`
  reseed, aborted transfers COUNT (increment when response built, before streaming).
- FK policy: foreign keys enforced ONLY on the download counter connection (hence sentinel row); app-wide OFF
  (`audit_log` keeps referencing deleted users).
- Hot Books is `/hot` and `/opds/hot`. Legacy `/downloadlist` is retired (`retired_legacy.rs` → 404).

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
- Atom feed format with OPDS profile; pagination (next/previous links); OpenSearch; OPDS 1.2
- OPDS 2.0 (`application/opds+json`) served by Rust via content negotiation on the same URLs (see "OPDS in Rust")

### OPDS in Rust
- `rust/backend/src/opds.rs` serves the anonymous guest's feeds: `/opds`, `/opds/osd`, `/opds/new`,
  `/opds/rated`, `/opds/stats`, `/opds/books[?offset]`, `/opds/books/letter/<x>`, `/opds/author[?offset]`,
  `/opds/author/letter/<x>`, `/opds/author/<id>`, `/opds/publisher`, `/opds/publisher/<id>`, `/opds/category[+letter]`,
  `/opds/category/<id>`, `/opds/series[+letter]`, `/opds/series/<id>`, `/opds/formats`, `/opds/formats/<fmt>`,
  `/opds/ratings[/<id>]`, `/opds/language[/<id>]`, `/opds/search…`; `/opds/stats` returns read-only JSON counts from
  `books`, `authors`, `tags`, `series`. `/opds/cover…` aliases go through `cover.rs` (original JPEG, no `Accept`
  negotiation). Everything else under `/opds/` is 404 after 2FA refusal (`opds_guard.rs`); no Flask path.
- **Byte parity**: Jinja white space, MarkupSafe escaping, werkzeug quoting; gettext `messages.mo` (`en`/`id`; others
  → `en`).
- **Guest gate (`opds::gate`) refuses**: cookie, `Authorization`, reverse-proxy login, anonymous browsing off, Google
  Drive, restricted column, **any custom column**, archived books, locale outside `en`/`id`, unported feeds (`hot`,
  `discover`, `shelfindex`; `readbooks`/`unreadbooks` → 404). Odd offset → 500 like Flask. `/opds/rated` is the
  deterministic exception (`ratings.rating > 9`, same guest visibility).
- **Search** ports `search_query` + `get_search_results`: LIKE over title, author words, tags, series, publishers,
  ordered by `books.sort`, `limit+1` estimate, narrowed by `books_fts` trigram index (`fts_index::ensure_fresh`
  rebuilds stale; LIKE fallback if unbuildable). Unicode `lower()` on metadata connection.
- **Analytics**: each rendered feed (Atom/2.0) sends one Umami `opds-feed` event (`src/analytics.rs`): `feed`,
  `format`, `entries`, country, UA; URL `/opds` or `/opds/<kind>`, never `/opds/search/<term>`. Downloads use
  `download::track` (`file-download`); `DNT: 1` skips, `UMAMI_URL=off` disables. Test: `tests/opds.rs`.
- **OPDS 2.0** when `Accept` prefers `application/opds+json` over Atom (bare `*/*` stays Atom): navigation/publications
  feeds, Readium metadata (BCP47 language via 11-code map, RFC3339 dates, series, description), `images`, acquisition
  link `http://opds-spec.org/acquisition/open-access`; pagination `numberOfItems`/`itemsPerPage`/`currentPage` +
  first/prev/next/last links; ajv-validated against `specs.opds.io/schema/feed.schema.json`; empty result →
  templated search link as `navigation`; `/opds/osd` stays Atom.
- Limits: `/opds/hot`, `/opds/discover` → 404. `/opds/language[/<id>]`, `/opds/ratings[/<id>]` only with the guest
  sidebar bit (else 404); labels `{} Stars` over ten-place Decimal, ISO language names `en`/`id`. OPDS 2.0 is
  Rust-only. Caddyfile comment saying feeds stay Flask's is stale.
- **Letter feeds/link encoding**: links print decoded path like Flask `request.full_path`, EXCEPT `%`, `#`, `?` →
  `%25`, `%23`, `%3F` (raw `%` got 400 from Cloudflare; 7 categories start with `%`); `<id>` still hashes DECODED
  path. Letter filter treats `%`/`_` literally (`LIKE ... ESCAPE '\'`, `letter_pattern`). Tests: `tests/opds.rs`.
  Rollback image `calibre-web:pre-opds-ocr-20261212`. Open: 41 titles have NUL bytes (invalid XML 1.0) so
  `/opds/books/letter/00?offset=270` is malformed (OAI/RSS strip them; OPDS Atom copies Flask).

### OAI-PMH (`/oai`)
- Rust serves `GET|POST /oai` (and `/oai/`) from `src/oai.rs` with mandatory `oai_dc`: Identify, ListMetadataFormats,
  ListSets (`noSetHierarchy`), GetRecord, ListIdentifiers, ListRecords. `deletedRecord=no` (no tombstones), second granularity,
  identifiers `oai:pustaka.taratsa.id:<id>`, 100 records/response, stateless resumption tokens
  `v1.<offset>.<from>.<until>`.
- Records = books the anonymous guest may see (guest language/tag filters); restricted column → 503. `dc:*` from
  Calibre: title, authors, tags, comment, publisher, publication date (import-date placeholder dropped), `Text`,
  format MIME types, `/book/<id>/` URL, ISBN/ISSN/DOI, languages, series + index.
- `OAI_BASE_URL` overrides advertised base (else `X-Forwarded-Proto` + `Host`); `OAI_ADMIN_EMAIL` default
  `redaksi@taratsa.id`. Responses `text/xml; charset=utf-8`, `private, no-store`; XML-illegal control chars removed.
  nginx must route `/oai /oai/*` to `calibre-web-automated:8084` before the Astro catch-all. Tests: `tests/oai.rs`.
## Search

### Frontend `/search` (Astro SSR - the site's search)
- `frontend/src/pages/search.astro` pages all sorted `searchCatalog(request)` matches (`frontend/src/utils/search.ts`),
  48 per `?page=N`, SSR `BookGrid`/`BookCard` including generated covers. The word index is in Luxir
  (`utils/catalog-index.ts`), not in the SSR process: collection `catalog_<books.json mtime>_<content hash>`, filled by
  the first search that finds it missing (Astro therefore calls the Luxir admin port, `LUXIR_ADMIN_URL`, default
  `LUXIR_URL` with `:9402`), the previous one is kept for the draining replica. Title 4 / authors 3 / tags 2 / series 2
  / publisher 1, every word also a prefix, all words required, typos (`[4, 8]` letters) and `search-synonyms.json` in
  the main box only. Filters, phrases, exclusions and sorting stay in `search.ts`. If Luxir fails, plain word-prefix
  matching over `books.json` answers (no typo tolerance) and Luxir is retried after 30 s.
  `noindex,follow`, CDN `s-maxage=300`
  (`frontend/src/middleware.ts`).
- Main input: `"exact phrase"` (whole words in order within one field or tag), `-word` (prefix exclusion), `-"phrase"`;
  unclosed quotes/lone `-` treated as plain text. GET works without JS. `title`, `author`, `publisher`, `series`, `tag`
  boxes AND together, exact-prefix (fuzzy 0) within field. `<details>` opens for `?advanced=1` or active fields.
- Catalogue-only filters: `lang` (stored ISO 639-2), `format` (`pdf`, `epub`), choices/counts via `searchFacets()`;
  `from`/`to` year excludes undated books (say so; `reliablePubdate()` rejects import dates, NEVER use raw `pubdate`);
  `sort` = `relevance` | `newest` | `title` | `year`. Removable criteria chips, “Hapus semua saringan” resets.
- 301 `/search?q=` → `/search/?q=`; `search.astro` 301 `?query=` → `?q=` preserving other params. Caddy redirects
  `old-pustaka.taratsa.id` `/search` and `/search/stored` ± query to `https://pustaka.taratsa.id/search/`;
  rollback remove `@oldsearch`/`@oldsearchbare` (`Caddyfile.pre-old-search.2026-11-27`).
- **One search, four sources**: plain page 1 only, parallel “Katalog”, “Teks buku” (top 5 `searchFulltext`),
  “Video & subtitle” (top 5 `searchVideoFulltext`), “Galeri” (top 12 `GET /api/gallery?q=...&per_book=1`, 2.5 s).
  Counts, full lists (`/search/text/`, `/galeri/?q=`), counted jump links for multiple nonempty groups. Failures
  local to block (`[fulltext]`, `[video-fulltext]`, `[gallery]`); advanced criteria/pages 2+ skip extra lookups.

### Backend search (OPDS)
- `opds.rs::search_page`: OR `LIKE '%term%'` authoritative. `fts_index.rs` trigram FTS5 candidates MUST include
  every LIKE hit; empty skips scan. Bypass prefilter for `%`/`_`, words <3 chars and controls; searchable custom
  columns disable it; any index error falls back to LIKE. `app.db` (`books_fts`, `books_fts_meta`), NEVER `library/`;
  check `calibre.books` fingerprint
  `COUNT(*)|MAX(last_modified)` each search, rebuild on change.
- `/opds/search?query=...` 302 to path variant, `config_books_per_page`, next/previous `?offset=N`.
  `/ajax/listbooks` and legacy book table 404 (`retired_legacy.rs`).

### Full-text search (inside the book text, Luxir)
- Top bar: one “Cari” to `/search/`, no mode tabs; “Pencarian lanjutan” under “Lainnya”. Filters always visible,
  dropdowns submit on change; only five field boxes folded (“Cari di kolom tertentu”, count badge, own submit).
  Autofocus only empty search. `/search/text/` links back to `/search/?q=`; examples, syntax help initially open
  and `searchableBooks()` count on start page only.
- `pages/search/text.astro`: SSR `noindex`, NEVER sitemap. Same `q` in parallel, “Teks buku” (`page`) then
  “Video & subtitle” (`vpage`); ignore `format`. Separate exact collapsed counts and pagers (20 × 25 max),
  `weight()` index-local. Best passage per book, progress via `seq`/`last`, `/read/<id>/ocr/<fmt>/` (no passage
  anchors). Per-index notice on failure; 503 + `Cache-Control: no-store` only if ALL configured indexes fail
  (`middleware.ts` rewrites only 200 HTML).
- Server-only `frontend/src/utils/fulltext.ts::parseQuery()` mirrored in `rust/backend/src/luxir.rs` for MCP:
  strip engine operators, max 200 chars/12 words. Both send one Luxir `simple_query` (`proximity: true`): all words,
  `"exact phrase"`, `-word`, `-"phrase"`; 7+ plain words require floor(60%). Zero hits with ≤6 terms: retry with `~1`
  on plain words. Old/current spellings (`Sukarno`/`Soekarno`) are alternatives from `search_synonyms.json`, kept
  identical in backend and `frontend/src/utils/` (a Rust test compares them). Text fields fold accents
  (`nfkc_cf`, `fold`); no stemming or OCR repair. Snippets come from Luxir's highlighter
  (`fulltext-snippet.ts::snippetFrom`).
- `/search/text/` language and year filters apply to book text only: Astro turns them into a book id list from the
  catalogue (`any_of` on `book`), so a language or date edit needs no reindex.
- Type-ahead: `titles` collection (title, authors) → `/search/suggest.json` (`instant_query`, max 4 concurrent) under
  both search boxes (`SearchSuggest.astro`). Rebuilt by the full-text rebuild; kept current by
  `fulltext_index::book_changed` / `titles_changed` and `Luxir::delete_book`. A schema change to any collection needs a
  reindex into a new volume.
- **Luxir 0.2.0-dev** nightly `32b74b1` (`docker/luxir/Dockerfile`: mutable URL, update SHA-256 with URL;
  expect reindex on upgrade). Volume `luxir_data_v41s` (index format 41, search-feature schema, 2027-01-02). Older notes: `f7532e9` reads index format 40 only and `3a98c2b` wrote 37: NEVER recreate `luxir` from
  a rebuilt image on the old `luxir_data` volume (every collection fails to load, search is down); index into a new
  volume first (`taratsa_backend fulltext-reindex` with `LUXIR_URL`/`LUXIR_ADMIN_URL` at a side instance), then swap.
  `f7532e9` streams results over 100 documents as one JSON object per line (`luxir::parse_response` joins them).
  The reindex skips books whose OCR cache this build cannot read (14 in 2026-12): copy their chunks from the old
  instance (`_search` by `book`+`fmt`, `_update`) or they drop out of search.
  Compose `luxir` / `pustaka-luxir:nightly`, container `pustaka-luxir`, `luxir_data_v40`,
  `mem_limit: 5g`, `cpus: 4`. NO auth: internal `search_net` only (backend, Astro, Luxir), NEVER publish ports.
  `LUXIR_URL=http://luxir:9400`; backend also `LUXIR_ADMIN_URL=http://luxir:9402` for creation/swap. BM25 lacks
  Manticore proximity boost; rankings differ. Rollback `calibre-web:pre-luxir-20261222`, `pustaka-astro:pre-luxir-20261222`;
  keep `calibre-web_manticore_data` until rollback unnecessary.
- `rust/backend/src/fulltext.rs`: `text_chunks(body, book, fmt, seq, last)`, ~900 characters split at paragraphs
  via shared `rust/text_html`; id `book*1_000_000 + format*500_000 + seq` (EPUB=0, PDF=1), `last` highest format
  `seq`. `DESC` pseudo-format (fmt=2) indexes the Calibre `comments` description: HTML→plain via `description::to_plain`,
  chunks by lines (`chunk_plain_text`), id `10_000_000_000_000 + book*500_000 + seq` (own id space, never inside a
  reader book's EPUB/PDF range). Description hits link to the book page ("Deskripsi buku"), not a reader; MCP
  `search_book_text` returns `format: "description"` and `reader_url` = book URL. `src/luxir.rs`: reqwest
  connect/query/write 2/8/120 s, bulk 1000, match-index `book`/`fmt`, list old ids then delete with replacements in
  same update (`commit_within_ms`). `tests/data/fulltext.json`, `tests/luxir_live.rs`. Rebuild includes description
  rows and removes stale `DESC` chunks; editor/agent-change/upload save hooks refresh `DESC`; CLI
  `taratsa_backend fulltext-descriptions` indexes descriptions only.
- OCR cache authoritative. `ocr_extract.rs` spawns `Luxir::replace_format` after caching, never fails OCR;
  `delete_book`/`delete_format` on removal. `POST /internal/fulltext/{replace,delete-book,delete-format}` loopback
  ONLY (else 403; 127.0.0.1:8084, `RUST_BACKEND_URL`); writer reads cache. Failed pushes logged, rebuild to heal.
- “Rebuild Full-Text Index Now”: `POST /fulltext/run` (`src/fulltext_index.rs`, admin + CSRF `X-CSRFToken`,
  concurrent 409); `GET /admin/fulltext/status` → `{running,total,done,progress,indexed,skipped,removed,message}`.
  Same CLI `taratsa_backend fulltext-reindex`: all PDF/EPUB `data` rows (both formats, skip uncached, 4 writers),
  remove departed books, then rebuild videos in same “Full-text Index” task.
- `rust/backend/src/ocr_cache.rs`: ALL backend access via `read_named`, `files`, `exists`, `write`, `remove`,
  never glob `*.json`. Physical `<book id>-<sha256>.json.zst` (request hash, level 9, temp + rename); logical
  `.json` for `ocr_status::cache_file_name`, `ocr_source` manifest and token cache. Read plain too; count once,
  compressed wins. Frontend `loadReadyOcr` decompresses heads (`scripts/seed-ocr-ready.test.ts`). Per-key files
  allow pruning: `CACHE_VERSION`, layout/source changes create new names; successful save prunes same book/format
  only, leaves unreadable files, logs delete failures. Deleted/unrefreshed books can retain old files.
- `taratsa_backend ocr-cache-compress [--dry-run]` (`ocr_cache::migrate`) resumable live ONLY after compatible
  backend deployed (older builds requeue migrated books). Verify round trip, preserve mtime (reader, sitemap,
  stats), remove plain last; differing twin keeps plain, exit 1. Rollback image: `calibre-web:pre-zstd-cache-20261218`
  (older backends do not look for `.zst`).

### Video and subtitle search (same page as the text search, 2026-12-04; results combined 2026-12-05)
- `frontend/src/utils/video-fulltext.ts`: same parser/retry; `collapse` by `video_key`,
  `head_sort: ["score desc", "kind asc"]`. Mark title hits, subtitle links to watch `?t=<seconds>s`.
  `pages/search/video.astro` 301 `/search/video/` → `/search/text/`, keep query/page, drop `corpus`.
- Separate `video_chunks(body, video_id, video_key, kind, ts, seq)` (book ids/facets incompatible).
  `fulltext::video_chunk_id`: `key*100_000 + kind*50_000 + seq`, key 1-based ascending video ids,
  kind 0 title / 1 subtitle line, split at 900 chars.
- `rust/backend/src/video_index.rs` reads read-only `frontend/src/data/wordpress-videos.json` and
  `video-transcripts/<id>.json` (`VIDEO_DATA_DIR`, else parent of `BOOK_SLUGS_PATH`). Malformed input fails run;
  wholesale `video_chunks_next` then atomic `_swap` preserves old search on failure. Rebuild manually after reseed;
  unavailable until first run. Scratch Luxir: `cargo test --release --test video_index_live -- --ignored`
  with `LUXIR_URL`/`VIDEO_DATA_DIR`.

### `/tasks` history
- Backend creates `app.db` `task_history`, `task_history_sequence` on startup; save create/start/finish. Restart
  fails waiting/running tasks (“Interrupted by backend restart”), NEVER reruns. Hidden `forget_when_done` deleted
  (info “hidden task finished; no history row kept”). Unbounded: all rows loaded/rendered, page or cap if long.
  Startup load failure logs and runs memory-only. `jobs::persist` waits up to 30 s for write lock, retries 3 times;
  failed writes MUST NOT disable history (`jobs::tests::a_failed_id_reservation_does_not_switch_history_off`).

## Memorial (`/memorial/`)
- Intended for remembrance archives in general (people, tragedies, e.g. `/memorial/pramoedya-ananta-toer/`,
  `/memorial/1965/`), not only mailing lists. Mailing lists sit under the "Arsip milis" heading of the index; do not
  design the index, titles or routes as if every memorial were a list. `pages/memorial/[...path].astro` serves the
  lists; another memorial gets its own page file (static routes win over the catch-all).

## Static Files
- Rebuild Astro for `frontend/public/` changes; Caddy `/static/*` → Astro `frontend/public/static/`, no backend
  static route. `rust/backend/assets/` (`ASSETS_DIR`): `translations/`, `sentiment_model/`, `generic_cover.jpg`;
  keep cover identical to public copy (new book folders, unknown ids). `frontend/src/data/` seed output mounted
  read-only into `pustaka-astro`, not baked in.
- `/read/<id>/pdf` (`pages/read/[id]/pdf.astro`): Vite `PDFViewer`, NOT stock viewer; `#page=N` for gallery.
  `GET /api/read/<id>/pdf` JSON only. Upgrade pinned `frontend/package.json` via `bun add --exact pdfjs-dist@<v>`.
  `scripts/pdfjs-assets.ts` (`prebuild`/`predev`) copies worker, cmaps, standard fonts, wasm, icc profiles and
  images to generated ignored `frontend/public/pdfjs/`; patches worker `Catalog.getPageDict` to avoid fetching
  every flat `/Pages` dictionary before page 1. Build MUST fail if patch no longer applies.

## Upstream Sync
- `git fetch upstream && git merge upstream/main`; resolve conflicts manually. NEVER `git reset --hard upstream/main`.

## Important Notes

### Split book files (second volume)
- `metadata.db` lives in `config_calibre_dir`; book folders in `Settings::book_path()` (split setting). Never join a
  book path onto the database directory. `export.rs` re-roots the pinned crate's paths; `seed.ts` uses
  `LIBRARY_BOOKS_DIR`; Compose/`backup.sh` use `BOOKS_DIR` (+ `BOOKS_SENTINEL`). See `DEPLOY.md`.

### DO NOT Touch
- **NEVER modify or delete files in `library/` folder** - these contain production book files

### Repository layout
- `rust/backend/` HTTP backend (routes/design/env in `README.md`); no Flask `cps/`.
- `rust/taratsa_text/` corpus/entities, `rust/text_html/` shared HTML chunker, `rust/rebuildd/` host reseed daemon.
- `frontend/` Astro; `scripts/`, `docker/`, `Dockerfile`, `docker-compose.yml`, `build-frontend.sh`.
- `library/` production books; `data/` app.db, OCR cache, clippings.

### Key Features
- Umami downloads (browser + server), anonymous Hot Books downloads, OPDS, app-level WebP covers.
  `BaseLayout.astro` `data-errors="true"` for uncaught JS/rejections (Monitoring → Errors, Umami v3.5+ migration
  `27_add_error_tracking`). Reader load events `epub-read` / `pdf-read` (`book_id`, `format`, `title`);
  standalone Rust pages (`epub_page.rs`, `reader.rs`) load tracker themselves.
- Formbricks (`BaseLayout.astro`, `feedback.taratsa.id`, workspace `cmuxi018b…`): clear stored `error` status;
  preflight SDK sync via `GET .../api/v1/client/<workspace>/environment` with same `Content-Type`, call `setup()`
  ONLY on `ok`. Otherwise skip widget: failed first sync caches missing config for 10 min and throws inside SDK.
  `user` identification enterprise-only.
- Numeric `/book/<id>/` 301 to slug via `legacy.rs`, `BOOK_SLUGS_PATH` reread on mtime change. Bind-mount
  `frontend/src/data` DIRECTORY, not file: inode replacement leaves single-file mounts stale, new books 404.
- Scandinavian minimal (`github.com/ericzakariasson/scandinavian-design`): `frontend/src/styles/global.css`
  `var(--*)` tokens only, alpha-black/light and alpha-white/dark, no tinted grays. Neutral focus, stars and
  highlights; red `--accent` primary actions only. UI radius ≤4px.
- `BaseLayout.astro` brand `.logo-light`/`.logo-dark` switched by `global.css` like theme icons (`data-theme`
  overrides `prefers-color-scheme`; not `<picture media>`). Regenerate `public/logo-taratsa-white.{png,webp}`
  when black logo changes (RGB 255, preserve alpha); JSON-LD `logo` stays black PNG.

### Fixity, backup and preservation (2026-12-16)
- Assessment `docs/preservation-assessment.md`; policy `/kebijakan-preservasi/`
  (`frontend/src/pages/kebijakan-preservasi.astro`): "Status saat ini" must match facts.
- `fixity_file` (app.db, `fixity::open`; `book_id, format, rel_path, sha256, size, mtime_ns, status, kind,
  previous_sha256`): one baseline per `data` row. `status` `ok|changed|corrupt|missing` (`corrupt` = same size/mtime,
  different bytes; `changed` = size/mtime moved); `kind` `ok|empty|wrong-type|truncated|bad-zip`. Passes never alter
  baselines; "Keep as is" (`/admin/fixity`) or deliberate writes (`record_path`) rebaseline, old hash in
  `previous_sha256`. Writers/replacers MUST call `record_path`; deletes MUST call `fixity::forget` (or add the table to
  `books_delete::forget_in_app_db`).
- **Run**: `/admin/fixity` "Verify now" (job "Checksum Verification") or
  `docker compose exec calibre-web-backend /usr/local/bin/taratsa_backend fixity [all|new] [limit]` (exit 1 on corrupt,
  changed or LOST; `fixity-manifest` prints `sha256sum -c`). LOST = baseline exists, file gone; absent at first pass is
  `missing` (stderr warning only). Detached as `abc`, never root.
- **Backup**: `scripts/backup.sh run|status|restore-test` (restic/rclone, `~/.config/pustaka/backup.env`): fixity
  first, refuses corrupt/changed/lost, snapshots both DBs, `.key`, clippings, verifies, writes
  `data/backup/confirmed.sha256` (`/config/backup` in container).
- **PDF replace** (`PdfCompress` with `replace`): needs a baseline match (`fixity::gate_replace`), writes a temp file,
  refuses gain <1 MiB and <5%, then `pdf_verify::same_content` (every page rendered at 600 px, tile difference; `pdftotext`
  text kept) before an atomic rename. The original is hard-linked to `<book files>/.pdf-originals/<book>-<time>.pdf` for
  30 days (`purge_originals`, daily and per job; `POST /admin/pdf-audit/restore`). OCR text and gallery scan identity move
  to the new file (`carry_derived`). No off-host backup. Torrent staging links point at the library path, so a replaced
  file no longer matches older torrents.
- **OCR floor**: drawn image size (repeated placements, form transforms, inline images); each image is sized for its
  largest draw, never below a 2500 px long edge or its original size. Test:
  `pdf_audit::tests::small_scans_and_the_ocr_floor_are_kept`.

### Duplicate detection (`/duplicates`)
- Rust owns all: `duplicate_index.rs`, `duplicates_admin.rs`, `duplicates_resolve.rs`. Key contract
  `duplicate-index-v1`: `duplicate_book_key` + `duplicate_index_cache`; lowercase title/primary author/language/series/
  publisher, sorted lowercase formats, SHA-256 over enabled `(field,value)` list; group hash MD5 of lowercase
  `title|author`.
- `duplicate_settings` row 1: fields, scan method, schedule, auto-resolve strategy/cooldown, format priority. Scan
  queues `DuplicateScanJob`, incremental; untrustworthy baseline or batch over `MAX_INCREMENTAL_BOOK_IDS` rebuilds in
  place. Bulk changes debounce one scan (20 s quiet, max 120 s). Full scan reads `MAX(id)` from `metadata.db`.
- Writes chunk 500 rows/transaction: a whole-library transaction holds the app.db write lock past the 30 s busy
  timeout, blocking 2FA logins/download counters. Failure leaves `scan_pending=1`; next scan deletes/rebuilds.
- Resolution is a queue job: `/duplicates/execute-resolution` returns `{queued, task_id}`, concurrent gets 409; poll
  `/duplicates/resolving`. Deletion reuses `books_delete`/`books_merge`, backs losing folders under
  `<app.db dir>/processed_books/duplicate_resolutions/`, writes one `action="duplicate_resolution"` audit row.
  `/duplicates/invalidate-cache` is CSRF-exempt.
- Repair stale index:
  `docker compose exec calibre-web-backend /usr/local/bin/taratsa_backend rebuild-duplicates`; test
  `duplicate_index::tests::a_full_scan_finishes_and_records_the_library_high_water_mark`.

### EPUB Reader (Readium ts-toolkit)
- Publication routes served by Rust (`rust/backend/src/readium.rs`, `@rust_readium` in production Caddyfile, backup
  `Caddyfile.pre-readium.2026-11-27`). Manifest/positions match Flask's `json.dumps`; change `pyjson.rs`+`readium.rs`
  together, rerun comparison. Clean XHTML/SVG byte-exact; active markup (`<script>`,
  `on*`, `srcdoc`, `javascript:`), all `text/html`, unparsable markup sanitised or 404 in Rust, never proxied; verified
  cookie gets that user's filters.
- Session cookie verified in `rust/backend/src/session.rs` (`URLSafeTimedSerializer`, salt `cookie-session`, `hmac`
  derivation, sha1, zlib payload, 31-day age, `user_session` row check); invalid = anonymous. Changing signer/salt/
  lifetime/revocation columns requires `session.rs` + itsdangerous comparison (`SESSION_TEST_COOKIE` in
  `tests/files.rs`).
- Reader shell rendered by Rust for anonymous visitors (`rust/backend/src/epub_page.rs`): mints Flask session cookie
  and Flask-WTF token (salt `wtf-csrf-token`, `django-concat`, NOT session's `hmac`; `validate_csrf` rejects it).
  Labels: `src/reader_strings.json` (`tools/gen_reader_strings.py`). Logged-in, invalid cookie, `kepub`, trailing slash
  stay with Flask. `include_str!` templates MUST also go in the Dockerfile builder stage.
- `/read/<id>/epub` (`frontend/src/pages/read/[id]/epub.astro`, `frontend/src/scripts/reading/epub.js`) uses Readium
  `EpubNavigator` from npm (`@readium/navigator@2.19.0`, `@readium/shared@2.11.0` in `frontend/package.json`), bundled
  by Astro with the page (no committed `readium.js`). The navigator cannot read zips, so `rust/backend/src/readium.rs`
  builds manifest + positions (~1,024 chars each) and serves `/show/readium/<id>/{manifest.json,positions.json,<member>}`
  with `private, no-store`; same viewer permissions. `frontend/astro.config.ts` Vite plugin reduces Readium's blob-iframe
  `script-src` to `blob:` only (injected scripts load from `blob:` URLs); the build fails if the upstream
  pattern disappears. Bump `@readium/*` versions and rebuild; do not commit a static bundle.
- `EpubPreferences` (theme, font size 70-300% via Readium CSS `zoom`, font family, columns, **text alignment**
  default/left/justify) in `localStorage` (`calibre.reader.*`); position per book under
  `calibre.reader.locator.<id>`. `/ajax/bookmark` stores a Readium locator JSON; old CFI bookmarks ignored.
- CSP allows `blob:` frames (`frame-src`) and `blob:` scripts (`script-src-elem`, repeats `default-src` sources):
  blob-iframe chapters + blob-URL scripts.
- **Sanitiser type = the OPF manifest's declared type** (`readium::rendered_type`), not the extension: the navigator
  renders by the declared type, so `ch1.xml` declared XHTML is stored XSS if sanitised by name. Two different markup
  declarations -> 404; no member is ever served with a JavaScript type. Sanitiser change -> bump `SANITIZER_VERSION`.
- **Chapter sanitising**: toolkit sandbox `allow-same-origin allow-scripts` lets chapter scripts reach `window.parent`
  (logged-in page/CSRF token). `readium.strip_active_content()` removes `<script>`, `on*`, `srcdoc`, `javascript:`
  from XHTML/HTML/SVG members before `/show/readium/<id>/<path>`; all markup parsed (not regex: misses
  `java&#9;script:`), clean byte-exact, unparsable 404.
- **Layout**: `#viewer` inside `#stage` (`read.html`, `css/main.css`); Readium measures container's PARENT: `#stage`
  gutter `padding: 0 clamp(56px, 7vw, 140px)`, `#viewer` width inline from fitted columns, frames `width/height: 100%`.
  NEVER pin `#viewer iframe` fixed or `#viewer` to percentage width.
### Corpus Statistics (`/data`)
- `/data` (Astro) shows library totals (`frontend/src/utils/library-stats.ts`, once per SSR process; reseed + image rebuild refreshes) and whole-corpus text stats (`components/CorpusAnalysis.astro`, `src/styles/analysis.css`). Per-book analysis = "Tentang teks" block.
- **Collection analytics**: seed writes `src/data/collection-analytics.json` (`frontend/scripts/collection-analytics.ts`, tested `collection-analytics.test.ts`): layer coverage, cohort splits (format/language/decade, profiled books only, EPUB over PDF, years 1800..2029), spelling-era table, entity store/attempt summary. `pages/data.astro` reads `getCollectionAnalytics()`; hidden when absent. Methods page `/data/metodologi/` (`pages/data/metodologi.astro`, sitemap, linked from `/data` and book/entity pages): keep numbers/limits in sync with `constants.rs` and AGENTS. Seed keeps previous file when all analysis stores unavailable.
- **Period word trends**: `Builder::prepare_trends()` picks top 2,000 non-stopword candidates (>=4 letters, df >=5); `analysis_job::build_corpus` reads dated books' token caches in a second batched pass via `add_trends_tokenized()`; `corpus.json` `result.word_trends` buckets (pre-1900 + 1900s-2020s, >=20 dated books each) top 10 over/under `[word, tokens, books, ratio]` (over: >=20 tokens on >=5 books, ratio >1; under: <1; ratio = decade share / all dated profiled books); years 1800..2029. `CorpusAnalysis.astro` shows "Kata menurut dekade terbit" (optional). `taratsa_backend text-analysis` runs same rebuild from shell (admin button needs browser session).
- **Spelling-era badge**: lowercase words only (names keep old spelling). `orthography::from_counts` (>=300 tokens): `dj`/`tj` share < 0.004 -> `modern`; else `oe` share >= 0.01 -> `van_ophuijsen`, else `soewandi`. `book_text.json` `spelling` only for books tagged `ind`/`msa`. Heuristic, label accuracy unmeasured; shown under "Tentang teks" linking `/data/metodologi/#ejaan`.
- Stats derive from OCR/EPUB text cache, never files. Plain Rust lib `rust/taratsa_text` (`CorpusBuilder.add()/result()/book_text()/author_text()` + `html_to_blocks()`, shared with `fulltext.rs`); `analysis_job.rs` drives it on blocking thread (similarity rayon pool <=6). `src/constants.rs` single source for tuning/versions. `cargo test` covers pipeline.
- Hyphenation joined before word counting (`html_to_blocks` in `rust/taratsa_text/src/text.rs`): attached hyphen + whitespace + lowercase continuation -> one word (`Nasio-\nnal` -> `Nasional`). Repeat (`kata- kata`) stays reduplication; spaced dash (`sekunder - pertanian`) not a break; `1990- an` untouched. Cost: compound broken at line end loses hyphen. Same function cuts full-text chunks, so change needs full-text reindex + corpus rebuild (`ANALYSIS_VERSION` 10).
- Rebuild: `build_corpus()` feeds `add_many()` batches <=64 docs or 48M chars. Tokenizing on rayon pool <=6 threads (leaves one core for web loop); counting serial in input order (vocab ids and n-gram singleton drops depend on order). Bit-identical to serial `add()` (`cargo test`). ASCII lower-cased bytewise. Luxir full-text index (`TaskFulltextIndex`) keeps 4 writers, per-book locks, background segment merges.
- Sentence tone ("Nada kalimat (model)"): multilingual transformer on sampled book sentences (every language). Model `Horizon-Labs/multilingual-sentiment-small` (Apache-2.0, ModernBERT-small, 3-way); int8 ONNX `onnx/model_quantized.onnx` pinned in Dockerfile `models` stage into `cps/sentiment_model/` (git-ignored). ONNX Runtime via `ort` (`ORT_DYLIB_PATH`) + `tokenizers`; `rust/taratsa_text/src/onnx.rs`, `classifier.rs`, `tone.rs` (`ToneScorer`). `cps/sentiment_store.py` reads OCR cache, points models at files, walks books (`cps/sentiment.py` gone). `SENTIMENT_THREADS` default 4 intra-op threads. Accuracy measured on NusaX review sentences (direction, not book prose).
- Old-spelling normalisation: `rust/taratsa_text/src/orthography.rs`, applied while sampling (`classifier::sample_sentences`). Van Ophuijsen rules `dj->j tj->c nj->ny sj->sy ch->kh oe->u j->y`, order significant (`dj` before `j`); Soewandi same without `oe->u`; modern unchanged. Residual errors mostly `j->y` where `j` is right.
- Sentence tone data flow: admin "Compute Sentence Tone Now" (`POST /sentiment/run`) queues `TaskSentenceTone` (`cps/tasks/sentiment.py`); 60 sampled sentences/book, sequential; first full pass runs separately so worker queue not held. Writes `<OCR_CACHE_DIR>/../analysis/sentiment_sentences.json` (`{version, built_at, model, books: {id: {score, positive_share, sentences}}}`, version `SENTENCE_TONE_VERSION`, not `ANALYSIS_VERSION`; `seed.ts` regex-reads it). Sets `progress` per book, message "Scoring sentence tone: N of M books" (store rewritten every 200 books). Deterministic sample (60 smallest hashes of book id + index). `score` = mean(pos prob - neg prob), calibrated (median 0, clip +-1, cap 4); `positive_share` = positive share of non-neutral sentences, `null` below 30. Labels "cenderung positif" >=+0.25, "cenderung negatif" <=-0.25, else "berimbang". `loadSentenceTone()` merges as `text.tone`; missing/version-mismatch = no line. Re-run + `./build-frontend.sh`.
- **Trap: `text` may contain only `tone`**: `seed.ts` builds `text` from corpus profile AND tone record, so a scored book not yet in a corpus rebuild gets `text = {tone}` with no `top`/`distinct`/`phrases`/`words`/`similar`; page threw on `text.top.length` (500). Every `BookText` field except `tone` optional in `types.ts`; page reads lists via `?? []`. Any NEW use of corpus fields on book page MUST tolerate missing fields; rebuild + `./build-frontend.sh` fills block.
- Model emotions ("Emosi dominan (model)"): one RoBERTa per language, MIT. Dockerfile `models` stage (`docker/export_emotion_onnx.py`) exports + dynamic int8; deterministic export, files pinned, so tool upgrade fails build. Indonesian `StevenLimcorn/indonesian-roberta-base-emotion-classifier` (EmoT 5 labels); English `SamLowe/roberta-base-go_emotions` (GoEmotions 28). Routing: Calibre tag `eng` -> English, `ind`/`msa` -> Indonesian, untagged by function words (>1.5x Indonesian); no other language. Reads first 40 sentences of tone sample; stores top 3 labels with shares of non-neutral labels as `tone.emotions` + `tone.emotion_language`; "neutral" dropped; page maps labels to Indonesian names. ~2x tone pass. Accuracy measured on tweets/reviews.
- Storage: `<OCR_CACHE_DIR>/../analysis/corpus.json` (`/config/ocr-cache/analysis`), rebuilt whole, never patched. Supported `MIN_SUPPORTED_ANALYSIS_VERSION` (13) through `ANALYSIS_VERSION` (16): v13-v15 readable (legacy lexicon fields stripped when seeding); unsupported ignored. Optional metrics need no OCR/entity/tone redo.
- **Scan ordering**: OCR/entity/sentence-tone scans do books without results first, stale next, current last, descending book ID. Freshness: OCR exact file/cache key; entity model version + OCR fingerprint; tone store version only. Whole-library entity/tone skip current; per-book requests still rescore. Paused runs keep order/checkpoint. Corpus: no-profile inputs first, other `ANALYSIS_VERSION` next, current last, but all cached inputs still participate (frequencies/rankings/similarity/trends cannot skip analysed books). Corpus writes three files only after pass (interrupted rebuild repeats aggregation; token caches avoid re-tokenizing). OCR/entity/tone keep per-book checkpoints.
- **Snapshot compatibility**: writer is `ANALYSIS_VERSION` 16; seed accepts v13-v16, strips obsolete lexicon `sentiment`, preserves transformer `tone` and model-emotion fields.
- **Incremental corpus rebuild**: `build_corpus` caches tokenization at `<OCR_CACHE_DIR>/../analysis/token-cache/<OCR source stem>.tok`, keyed by OCR cache identity (`CacheKey`/`cache_file_name`: id, format, name, size, mtime, `CACHE_VERSION`) + `TOKEN_CACHE_VERSION`. `rust/taratsa_text/src/token_cache.rs` stores compact `Tokenized`, bounds validated; temp+rename; failures logged once. Valid caches skip OCR parse/re-tokenize in normal + trends passes; misses re-tokenize on Builder pool before aggregation. `<analysis>/corpus_inputs.json` records versions, documents, ordered entries (id/format/path/name/authors/languages/year/ocr_source). Same manifest + valid outputs at current `ANALYSIS_VERSION` -> skip, return stored count; any change forces rebuild. Prune unreferenced `.tok` best effort. Bump `TOKEN_CACHE_VERSION` for tokenizer/`text_html`/layout changes, `ANALYSIS_VERSION` when statistics change. Not incremental aggregation: corpus-wide data reads every cached input.
- **OCR statistics on `/data`** ("Kecepatan OCR", `CorpusAnalysis.astro`): rebuild adds `ocr` to `corpus.json` `result` (`rust/backend/src/ocr_stats.rs` in `build_corpus`, NOT `taratsa_text::Builder`); only refreshed by "Compute Text Analysis Now"; no `ANALYSIS_VERSION` change; missing `ocr` = no panel.
  - **From cache** (PDF only): `ready` PDFs' `processing_time_ms`/`page_count`/`pages_routed_to_ocr` give pages, OCR/text-layer pages, server hours, pages/s percentiles + overall, seconds/doc; text-layer-only excluded. Per-day series uses cache mtime (re-OCR overwrites) = "texts last written that day".
  - **From attempt log** `<OCR_CACHE_DIR>/../analysis/ocr_attempts.jsonl` (JSONL `at, book, format, outcome, [pages, ocr_pages, server_ms], wall_ms, [reason]`): `extract_book_ocr()` logs every real extraction (not cache hit/`NotReady`), including failures `unavailable` (retried next scan), `no_text`, `not_found`; `wall_ms` includes upload+queue time. Page groups reasons (`reason_group`), no host/path. Starts at ship date ("Percobaan sejak <date>"). `summarize()` reads ~26,000 files, corpus rebuild only.
- Book page "Tentang teks" (`pages/book/[id]/index.astro`, `book.css`): rebuild writes `analysis/book_text.json` (`{version, built_at, books: {id: profile}}`, no API route); `seed.ts` `loadAnalysis()` merges into `src/data/books/<id>.json` as `text` (`BookText`); outside version window ignored. Profile: `words`, `longer_than`, `spelling` (optional), `top` (12 frequent non-stopwords), `distinct` (12 by count x log(books / books using word), after final document frequencies), `phrases` (<=8 bigrams/trigrams >=3 times; trigram 1.5x, contained dropped). Words need >=`CLOUD_MIN_LENGTH`, >=`BOOK_WORD_MIN_COUNT`, non-stopword; list < `*_MIN_SHOWN` hidden. Only top `BOOK_CANDIDATES` scored for `distinct`. Reading time = words / 200. New OCR text only after rebuild + `./build-frontend.sh`; rule change -> bump `ANALYSIS_VERSION`.
- Entity mentions (`text.entities`, optional; "Tentang teks"): NER model, separate job (`POST /admin/entities/run`, via `/admin*`), `rust/backend/src/entity_job.rs` + `rust/taratsa_text/src/entities.rs`. Writes `analysis/entities.json` (`{version: ENTITY_VERSION, built_at, books: {id: {person, location, organization, event, law, year}}, sources: {id: sha256(ocr markup)}}`); NOT part of corpus rebuild (`corpus.json`/`book_text.json`/`ANALYSIS_VERSION` untouched). Seed merges `books[id]` into `text.entities`, ignores `sources`, accepts `ENTITY_VERSION` or older store (`storeIsUsable` in `scripts/entity-index.ts`; version bump never blanks lists), missing categories empty + warn, newer refused. v5 added `event`, `law`, `year` (4-digit years in `DAT` spans, 1500-2099, standalone digits); gazetteer span retypes model; unclosed bracket cut. **Redeploy remote before v5 run** (`ner_http.rs`). Per book: `POST /admin/entities/book/<id>` (REPROCESSES even if stored; full run skips unchanged OCR fingerprint). Job cancellable/pausable/resumable: reprocesses when OCR fingerprint != `sources[id]`, skips matching records at `ENTITY_VERSION` (1), checkpoints every `ENTITY_WRITE_EVERY` (50) + pause/cancel/error. Model `cahya/bert-base-indonesian-NER` (MIT) int8 ONNX in Dockerfile `models` stage (`NER_MODEL_ROOT` default `<SENTIMENT_MODEL_ROOT>/ner`). v6 reads EVERY sentence 40-600 chars (v1-5 sampled 120); `PER`->person, `GPE`/`LOC`/`FAC`->location, `ORG`/`NOR`->organization; variants merge; lowercase/generic nouns dropped; arrays `[display_name, mention_count]`, sorted count/name, max `ENTITY_MAX_NAMES` (10)/kind, min `ENTITY_MIN_MENTIONS` (2); older counts sampled. Missing model fails this job only. Gazetteer `rust/taratsa_text/src/entities_gazetteer.tsv` (11,863 names from `https://langka.logosid.app`; `use=reference, ai-train=no`): types/spells known names, counts missed ones except model spans; folds case/punctuation/old spelling; one-word match >=`ENTITY_GAZETTEER_MIN_DOCUMENTS` (5) index docs, non-stopword. Keep `cahya` unless labelled-OCR study says otherwise.
  **Remote mode**: `ner_server` (`rust/backend/src/bin/ner_server.rs`, `ner_http.rs`) serves `POST /v1/ner` (`{"sentences":[...]}` -> `{"mentions":[[{"start","end","category"}]]}`; <=256 sentences/1 MB; 400/503/500 errors). Job calls `NER_URL`, 300 s timeout, checkpoints finished books before failure; gazetteer/aggregation stay in app (`entities::spans`/`summarize`). **`NER_URL` required**: production `.env` `http://100.73.167.16:8085`; compose refuses start unset. Compose `ner` service removed; app image still bakes local `cahya` + ONNX Runtime which unset would silently use and write wrong-model store. `docker/Dockerfile.ner` builds remote image (CUDA), not run here. Bump `ENTITY_VERSION` (not `ANALYSIS_VERSION`) for rule/model changes. v3 `cahya` store saved at `analysis/entities.v3-cahya-2026-12-08.json`.
- **Homepage ranking "Tokoh, organisasi, tempat, peristiwa, dan hukum" + name pages** (`components/EntityRanking.astro`, below "Daftar Terbaru"): top ten mentioned people/organisations/places/events/laws/years. `seed.ts` writes `src/data/entity-index.json` + `entity-pages.json` via `scripts/entity-index.ts` (`buildEntityIndex`, tested `entity-index.test.ts`); `scripts/slug.ts` single slug implementation. Rows `[name, mentions, books, slug]`: `mentions` SUMS book counts (whole text from v6, older sampled); name needs >= `ENTITY_MIN_BOOKS` (2) books so one book cannot top library and every book-page link has target. Merge ignores case/padding only ("Sukarno"/"Soekarno" separate); spelling = most mentions, capitalised wins close call. Slugs per category in rank order, collisions `-2`, `-3`. Empty column hidden; year chronological. Event/law/year lists roughest; unmeasured.
- **Whole-text entity extraction** (`ENTITY_VERSION` 6; 26,957 books): `entities::book_sentences()` returns every 40-600-char sentence in order (`ENTITY_SAMPLE` gone). Job gathers `WINDOW_BOOKS` (16) books or `WINDOW_SENTENCES` (4,096) sentences; `Remote::spans_many` sends <=256 sentences/900 kB per request (`ner_http.rs` `MAX_SENTENCES`/`MAX_BYTES`) on `REQUEST_WORKERS` (8) threads; results per book in request order; failed request fails book and stops new ones, earlier window books stored. v5 readable until replaced; counts never mixed: version change restarts and first checkpoint OVERWRITES `entities.json` with partial v6 — copy v5 to `entities.v5-sampled-2026-12-09.json` first; don't reseed mid-run unless losing lists is acceptable.
- **Entity extraction statistics**: job logs each book read to `<OCR_CACHE_DIR>/../analysis/entity_attempts.jsonl` (`{at, book, version, outcome, sentences, chars, requests, wall_ms[, reason]}`, `crate::entity_stats`); skipped current books not logged. `wall_ms` = first-to-last request span, not GPU time. `build_corpus` attaches `corpus.json` `entities` summary beside `ocr`: counts, per-book means/median/p90, `busy_hours` (sum of spans, NOT server time), sentences/s, failure causes, per-day series. GPU utilisation not estimated. `entities` absent until logs exist. `/data` shows processed books, per-kind counts and latest-per-book attempt summary from `collection-analytics.json`.
- **Entity directory (`/entitas/`)**: 72rem centered container; six kind sections CSS grid; intro 46rem. Homepage headings have one-line descriptions (`.section-desc`; `ENTITY_KIND_HINTS` for entity columns): add to new sections. Kind pages (`/entitas/<jenis>/`) + name pages share container; kind list is card grid ("<name>" / "<N> sebutan · <M> buku"); name page has "Berkaitan dengan" and "Menurut dekade terbit" cards above full-width book grid. `pages/entitas/index.astro` top 20 per kind from `getEntityNames()`, "Semua N →"; `pages/entitas/[kind]/index.astro` 100/page `?page=N` (years chronological, rest mentions), unknown kind 404. Homepage links "Lihat semua entitas →" and column titles to kind pages; Telusuri links `/entitas/`. Telusuri/Rak/Lainnya `<details name="topnav-menu">` (one open, Escape/outside click closes), active page marked. `/entitas/` + kind pages indexable/in sitemap.
- **Related names and decades**: `entity-index.ts` exports `buildEntityRelated(entities, pages)`; `seed.ts` writes `src/data/entity-related.json` (`<category>/<slug>` -> up to 8 `[category, slug, name, sharedBooks]`, sharedBooks >=2, sorted sharedBooks desc/category/name). Keeps only edges touching top 200 names per category (by books, mentions, name): top->non-top edges omitted, so top name lists only top neighbours while smaller name can list top neighbours. Name page shows "Berkaitan dengan" links and "Menurut dekade terbit" bars from ALL its books with reliable date (1800..2029). Not indexable/in sitemap beyond existing noindex.
- **Name pages (`/entitas/<jenis>/<slug>/`)**: `pages/entitas/[kind]/[slug].astro` renders one name from `entity-pages.json` (`<category>/<slug>` -> `{name, mentions, books: [[book id, mentions], ...]}`), most mentioned first, 48/page `?page=N`. `jenis` = `tokoh|organisasi|tempat|peristiwa|hukum|tahun` (`utils/entities.ts`); unknown 404. Homepage/book-page entity names link there (`entityPath()` in `src/data`, lower-case lookup matching seed merge). `noindex,follow`, NOT sitemap: 11,750 exist; crawl budget unassessed. File ~1.9 MB baked into image; reseed after each entity run. Seed rebuilds both files from `ENTITY_VERSION` or older store (missing keeps previous files). Files carry `version`/`built_at`.
- "Buku serupa" (book page, below article, `BookGrid`): `profile.similar` = up to 10 `[book id, score]` from `CorpusBuilder._similar_books()`: cosine similarity of tf-idf over each book's `BOOK_CANDIDATES` words (weight `(1 + ln count) x ln(books / books using word)`; words in > `SIMILAR_MAX_DOCUMENT_SHARE` dropped). Below `SIMILAR_MIN_SCORE` (0.10) not shown; at/above `SIMILAR_MAX_SCORE` (0.85) are copies/editions and skipped. < `SIMILAR_BOOKS_MIN_SHOWN` matches hides section. Compares TEXT; page resolves ids against `books.json`, removed book dropped. Inverted index in Rust extension.
- Author page word cloud (`pages/author/[id].astro` page 1, `components/AuthorCloud.astro`): rebuild writes `analysis/author_text.json` (`{version, built_at, authors: {id: {books, cloud: [[word, count, books_using]]}}}`); `seed.ts` `loadAnalysis()` writes `src/data/author-text.json` (always, `{}` if missing), read via `authorText(id)` in `src/data/index.ts`. `rebuild_corpus()` passes `(author id, name)` pairs. `author_text()` sums candidate words (top `BOOK_CANDIDATES`), ranks count x ln(books / books using word), top `AUTHOR_WORDS` (40). Rules: author needs >= `AUTHOR_MIN_BOOKS` (2) books; word in >= max(2, 25% books, `AUTHOR_WORD_MIN_SHARE`); own name dropped; < `AUTHOR_WORDS_MIN_SHOWN` (12) hides cloud; `AUTHOR_PLACEHOLDERS` get none. Pages 2+ no cloud. Co-authored book counts each author. Rule change -> rebuild + `./build-frontend.sh`.
- Corpus from full cached texts, one doc per book (EPUB over PDF). Word counts/document frequency exact; n-gram tables capped at `MAX_NGRAM_ENTRIES`, flag `approximate_ngrams` when singletons dropped.
- Word cloud (`cloud` in result, panel "Awan kata"): top `CLOUD_WORDS` words after dropping stopwords and words shorter than `CLOUD_MIN_LENGTH`. Stopwords = stopwords-iso (MIT) Indonesian + English + Dutch + old-spelling fragments, bundled `rust/taratsa_text/src/text_analysis_stopwords.json`. Malay excluded on purpose (content words "orang", "rakyat", "negara"). "Frekuensi kata" panel unfiltered. Change list -> bump `ANALYSIS_VERSION`.
- N-grams use same stopword list on EDGES only (`_ngrams()` in `cps/text_analysis.py`): counted only if first/last word non-stopwords and >= `CLOUD_MIN_LENGTH` letters. Stopwords inside trigram stay ("hak asasi manusia"). Filtering at counting time, so `MAX_NGRAM_ENTRIES` holds content phrases only.
- Nothing computes on request: `GET /api/analysis/corpus` (public, no per-book data) returns 200 with stored result or 202 `{"state":"pending"}`; `/data` shows a notice instead of panels.
- Rebuild triggers: end of full scheduled OCR scan (`tasks/ocr_scan.py`) and admin "Compute Text Analysis Now" (`POST /analysis/run`). On-demand reader OCR does not rebuild it, so `/data` can lag.
- PDFs without cached OCR text excluded (no GPU work queued); ~6,000 of ~7,100 books in that state.
### Backend architecture (Rust)
- `rust/backend` (axum + tokio + rusqlite) is the only backend; `@flask` in the host Caddyfile is historical. Routes,
  env vars, tests: `rust/backend/README.md`.
- **Builder:** the image is compiled with Forge (see "Forge (Rust build backend)"); `Dockerfile` touches all `rust`
  sources before building because `target/` is a BuildKit cache mount and copied sources can be older than cached
  artifacts (a stale binary shipped once: `/entities/run` 404). Verify a deploy by curling a route the change added,
  not by the image tag.
- **Writes:** Rust owns app.db init/writes (downloads, auth/session/recovery, book-manager delete/merge/archive,
  settings, webhook uploads); never alters Calibre schema/password hashes; settings re-read ≤1/s; WAL
  (`appdb_init::ensure_wal`).
- **Signed URLs:** `signing.rs` uses UTC last_modified, size and renderer generation (`-r1` for native exports); bump the generation for incompatible representation changes. Sitemap URLs are stable.
- **Metadata embedding:** `export.rs` reads a checked snapshot through the pinned `Taratsa/calibre` crate (`781ae774`, `rusqlite` 0.41.1 aligned), our `export/{epub,pdf}.rs` write the native copy, and signed files + OPDS share the versioned cache (`MAX_EXPORTS` 1, `EXPORT_CACHE_MB` 2048). EPUB validates ZIP CRC/mimetype/OPF but tolerates duplicate manifest hrefs and stale spine itemrefs (1404/1405), refusing encryption. PDF supports owner-password-only (empty user password) encryption by implicit lopdf decrypt + incremental re-encrypt (7921/7925/7958/40747); user-password PDFs refused; damaged xref rewritten + page-count-verified (646); stray content dictionary tolerated (40778). `malloc_trim(0)` after fresh exports; compose `mem_limit: 4g`. Busy export → 503; other failures and crawlers use stored bytes `private, no-store`. CLI `taratsa_backend export <library-dir> <id> <pdf|epub> <new-output-file> [books-dir]`.
- **Readers:** `/read/<id>/pdf` (pdf.js 6.5.438), Readium manifests/members, EPUB shell, `/api/read/<id>/ocr*` Rust;
  `read.html` compiled in (edit + rebuild). `locale_table.txt` (`tools/gen_locale_table.py`) maps `Accept-Language`;
  rerun on translation changes. Astro `BACKEND_URL=...:8084`.
- **Covers:** covers/thumbnails/placeholders Rust, shared cache; Google Drive + kepub-with-metadata -> 501.
- **Errors:** 404/500: `no-store, no-cache, must-revalidate` + `Cloudflare-CDN-Cache-Control: no-store`.
- **Checks:** `cargo fmt --check && cargo clippy --release --all-targets && cargo test --release` in `rust/backend`.
- **ALWAYS test the backend with Forge** (user rule, 2026-12-31): `scripts/fast-rust.sh test ...`, never plain
  `cargo test`. Run `scripts/fast-rust.sh setup` after a Forge or PDFium bump.
- **Fast dev loop**: while editing, do NOT use `--release` for tests that do not need it: run the one test target in the
  dev profile (`scripts/fast-rust.sh test --test gallery_seo`, `scripts/fast-rust.sh check`; `scripts/fast-rust.sh test`
  runs `forge test --fast` by default, each test in its own process; `--no-fast` uses the plain harness). Use
  `--release` and the full pre-deploy check only for pre-deploy and timing; `--release` runs, clippy and image checks
  stay on cargo. After a `frontend/` change run `bun test` (~7 s); run `bun run check` (`astro check`, ~51 s) ONLY when an
  `.astro` file or a shared type changed, and once before committing those. Photo scans, OCR and other host jobs share
  the 8 cores: stop them before timing a build.
- **Allocator arenas**: `MALLOC_ARENA_MAX=2` (`docker-compose.yml`) for glibc per-thread arenas; jemalloc not worth a
  dependency.
- **Read-only SQLite reused** (`settings::read_only_reader`): guest + OPDS book/element feeds reuse bounded (16 idle)
  conns keyed path+device/inode (atomic rename safe); returned only after successful use, autocommit, identity
  unchanged; discarded on error/panic/txn/`Feed::Search` (conn-local `lower()`). Access fresh per request; SQLite sees
  external commits incl. WAL. Other `open_read_only` (~54, incl. `load_access`) per call; move only with freshness test.
  Tests: `settings::reader_tests`.

### Scan metrics (`/metrics`)
- `scan_metrics.rs` sums `taratsa_ocr_*` / `taratsa_gallery_*` counters from `analysis/{ocr,gallery}_attempts.jsonl`
  (server and CLI scans alike; new lines only, reread after restart). `taratsa_task_progress{task}` covers queue tasks
  only, not the `ocr-scan` CLI. Alloy (`~/workspaces/openobserve/config.alloy`) scrapes it into OpenObserve.

### Admin UI
- Askama (`rust/backend/templates`) + `frontend/public/static/plain.css`; Flask UI/`cps/static` gone. htmx vendored,
  signed-in only; CSRF once `<body hx-headers='{"X-CSRFToken": ...}'>`.
- Full page + fragment share one partial (no-script first paint), same login/role gate; `/duplicates/resolving` ->
  `HX-Refresh: true` when gone; `/tasks/rows` 5 s poll; cancel admin-only + `hx-confirm`.
- `/admin`, `/admin/`: admin -> `/admin/view`, anon -> `/login`, other signed-in -> role-limited (Manage
  Books/Duplicates need edit; Tasks/Profile all); admin-only 403.
- Admin pages `private, no-store` + `Cloudflare-CDN-Cache-Control: no-store`; old host `old-pustaka.taratsa.id` 307s
  admin/login to main.
- **Book manager** (`/admin/books`, "Manage Books", edit/admin): search (`hx-trigger="input changed delay:300ms"`,
  `hx-sync` replaces in-flight) swaps `GET /admin/books/rows?q=&page=` into `#booklist`; cell ->
  `/admin/books/<id>/<field>/edit`, POST saves/returns cell. Fields: title, authors, tags (Categories), series,
  publishers, languages; saves via `edit_book_param()` (folder renames, sort, `last_modified`) + `record_list_edit()`
  (audit + rebuild). Failure re-renders + DB rollback; hostile cell escaped. Newest first (`timestamp`), 60/page
  (`config_books_per_page`); unfiltered total, search "more results follow"; visible only (`common_filters`), else 404.
- **Bulk** (`POST /admin/books/bulk/preview`, `/bulk/run`): row checkboxes (select-all, counter); archive/unarchive
  immediate; Set/Merge/Delete -> confirm panel with validated ids; `/bulk/run` REFUSES set/merge/delete without
  `confirm=yes`. Merge/delete need `role_delete_books`; merge ≥2 + keep choice; max `BULK_MAX_BOOKS` 200; unseen ids
  skipped/counted; ticks via `hx-include` not wrapping form (cell editors are forms); run `HX-Trigger: books-changed`,
  reload same page/query; `/table` + `/ajax/*selected*` retired 2026-11-30. Edit w/o delete: no Merge/Delete, confirm ->
  "You are missing permissions to delete books"; no edit -> 403 manager/rows/cell/save/bulk; non-admin cancel -> 403,
  sees `/tasks`, `/tasks/rows`.
- **Agent API keys + metadata proposals** (`rust/backend/src/agent_keys.rs`, `agent_admin.rs`, `agent_changes.rs`,
  `admin_api.rs`): superadmin creates named bearer keys at `/admin/agent-access` (Astro page; `GET /api/admin/agent-access`
  session JSON + CSRF `POST /admin/agent-access/create`, `/admin/agent-access/<id>/revoke`); only SHA-256 hashes are
  stored in `app.db` `agent_api_key` (created by `authdb::ensure_schema`), token shown once via 120 s HttpOnly
  `pustaka_agent_key` cookie the page clears, max 50 active, `last_used_at` refreshed at most once a minute, audit
  `agent_api_key`. `ADMIN_API_TOKEN` (32+ chars) remains an ops fallback. `/api/admin/v1` + `/api/admin/v1/*` is now
  routed publicly to Rust (`@rust_admin_api` in host Caddy; 404 while no key and no env token; failed credentials
  60/min per `Cf-Connecting-Ip`/socket IP, proposals 1,200/h). The bearer token can `GET /api/admin/v1/books[?q=]`,
  `/books/<id>` (title, authors, tags, series/index, publisher, languages codes, pubdate, rating, comments, formats,
  identifiers) and `POST /books/<id>/changes` `{"changes":{field:value},"note":...}` -> PENDING `agent_change` row
  (`app.db`); `GET /api/admin/v1/changes[/<id>]` follows it. NO delete endpoint; proposals cannot clear metadata (empty
  string/list, rating 0, pubdate `0101-01-01` refused). Only a signed-in `ROLE_ADMIN` at `/admin/agent-changes` (Astro
  page; `@astro_dashboard` includes it; JSON `GET /api/admin/agent-changes` + CSRF
  `/admin/agent-changes/<id>/approve|reject`, bulk `POST /admin/agent-changes/apply` with `scope=selected` + ticked
  `ids` or `scope=all`, redirecting `?done=applied&count=N[&skipped=M]`) can apply/reject; approval uses
  `bookedit::save_full` (one tx, folder move, duplicates pending) + audit `agent_change`; agent token/non-admin gets
  401/403, 409 `?error=conflict`, failure `?error=failed` + status/error. Tests `tests/agent_changes.rs`,
  `tests/agent_keys.rs`.

### Authentication (login, 2FA, Turnstile)
- Rust owns `/login`, `/login/2fa`, 2FA pages (`login.rs`, `twofa.rs`, `auth_page.rs`); password alone cannot mint
  session. LDAP/OAuth (`config_login_type != 0`) 501 `no-store`; `forgot=forgot` 404; `/me` with LDAP/OAuth,
  reverse-proxy or Kobo sync 501.
- **2FA**: `user.twofa_secret` base32 Fernet-sealed (app `.key`, compatible `cryptography.fernet`); `user.twofa_recovery`
  JSON SHA-256 digests of 10 codes; `user.twofa_last_step` last accepted 30 s step (RFC 6238 §5.2 no replay);
  `user.twofa_enabled_at`. `authdb::ensure_schema()` adds columns (`ALTER TABLE user ADD COLUMN`, idempotent); Flask ORM
  ignores. `totp-rs`: SHA-1, 6 digits, 30 s, skew 1.
- **Login**: `GET /login` form + anon cookie `csrf_token` (`URLSafeTimedSerializer`, salt `cookie-session`); `POST /login`
  checks `flask_wtf` CSRF (`wtf-csrf-token`, django-concat, 3600 s), Turnstile, werkzeug scrypt (`password.rs`; pbkdf2
  too) on blocking worker. Success writes `user_session` revocation row, sets `session` (retains `csrf_token`), "Remember
  me" -> `remember_token` (`URLSafeSerializer`, salt `remember`, no timestamp). `_id` =
  `cps.cw_login._create_identifier` = `sha512(f"{X-Forwarded-For-first}|{User-Agent}")`; forward header unchanged.
- **Second step**: signed `pustaka_2fa` cookie (5 min, uid/remember/next, HMAC-SHA256) + `/login/2fa`; valid TOTP or
  unused recovery code mints session; page offers both (`/login/2fa?recovery=1`, "Gunakan kode pemulihan", text field).
  Backup code normalized (case/dashes/spaces), once. Limits (`ratelimit.rs`, in-process): 3/min + 40/day username,
  10/min IP, 5/min second factor.
- **Enrolment** `/me/2fa` (`/start`, `/confirm`, `/disable`): QR (`qrcodegen-image`) + manual secret; secret saved only
  after code proves app; 10 recovery codes shown once; disable needs TOTP or unused recovery; enable/disable audit.
  Profile `plain_user_edit.html` links `<a href="/me/2fa">`.
- **Lost app + codes**: no web path. Host: `docker compose exec calibre-web-backend
  /usr/local/bin/taratsa_backend reset-2fa <username>` (case-insensitive; clears secret/codes/replay; audit `2fa_reset`;
  password login, re-enrol `/me/2fa`). Image built after 2026-11-30 only.
- **Turnstile** (`turnstile.rs`): login form only; `TURNSTILE_SITE_KEY`/`TURNSTILE_SECRET_KEY` both required; login CSP
  adds `https://challenges.cloudflare.com` (`security::AUTH_PAGE`).
- **Basic auth**: OPDS optional Basic (`check_basic`) + failed-attempt limits; 2FA + correct password 403; bad creds 401
  Basic; unknown `/opds/...` 404 (`opds_guard.rs`).
- **Coverage**: `tests/auth.rs` (CSRF, cookie/`user_session`, 2FA, replay/limits, enrolment, OPDS guard); Flask parity
  verified cookie/`_id`/`csrf_token`/revocation; `RUST_LOG` default `info`.

### Security hardening (2026-12-05, audit fixes)
- **Readium sanitizer**: `sanitize_markup` stops copying self-closing tags unchanged; scanner treats `/` before
  attribute as separator, so `<img .../>`, `<svg onload=.../>`, `<img src=x /onerror=...>` lose handlers.
  `/show/readium/<id>/<member>` carries `x-internal-readium-member`; `security.rs` swaps CSP `script-src 'none';
  object-src 'none'; frame-src 'none'; base-uri 'none'; form-action 'none'`. Tests in `readium.rs` (clean bytes identical).
- **ZIP/XML limits**: `read_member` 32 MiB metadata / 64 MiB Readium; `parse_xml` 16 MiB, depth 256, 500k nodes;
  `ocr_epub::read_capped` container 1 MiB / OPF 8 MiB / spine 32 MiB / 64 MiB total; `parse_document` rejects >32 MiB,
  depth >256, >1M nodes.
- **Uploads**: `POST /upload` checks first 4096 bytes vs extension (`upload_admin::content_matches`), target via
  `library::book_visible` with caller's language/tag filters (404 else).
- **Signed files**: `/files/*` HMAC-verified but refused when anonymous browsing off, 404 guest-hidden books; purge CDN
  on restriction changes (old URLs valid until purged).
- **OPDS Basic**: `check_basic` limits (3/min + 40/day user, 10/min IP), dummy hash unknown users, 256-byte password cap,
  scrypt semaphore 8; success clears counters. OPDS feeds/downloads honour `config_anonbrowse` (401).
- **Sessions/2FA**: credential cookies (`session`, `remember_token`, 2FA pending/enrolment, clears) `Secure`. Password
  change needs `current_password`; 2FA enrolment refused while secret active; password/2FA enable/disable call
  `authdb::delete_sessions`. Cookie without `_random` anonymous; expired `user_session` pruned next login.
- **First boot**: admin password `TARATSA_ADMIN_PASSWORD` if set, else random printed once at `warn`; `admin123` gone
  (`tests/appdb_init.rs`).
- **Log paths**: `logs_admin::is_secret_like` refuses/ignores `.db`, `.sqlite*`, `.key`, `.pem`, `.p12/.pfx`, `.env`,
  `.toml`, `.json`, dotfiles for `config_logfile`, `/admin/logfile`, `/admin/logdownload/*`, `/admin/debug`.
- **Rate limits**: evict oldest key; login day window 24 h; success clears name/day/IP; 2FA key + IP; `blocked` pre-check
  before Turnstile; Turnstile 503 if one env var set.
- **Metrics**: `method` normalized GET/HEAD/POST/PUT/PATCH/DELETE/OPTIONS/other; `/metrics` public.
- **Frontend XSS**: catalog metadata not `set:html`; titles/authors/publishers/tags/identifiers/shelf names decoded once
  (`decodeHTML`), escaped or `escapeHtml`. JSON-LD via `utils/jsonld.ts` (`<`, `>`, `&`, U+2028/9) on
  book/author/video/clipping. `middleware.ts` adds HSTS (`includeSubDomains`), XCTO, XFO,
  `Referrer-Policy: strict-origin-when-cross-origin`, Permissions-Policy, COOP `same-origin`, framing/base/object CSP;
  Rust adds Referrer-Policy/COOP/HSTS + CSP `frame-ancestors 'self'; base-uri 'self'; form-action 'self'`; logout
  `Clear-Site-Data: "cache", "cookies", "storage"`.
- **Dependencies**: `ammonia` 4.2.6, `zip` 9.9.0, `quick-xml` 0.42; XML rejects invalid UTF-8 and >128 namespace
  bindings (EPUB parity unchecked). Runtime is Debian Trixie with Ghostscript, Poppler and sqlite3 only:
  no Calibre, Kepubify or UnRar program. `metadata.db` schema/library layout stay Calibre's; the unused `app.db` path
  columns (`config_binariesdir`, `config_calibre`, `config_kepubifypath`, ...) stay too.
  CSP not enforced on Astro scripts (inline `is:inline` theme/progress + umami/Formbricks/Cloudflare); needs Astro
  `security.csp` + hashes + browser pass; Trusted Types, SRI, passkeys absent.
- **Still open**: origin directly reachable -> Authenticated Origin Pulls + CF-IP allowlist; `/metrics` public; signed
  `/files` no expiry (visibility only); suffix log allowlist; catalog metadata stored raw (escape at render).

### Author rename and the Edit button (`/admin/authors`)
- **`/admin/authors`** (`rust/backend/src/authors_admin.rs`, core `authors.rs`): admin-only form -> preview (mode, book
  count, sample titles) -> confirmed run. Same session/CSRF as `/me/2fa`; non-admin 403, POST without `csrf_token` 400,
  `/run` refuses without `confirm=yes` + previewed `expected` count. `apply()` aborts 409 if count changed, ONE
  transaction after `VACUUM INTO` backup in `<app.db dir>/processed_books/author_renames/`, adds `audit_log`
  (`author_rename`, resource_type `author`).
- **Database-only: book folders are NOT renamed.** `library/` never written by this backend; `books.path` authoritative;
  1,006/24,465 folders already differ from first author. Flask editor moves folders; this does not; Calibre desktop moves
  on next save.
- Semantics follow `prepare_authors`: `,` stored as `|`, `&` refused; `authors.sort` = `get_sorted_author`
  (`sorted_author()`, 16 Flask vectors); free name renames, case-only keeps row, EXISTING name merges (books move, both
  keeps one link, emptied author deleted). Touched books get `last_modified` + `metadata_dirtied`.
- **`books.author_sort` per whole ` & ` component, not `str.replace`** like Flask: 12,496 stored strings contain another
  author's sort as substring (`"(Anonim), Pembantu Varia"` holds `Anonim`, `"SEPAHAM, Komnas HAM dan Tim"` holds `HAM,
  Komnas`); `replace` corrupts. No component -> rebuilt from link order.
- Writing connection must register `title_sort()` and `uuid4()` (`metadata.db` triggers): `open_library()`. Never mount a
  copy over `/lib` in `docker run` (breaks loader). Public site follows via `rebuildd` (watches `metadata.db` + WAL).
- **Edit button**: page edge-cached. Login sets marker cookie `pustaka_staff=1` (31 days, admin/edit);
  `pages/book/[id]/index.astro` hidden `#staff-edit` + inline script: ONLY if marker exists, `GET /api/whoami`
  (`whoami.rs`, `private, no-store`, verified session: `{"edit":bool,"admin":bool,"upload":bool}`) reveals
  `/admin/book/<id>`. Forged marker shows nothing; anonymous makes no request; target route Flask `edit_required`.
- **OCR POST bug (found 2026-11-28)**: `ocr_status.rs` GET-only, so `POST /api/read/<id>/ocr/<fmt>` got axum 405 ("Gagal
  menghubungi server"); Caddy only fails over on connection errors. All non-GET methods on those paths now Rust (405, or
  501 anonymous POST), tested in `tests/files.rs`. A Rust route matching a path MUST handle every method a client can
  send there.
- **Caddy**: `/admin/authors`, `/admin/authors/*`, `/api/whoami` Rust (`@rust_auth`); anon `/api/whoami` 200
  `{"edit":false,"admin":false}`, `/admin/authors` 303 login.
- **Dashboard actions (fixed 2026-11-28)**: Flask POSTs (`/ocr/scan`, `/analysis/run`, `/sentiment/run`,
  `/sentiment/book/<id>`, `/fulltext/run`, `/metadata_backup`, `/shutdown`, `/reconnect`, `/get_update_status`,
  `/get_updater_status`, `/import_ldap_users`, `/upload`) not in `@flask`, fell to Astro (301 -> 404). Use Flask's
  in-memory worker, so Rust can't serve: now in `@flask` + `@adminpages` (`private, no-store`) (backup
  `Caddyfile.pre-admin-actions.2026-11-28`, patch `Caddyfile.admin-actions-to-flask.patch`). New Flask route outside
  listed prefixes: add path to `@flask`.

### Book editor suggestions (`/admin/book/<id>`, Rust, 2026-11-28)
- Typing/clicking Author/Tags/Series/Publisher/Language offers existing values, most used first, with counts
  (`cps/static/js/edit-suggest.js` via `plain_book_edit.html`; WAI-ARIA combobox: arrows/Enter/Escape; works without
  script). Stale pick ignored; no trailing separator.
- **`GET /api/suggest?field=authors|tags|series|publishers|languages&q=`** (`rust/backend/src/suggest.rs`), editors only
  (401 anon, 403 e.g. upload-only, `private, no-store`); Flask `/get_*_json` untouched. Rank: prefix, word-start,
  substring; ties use then name; max 20; empty = most used.
- Names are what editor SAVES: authors show `|` as `,` (stored `Doe| John`), joined ` & `; tags/languages by `,`.
  **Languages saved by NAME in account locale** (`isoLanguages.get_language_code_from_name`), all locale languages ranked
  by usage (Indonesian 12,866, English 376, Dutch 247). Table `src/language_names.tsv` (`locale<TAB>code<TAB>name`,
  source since Python generator removed 2026-12-02).
- Tags follow allowed/denied (`helper.tags_filters`). Caddy: `/api/suggest` in `@rust_auth`.

### Book manager (`/admin/books`)
- `books_admin.rs` (pages/listing/search/cell edit), `books_bulk.rs` (bulk set/archive), writes `bookedit.rs`, folder moves
  `bookedit::relocate`; Flask `manage_books*`/`plain_books_*` fallback.
- **Save one field** (`bookedit::save_field`, port of `edit_book_param` for six fields): ONE transaction; folder/file
  moves UNDONE on later failure (Flask rolls DB back, leaves moved folder).
- **Folders ARE moved** (decided 2026-11-28): `<author (96, get_valid_filename)>/<title (96)> (<id>)`, files
  `<title (42)> - <author (42)>.<ext>` (Flask `update_dir_structure_file`); emptied author folder removed; library
  chowned `abc` (PUID) by entrypoint, which Rust runs as. Format whose FILE gone no longer stops move: present files
  move, missing row keeps name (logged).
- `title_sort` on writing connection is REAL (`bookedit::title_regex` reads `config_title_regex`), not identity (33 Flask
  vectors in `tests/data/title_sort.json`).
- `get_valid_filename(.., chars=96/42)` is `filename::library_name`, 48 Flask vectors (`tests/data/valid_filename.json`):
  `* + : \ " / < > ?` -> `_`, `|` -> `,`, control -> space, 96/42 BYTE truncation.
- **Search** Flask's `search_query`: title/tags/series/publishers/authors `ilike '%term%'`; author split commas/spaces,
  all parts required; `lower()` = Flask accent-folding `db.lcase` (unidecode), "cafe" -> "Café". Visibility
  `common_filters(allow_show_archived=True)`. Any custom/restricted column -> 501 `no-store` (production `custom_columns`
  empty).
- **Bulk**: archive/unarchive, set, delete, merge Rust (`confirm=yes` + permissions); read/unread retired (posted -> 400),
  only wrote per-account/Kobo state. Delete preview Rust. Merge copies only missing formats, commits target `data`,
  deletes sources via shared Rust cleanup; failed copy leaves source, removes only its new files. Audit covers
  save/archive/delete/merge.
- **Multi-book delete Rust (Flask slow: 91 s for one selection; Rust 8 books 0.21 s)**: `books_delete.rs` removes folder
  (refuses subfolders), catalogue row (cascades), `metadata_dirtied`, app.db rows (shelves, read state, bookmarks,
  archive, Kobo sync/reading state, downloads, thumbnail ROWS, duplicate key), sets `scan_pending`, deletes Luxir chunks
  (best effort), audits each; thumbnail cache files left for nightly task.
- **Caddy**: `@rust_manager` `/admin/books`, `/admin/books/*` Rust first, Flask failover; image `calibre-web:webhook`
  (backup `Caddyfile.pre-rust-webhook.2026-11-28`, `Caddyfile.pre-webhook-main.2026-11-28`; rollback
  `calibre-web:pre-webhook`).

### Upload bot API (`/api/webhook/*`)
- **`GET|POST /api/webhook/check` Rust** (`webhook_check.rs`); Flask-only & **BROKEN for `author=`** (`cps/api.py`
  `query.join(db.Authors)` on m2m raised `InvalidRequestError` 500). Rust joins `books_authors_link`, matches `name` OR
  `sort`. Parity: authors/series/publishers/languages in Flask id order, formats sorted, `authors` stored `|` kept, exact
  title after `normalize_title` (`Solo <b>` NOT exact), no searchable word -> `partial` + no filter, `is_duplicate` from
  `duplicate_book_key` + last-scan fingerprint.
- **`POST /api/webhook/upload` Rust** (`webhook_upload.rs`, readers `meta.rs`): PDF/EPUB only; multipart route-local
  180 MiB cap (Caddy 500 MB; axum default rejected above few MiB). Readers `zip`+`readium` XML tree (OPF), `lopdf`+XMP
  (PDF); `ebook-meta` absent. vs Flask `uploader.process` (20 files): title/author/series/series_id/languages/pubdate/
  description 20/20; tags/publisher 19/20 (whitespace-only differs).
- Upload parity: `books` row (title, sort, author_sort, path, pubdate `.000000`, series_index, has_cover), authors,
  `bookid`, `data`, comments, `cover.jpg`/`cover.webp` byte sizes, folder tree identical. Covers: no cover -> generic
  `has_cover` 0; guide-only (`cover-image` manifest / `meta name="cover"` / guide -> page -> `<img src>`, like
  `epub.parse_epub_cover`); PDF first page via Poppler (`has_cover` 1).
- Upload ONE transaction: book, links, data, comments, identifiers, folder, file, covers; failure removes writes.
  Cross-device rename falls back copy+delete (`shutil.move`). Duplicate index only `scan_pending=1` (debounced scan
  Flask's until worker ported). Comment stored as Flask (nh3 at write); Rust EPUB/PDF description plain text
  (`description.rs`: tags stripped, entities decoded, paragraphs kept); book page sanitises render.
- **Descriptions are Calibre `comments`, may hold HTML** (`comments_to_html()`); editor, book page
  (`descriptionToPlain()`), OPDS (Atom+2.0) show text only. Stored HTML never bulk-rewritten: save with same plain text
  leaves row; edited stored plain text.
- **Both endpoints Rust since 2026-11-28** (image `calibre-web:webhook`), main host `@webhook` -> `:8084 :8083`; old
  host catch-all -> Flask. Main host block added 2026-11-28 (backup
  `/home/devuser/backups/Caddyfile.pre-webhook-main.2026-11-28`): formerly Astro 404. Anon GET/POST -> 401 JSON
  `{"error":"Authentication required"}`, `cf-cache-status: DYNAMIC`. **Production image still Flask for these paths;
  point block at `:8084` when Rust image ships.** Cookies host-independent (same `Cookie:` works; `_id` sha512(IP|UA));
  old-host jar needs login and Turnstile `/login` refuses bots -> Basic auth on Rust routes.
- Auth: session cookie (`session::identify`), else 401 `{"error":"Authentication required"}`; `check` any account, `upload`
  `ROLE_UPLOAD` (bit 1<<2; `hermes` has it); `private, no-store`; no CSRF.

### Upload button (`POST /upload/books`)
- Header "Upload" control (admin/editor pages, Flask + Rust manager) per-file progress bars, multi-file;
  `cps/static/js/upload.js` (one copy; labels/CSRF from `data-*` on `#plain-upload-panel`) sends ONE request per file
  (bars independent, refused file doesn't stop others); endpoint also takes several.
- `upload_admin.rs` answers `POST /upload/books`: sign-in, `ROLE_UPLOAD`, CSRF (`X-CSRFToken` or `csrf_token`), files
  streamed to temp (300 MB PDF not in memory), one book/file via shared `book_create.rs` (core from webhook upload).
  Answer `{location, results: [{name, ok, book_id, title, author, url} | {name, ok:false, error}]}`; single success ->
  book editor (or public book page without edit role), else panel open.
- On purpose: `config_check_extensions` magic-byte table not libmagic (`validate_mime_type`; `html`/`txt` heuristics); no
  metadata reader (all but PDF/EPUB/KEPUB) keeps file name as title; nothing queued (`TaskUpload` only listed on `/tasks`).
- `POST /upload` (`format_upload.rs`) is "Upload Format" (`btn-upload-format`): PDF/EPUB only (other 415, Google Drive
  501); old new-book `btn-upload` retired 410: `/upload/books` is the one way to create a book. `/upload/books` in
  production Caddy `@rust_auth` (2026-11-30).
- Tests: `tests/webhook_upload.rs` (7: several files ordered with one result each, refused between good ones, one
  audit/book, anonymous 401, upload-role 403, bad CSRF 400 stores nothing, single-file redirect, manager control + row
  fragment not); suite green.
### Legacy routes and retirement boundary (audit, 2026-12-01)
- `/book/<id>`, `/author/<id>` redirects Rust (`legacy.rs`), parity-tested; no Flask fallback. Ignore cookies/`Authorization`; unknown IDs/shapes → Rust 404; percent-encoded decoded first; reverse-proxy login 501; anon off + no session → `/login?next=` (`legacy::gate`); other methods 405; `old-pustaka.taratsa.id` same redirects.
- `/stats` (`stats.rs`): auth read-only `metadata.db` counts, private/no-store, no Python/OS version; `/data/` richer.
- `/basic` (`legacy_basic.rs`): anon valid `?query=` → `/search/?q=`; `/basic_book/<id>` via canonical slug map (unknown → `/search/`, non-numeric 404, bad `page` ignored, cookies/credentials ignored, other methods 405); no Flask; `config_theme=1`.
- Shelves (`shelf_admin.rs`): visibility, create/edit/delete, order, add/remove, public view with language/tag filters. Admin-only does NOT bypass edit role/ownership; anon reads public shelves when anon browsing on; duplicate add rejected; remove distinguishes already-removed; book existence in `metadata.db`; writes app.db tx + `touch_external` + audit rows. Old bulk add/remove 405; `/shelf/*` Rust.
- **Public-only product boundary (2026-12-01):** anon browsing is the visitor experience; no public accounts/profiles/bookmarks/read-archive state/legacy reader AJAX; keep admin accounts + Rust admin/auth. `config_anonbrowse` on, public registration off; `/ajax/bookmark/*`, `/ajax/toggleread/*`, `/ajax/togglearchived/*`, `/ajax/view` not required; anon Rust EPUB shell `useBookmarks=false`.
- **Legacy/account-only route retirement (2026-12-01):** `retired_legacy.rs` answers any method on `/send/*`, `/downloadlist`, `/table`, retired book/user/bookmark/read/archive/view AJAX, typeahead JSON, `/metadata/*`, `/opds/readbooks`, `/opds/unreadbooks`, `/feed.xml`, `/osd.xml`, `/index.xml`, `/opensearch.xml`, dead `/ajax/emailstat`, `/ajax/getcomic/*` (base/trailing-slash/catch-all) with `404 Not found` + `Cache-Control: no-store`; guest 0 never stands in for read state. Other `/opds/*` (`/opds`, `/opds/osd`, `/opds/shelfindex`) unchanged; does not claim `/sitemap.xml`, `/robots.txt`, `/ajax/updateThumbnails`, `/ajax/verify_token`, or public download/files/read paths.
- Unported, explicit no-store errors: Kobo (`config_kobo_sync=0`), OAuth, LDAP (`config_login_type=0`), Google Drive (`config_use_google_drive=0`); `/register` (`config_public_reg=0`), `/remote/login`, `/verify/<token>`, `/ajax/verify_token` (`config_remote_login=0`), `/kobo/*`.
- **Rust-only runtime (2026-12-02):** OCR, corpus, sentence tone, FTS5, Prometheus `calibre_*`, metadata backup marking, app.db init, covers/placeholders, reader shells, files/downloads, Readium, static files, OPDS, admin/auth/profile, legacy URLs, upload/editor are Rust; inactive branches no-store 404/410/501/503; no Flask fallthrough. OPDS public even with `config_anonbrowse` off; optional Basic creds identify a user; valid 2FA creds → 403.
- `Dockerfile`: Rust builder + Debian runtime, Python only model-export stage; no `cps/`/`cps.py`/venv/Flask at runtime. `docker/entrypoint.sh` runs `taratsa_backend init-db` then Rust; Caddyfile routes supported paths to Rust, inactive 404/410/501.
- **Full book editor (2026-12-03, Rust):** `GET`/`POST /admin/book/<id>` (`legacy_editor.rs`, `bookedit::save_full`) saves title, authors, categories, series/index, pubdate, publisher, languages, rating (0.5-5), description, identifiers in ONE tx + ONE folder move; absent fields untouched; invalid input (unknown language, `-1`/`1e3` series index, non-`YYYY-MM-DD` date, rating outside 0.5-5) refuses save before first write; unchanged authors never move folder. Description `clean_string`; identifiers one per type, case-insensitive, last wins, `data:` cut at first comma. Cover upload (`btn-upload-cover`, upload role) Rust image decoding from bytes → `cover.jpg`, `has_cover`, drops cover thumb rows + `cache/thumbnails/cover_<id>_r*`; `detail_view` → `/book/<id>/`, else inline re-render (no flash). Anon → login, lacking edit/admin role 403, POST CSRF (field or `X-CSRFToken`). `POST /admin/book/<id>/delete` (whole book, `books_delete`), `/admin/book/<id>/delete/<format>` (never last) need delete role + CSRF. Under `/admin/book/` reaches Rust via existing `@flask` Caddy matcher (`/admin/*`). **Refused, never to Flask:** `POST /admin/book/convert/<id>` → 501, `cover_url` → 501 (needs SSRF-safe fetcher), metadata-search omitted (`/metadata/*` retired), custom columns/Google Drive → manager 501. `POST /upload` unchanged. "Full editor" link here; `/admin/books?q=<numeric id>` exact id.
- **PDF compress button in editor** (2026-12-14): admin only (`require_admin`) sees "Kompres dan ganti PDF" when book has PDF `data` row; posts `book=<id>`, CSRF, `replace=1` to `/admin/pdf-audit/book/compress` (queues `PdfCompress`, redirects audit page) after confirm. **Editor replacement permanent (original deleted; see "PDF replace DELETES the original").** Temp file replaces PDF by atomic rename; temp hard link rollback on metadata tx failure, removed after commit. Job updates format size, mtime, metadata_dirtied, duplicate scan pending, statistics + `pdf_compress` audit; earlier saved copies not pruned; OCR cache/full-text still old raster. Tests `legacy_editor::tests`, `pdf_audit::tests::replacing_swaps_…`.
- **Minimum gain/lossy** (2026-12-15): replace refuses gain < 1 MiB and 5% (`worth_replacing`; fails "gain too small", original untouched, temp removed). `lossy=1` sets Ghostscript colour/grey resolution via `lossy_ppi()` so longest colour/grey image lands ~3000 px (`LOSSY_MAX_EDGE_PX`); none above cap fails job. `-dColorImageResolution` takes INTEGERS: `gs_command` rounds ppi up. Pixel-difference metric only: legibility/OCR NOT checked.
- **Maintenance actions:** `/ocr/scan`, `/analysis/run`, `/sentiment/run`, `/sentiment/book/<id>`, `/entities/run`, `/entities/book/<id>`, `/metadata_backup` Rust admin/CSRF queue handlers; `/reconnect` one explicit `501`.
- **Public OCR retirement (2026-12-01):** anon POST `/api/read/<id>/ocr[/<fmt>]` + status variants → Rust `501` JSON `no-store`; cached anon GET/status/document remain. Admin OCR scan `/ocr/scan`.

### Torrents (`/admin/torrent`, `taratsa_backend torrent <build|relink>`, 2026-12-18)
- Batch = one torrent: `metadata.db` (`VACUUM INTO` snapshot; live WAL) + `batches.json` first, then book files. `rust/backend/src/torrent.rs` (bencode, SHA-1 pieces, staging, relink), `torrent_admin.rs` (page, queue job, `.torrent` download, admin+CSRF), `seeder.rs` (state via Transmission RPC). Dashboard: newest torrent, seeder state, peers, upload.
- v1 multi-file, 16 MiB pieces. Paths `<book id>/<file name>`, never library paths. `data/torrents/stage/<name>/<id>/<file>` hard link if possible (survives rename/atomic PDF replace), else symlink; container `/config` vs `/calibre-library` → symlinks to `TORRENT_LINK_ROOT` (`/library`, seeder `:ro`). After metadata edits `taratsa_backend torrent relink` (or button): re-points renamed symlinks, counts size-mismatched files (need new build). Symlink does NOT survive PDF replace.
- `docker-compose.yml`: `tracker` (opentracker, `docker/tracker`, closed: only hashes in `data/torrents/tracker-whitelist.txt`, rewritten each build; SIGHUP reload; in-memory peers, restart empties until seeder re-announces) + `seeder` (Transmission; `data/torrents/watch` drop folder renames `.added`; backend copies `.torrent` there each build). Ports 6969 tcp/udp, 51413 tcp/udp; `TORRENT_TRACKERS` in `.env` else no tracker/DHT only; `TORRENT_DIR` default `<app.db dir>/torrents`.
- **Seeder MUST use host network** (`network_mode: host`): bridge NAT stores gateway `172.20.0.1:51413` (unreachable); host lists `159.195.29.170:51413`. Consequences: host firewall (`ufw`, `docker/seeder`) drops container-to-host, so backend can't call Transmission RPC; RPC bound `127.0.0.1` (`docker/seeder/10-rpc-bind.sh`), `docker/seeder/state.sh` (s6) writes `torrent-get` reply to `data/torrents/seeder/state.json` every 10 s, read by `seeder.rs` (`TRANSMISSION_STATE`; >120 s unreachable). UDP/DHT/uTP NOT probed; remote download unverified.
- **Public page/older torrents**: `/torrent/` (Astro `pages/torrent.astro`, SSR, sitemap/footer/`llms.txt`) shows NEWEST magnet/size/file count/date/peers; `/torrent/latest.torrent` proxies metainfo. Rust `GET /api/torrent` (JSON, no paths), `GET /api/torrent/latest.torrent` (`torrent_public.rs`: anon, 404 if `config_anonbrowse` off, `public, max-age=60`). Link page never magnet (each build new infohash). None → `noindex`; backend down → 503 `no-store`. `parseTorrent` (`utils/torrent.ts`) requires matching `magnet:?xt=urn:btih:<hash>`.
- **Append-only batches, stable mutable magnet, RSS (2026-12-22)**: build = BATCH. First carries all book files; later only files no earlier batch holds, keyed `(book id, FORMAT, size)` from kept `<name>.files.tsv` of every batch (replaced file of other size is new; missing `.files.tsv` stops build with error; nothing new fails "nothing new", no staging tree left). Each batch fresh `metadata.db` + `batches.json` (prior batches). (Deployed 2026-12-22.) Batches NEVER retired (`prune`, `expired`, `TORRENT_KEEP` gone): union of all; second build/day `pustaka-<date>-2`. All batches in index, tracker whitelist, `watch/`, seeder; relink all trees. `pustaka-20261218` (no `batches.json`) = batch 1.
- **Mutable magnet (BEP 46)**: service `mutable` (`docker/mutable`, Bun + `bittorrent-dht` 11.0.12, `pustaka-mutable:local`) reads `data/torrents/index.json`; on newest batch change publishes signed DHT item `{ih: <20-byte infohash>}` at `seq = max(unix seconds, last + 1)`, re-putting same seq/value hourly (BEP 44 expires ~2 h). Key `data/torrents/mutable/mutable.key` (32-byte ed25519 seed, hex, 0600): BACK IT UP; losing it = new magnet. Backend reads `mutable/feed.json` (`public_key, infohash, seq, published_at, stored_on`) via `torrent::mutable_feed`; `/api/torrent` adds `batches` (all, newest first) + `mutable` (`fresh` false 3 h after last put). Magnet `magnet:?xs=urn:btpk:<key>&dn=pustaka-taratsa&tr=...` (no `xt`); WebTorrent/spill resolve, qBittorrent/Transmission do NOT — page offers RSS. NOT verified: real client end-to-end, compose healthcheck, live run.
- **Whole-collection torrent (2026-12-22)**: the mutable magnet must reach ALL files, so it no longer names a batch.
  Every build (`torrent build`, the admin button) also builds `pustaka-lengkap-<date>` with every file
  (`torrent::build_full`, listed in `data/torrents/full.json`, never counted as a batch, so later batches are unaffected);
  `torrent full` builds only that. The sidecar reads `full.json`, `/api/torrent` carries `full`, and
  `/api/torrent/full.torrent` + Astro `/torrent/full.torrent` serve the newest. Each one is a full hash of the library
  and stays seeded (all data is symlinked, so it costs no disk); nothing retires old ones yet.
- **Public routes**: `/torrent/` (batches list, mutable magnet, RSS link), `/torrent/<name>.torrent` (any batch, name `^pustaka-\d{8}(-\d+)?$`; backend `GET /api/torrent/<name>.torrent` via index), `/torrent/latest.torrent`, `/torrent/rss.xml` (RSS 2.0, item/batch, guid=infohash, `.torrent` enclosure; `length` = batch payload size). Rollout: rebuild backend+Astro images, `docker compose up -d mutable`, then `taratsa_backend torrent build`. Library read-only; torrent carries stored bytes, not `calibredb export` copies (`/files`). Unit tests: piece hashing, infohash/piece SHA-1, relink after rename/replace, snapshot consistency, Transmission reply parsing; NOT run: whole library, admin browser pages, remote download.

### Security limits and proxy rules (2026-12-23)
- Anonymous input is bounded: catalogue search 12 terms (`search.ts` `MAX_SEARCH_TERMS`, per field box too), full-text
  and MCP queries 12 tokens INCLUDING exclusions, OPDS search 200 chars / 12 words / offset 10,000, MCP sessions 4,096
  (`initialize` 30/min per IP, MCP has its own `RateLimiter`), 4 concurrent gallery thumbnail conversions.
- OPDS Basic auth holds a per-IP and per-username lock across check, verify and record; do not move the `blocked()`
  check outside it (test `parallel_basic_auth_guesses_cannot_outrun_the_limit`).
- Production Caddy (backup `/home/devuser/backups/Caddyfile.pre-security.2026-12-23`): the pustaka hosts `abort` peers
  outside Cloudflare's ranges (needs global `order abort first`), overwrite `Cf-Connecting-Ip` for them and answer
  `/metrics` 404 (scrape `calibre-web-backend:8084` or `calibre-web-automated:8084` inside Docker). A new Cloudflare range must be added to the list.
  The onion site is HTTP from the Docker network and is not IP-filtered.
- The repo directory is mode 750: `data/.key` and `app.db` are 644 and owned by the app user, so keep it that way.

### Galeri (`/galeri/`, 2026-12-19)
- Photos of PDF pages + EPUB illustrations. `gallery_scan.rs`: `pdf_render` (PDFium, `libpdfium.so` pinned in Dockerfile `pdfium` stage, 1800 px long edge) → RF-DETR-Medium (`rust/rfdetr_photo`, threshold 0.45; older crops 0.65), `taratsa_text::onnx_environment()`, CPU (half cores ≤4); crops WebP (libwebp, `gallery::WEBP_QUALITY` 75; covers 80) in `gallery.db` beside `app.db`. Derived data: nothing in `library/`; deleting `gallery.db` costs rescan. Page-by-page commit (resumes first unscanned page; PDF size/mtime change restarts); failed book doesn't stop others; deleted book/format dropped (`gallery::forget`; job prunes gone PDFs).
- **In-flight window**: `Pool::window()` = `4 x engines + 2` must outlast slowest engine's page (commit is page-ordered). `gallery_scan::advance` claims with `UPDATE scans SET done = ?unit WHERE done = ?unit - 1` in the INSERT tx: two scanners on one page → one stores it, other stops that file (logged); tests `two_scans_cannot_store_the_same_page_twice`, `scans_running_on_different_threads_store_every_page_exactly_once`. Manual second `gallery-scan` halves speed.
- **Resource limits (2026-12-27)**: queue `GalleryScan` lowers its thread to Linux nice +10 (inherited by ONNX threads + `pdf_render`; restored on drop), default `PHOTO_THREADS` is `(cores/4).clamp(1,2)` (prod `.env` 2), and `malloc_trim(0)` runs after scan. Public gallery JSON routes cache 60 s in AppState (256 entries / 64 MiB, key `route|library|filter|values|query`); scans/edits appear after TTL.
- **One model per job** (2026-12-25): TurboOCR reads text, RF-DETR finds pictures; the photo scan does not call TurboOCR.
- **Shared inference**: `gallery_engines.rs` pools in-process model + remote `PHOTO_URL` servers (comma separated) on one queue (`PHOTO_LOCAL=1` adds local). Dead engine's page handed to another, probed back; stops only when all down. `gallery_stats.rs` logs `analysis/gallery_attempts.jsonl`, adds `gallery` to `corpus.json`.
- **Queue task so `/tasks` shows it**: `docker exec ... gallery-scan` is invisible and killed on restart without history. Loopback `POST http://127.0.0.1:8084/internal/gallery/scan` (`gallery::internal_scan_handler`; 403 other addresses, 404 outside Caddy) queues "Photo Gallery Scan", returns `{"task_id"}`, refuses if queued/running. Restart marks "Interrupted by backend restart"; resumes first unscanned page when queued.
- Run: dashboard "Scan PDFs for photographs (Galeri)" (`POST /admin/gallery/scan`, job "Photo Gallery Scan") or `taratsa_backend gallery-scan [book id] [page limit]`. Model `rfdetr-medium.onnx` (134 MB, SHA-256 pinned in Dockerfile `models` stage) in `assets/sentiment_model/`; `PHOTO_MODEL_PATH` overrides. ~2.5 s/page CPU (~12,600 PDFs = weeks): slice scans. Quality/GPU/full library unverified.
- Public routes (`gallery.rs`, like `/files` visibility: refused if anon off, restricted column or Google Drive; else guest language/tag filters): `GET /api/gallery?page=N` (24/page, newest book first), `/api/gallery/<id>`, `/api/gallery/<id>/image[?size=sm]` (`sm` 480 px, cache `CACHE_DIRECTORY/gallery`). Astro `/galeri/` (`?page=N`), `/galeri/<id>/` (links `/read/<book>/pdf#page=<n>`), `/galeri/<id>/image` (proxy). No Caddy change.
- **Top nav**: no sidebar; sticky `.topbar` (`--topbar-h` 3.5rem used by `scroll-padding-top` and OCR offsets); <1100 px `#nav-open` panel (no script), scrim z-index 29.
- **Koleksi sort** (`/page/`): `?urut=` `terbaru` (default, `books.json`), `terbit-baru`/`terbit-lama` (trusted `reliablePubdate`; missing last both), `unduh-banyak`/`unduh-sedikit` (`popular.json`; missing 0), ties newest-added first (`utils/koleksi.ts` `sortBooks`). Only plain first page indexable; sorted/later `noindex,follow` canonical `/page/`; `/page/<n>/` 301 → `/page/?page=<n>`. **`/populer/` removed**: `/populer/` + `/populer/page/<n>/` 301 → `/page/?urut=unduh-banyak[&page=<n>]`.
- **Koleksi page (`/page/`)**: "Koleksi"; `BrowseLayout.astro` + `BrowseSidebar.astro` left: search box + 12 most used categories/authors/publishers with counts + "all" (`utils/browse-facets.ts`, `utils/facets.ts`; excludes "Unknown"/"Tidak diketahui", "[s.n.]"); <900 px below; links `/category/`, `/author/`, `/publisher/`.
- **Tahun terbit sidebar** (category/author/publisher): `DecadeLayout.astro` + `DecadeSidebar.astro`, `utils/decades.ts` (7 tests); `?dekade=1960`/`none` from `reliablePubdate` (1800-2029). Filtered `?dekade=&page=` `noindex` canonical plain page, hides author word cloud; bad `?dekade=` ignored; hidden with one bucket. LIVE 2026-12-21 (`pustaka-astro:local` `1a308ca37079`; rollback `pustaka-astro:pre-decades-20261221`).
- **Pagination**: ONE pager `components/Pagination.astro` + `utils/pagination.ts` (`pageWindow`, `jumpTarget`, `jumpHref`; 6 tests). Props `page`, `totalPages`, `baseUrl`/`hrefFor`, `label`, `position`. Bottom: ±2 pages, "Halaman X dari Y", "Ke halaman" box from 8 pages (script-only, hidden without JS, placeholder `999999999` swapped for typed number, page 1 = list URL); top: count + prev/next (no `rel=prev/next`); <600 px `‹ Halaman X dari Y ›`.
- **Gallery search**: `GET /api/gallery?q=` keeps photos whose book title, authors, tags, series, publisher or EPUB `alt`/caption contains every word (case-insensitive `LIKE`, ≤12 words / 200 chars, quotes stripped). `/galeri/?q=` paged + search box, `noindex` canonical self; `/search/?q=` first 12 books with photos (`per_book=1`) linking `/galeri/?q=`.
- **Gallery decade rail**: `/galeri/` "Dekade terbit buku" left (`?decade=1960`, `none`); counts `GET /api/gallery/decades`; `GET /api/gallery?decade=` filters, ignores non-decade. Filtered `noindex,follow` canonical self, not sitemap/single-book. SQL `gallery.rs` `reliable_year!`; keep with `pubdate.ts`.
- **Galeri on Beranda**: `pages/index.astro` 12 photos sideways row (`components/HomeGallery.astro`); `GET /api/gallery?per_book=1` ONE photo/book (highest score; EPUB NULL loses), newest first; 2.5 s timeout, failure hides. Test `rust/backend/tests/gallery_seo.rs`.
- **Do not run two photo scans at once**: `gallery::scan` no lock; queue task and `docker exec gallery-scan` share `scans` checkpoint; after any run `select count(*) from (select 1 from photos group by book,format,page,width,height,score,length(image) having count(*)>1)` = 0. Restart kills both; CLI resumed by hand.
- **Gallery SEO**: all public photo pages indexable + in image sitemaps; guest visibility applies.
  - **Sitemaps**: `/sitemap.xml` index lists `/sitemaps/<n>.xml` + `/sitemaps/galeri/<n>.xml` per 10,000 photos (`GET /api/gallery/sitemap?page=N` oldest id first; `GET /api/gallery/books` count); `<image:image>` entries; live; backend down → catalogue alone. Backend serializes typed structs (not per-row JSON Value maps); Astro caches rendered XML in `utils/gallery-sitemap-cache.ts` (full pages 1 h, filling page 60 s, 64 entries).
  - **Caching**: 200 pages `Cache-Control: public, max-age=0, s-maxage=120, must-revalidate` + ETag (SHA-1 body, `middleware.ts`), `If-None-Match` 304, non-200 `no-store`. `/galeri/<id>/image[?size=sm]` `ETag: "g<id>[-sm]"`, 304 only AFTER visible check (hidden → 404); `Cloudflare-CDN-Cache-Control` no longer `no-store`.
  - **Text**: `photoDescription` adds trusted year; "Terbit" row; JSON-LD `encodingFormat`+`datePublished`; authors/publisher NOT named; book page links `Galeri (N gambar)` from backend counts.
- **EPUB images**: `gallery.db` v2 (`PRAGMA user_version`; `gallery::migrate` one tx, KEEPS photo ids). `scans` keyed `(book, format)`; `photos` has `format` (`pdf|epub`), nullable `score`, `alt`; PDF/EPUB scanned/dropped independently (`gallery::forget`). EPUB unit = reading-order image (`ocr_epub::epub_images`: spine docs, `<img src>`, SVG `<image href>`, each once, covers excluded); `photos.page` = position. Author text `alt`, else `<figure>` caption, else `title`; file names dropped; API `alt` may be empty, `photoAlt` builds description. Ornament skipped if short side <240 px, area <100,000 px or aspect >5x; large mostly paper-white → detector (score); other kept WHOLE (score `null`, ≤1800 px). Figures not sent to detector.

### Job queue and `/tasks`
- `jobs::Queue` (`AppState::queue()`, first use): one worker, tasks ordered on `spawn_blocking`; panic fails task, worker continues. `cancel()` marks waiting `Cancelled` (never starts) and running cancellable `Ended`, raising flag polled via `Ctx::cancelled()`; `cancel_scheduled()` = schedule window's `end_scheduled_tasks`. Queue in memory; jobs idempotent/re-runnable (thumbnails, OCR scan, corpus rebuild, full-text index, duplicates), so restart costs re-run.
- Bespoke ~300-line queue reproduces six statuses (Waiting 0, Fail 1, Started 2, Success 3, Ended 4, Cancelled 5), progress, message, `hidden`/`self_cleanup`, cancel waiting AND running, "keep newest 20 finished", start-hour/duration window. No Redis/Postgres.
- `/tasks`, `/tasks/rows`, `POST /tasks/<id>/cancel` Rust (`tasks_admin.rs`): 5 s htmx polling, rows newest first, admin all/user own, progress, runtime, CSRF-protected admin cancel. Tests `tests/tasks_admin.rs`; `jobs.rs` 7 unit tests.
- Job history app.db (`task_history`, `task_history_sequence`), written create/start/finish: waiting/running at restart marked failed "Interrupted by backend restart", never re-run; hidden tasks deleted. NO retention limit (all rows load at start-up): add paging/cap.
- Production jobs: nightly window 04:00 for 10 min: cover thumbnails + metadata backup; reconnect/series covers/OCR scan off; duplicate scan schedule off. Implemented: cover thumbnails (`thumbnail_job.rs`; Lanczos3 resize with direct WebP output, rows `cache/thumbnails/<uuid>.jpg|webp`, no row for missing cover), metadata backup, OCR scan, corpus rebuild, full-text index, sentence tone/entities, duplicates. No mail/convert/upload task.
- `POST /ajax/updateThumbnails` (`thumbnail_admin.rs`) queues local pass (admin+CSRF), refuses when scheduled cover generation off or another cover task active; `schedule_admin.rs` serves `/admin/scheduledtasks` (hour 0-23, duration 1-60, one tx + `touch_external` + audit) and re-arms scheduler.
### Frontend reseed automation (`rust/rebuildd`, 2026-11-28)
- SSR from `frontend/src/data`; `rebuildd` handles reseed + container recreate (see "Frontend data and builds").
- `rust/rebuildd` (`scripts/rebuildd.sh`, NO systemd) watches `library/metadata.db` + `-wal`/`-shm` and `data/clippings`; runs `build-frontend.sh` after 90 s quiet (max 600 s deferral, once/300 s, never concurrent, only on fingerprint change). `data/app.db` NOT watched (every download/login writes it); use `POST /rebuild` for app.db-only changes.
- `scripts/rebuildd.sh start|stop|status|logs|once`; supervisor (pid/log `~/.local/state/pustaka/rebuildd.{pid,log}`, crash restart 5-60 s). Boot cron `@reboot <repo>/scripts/rebuildd.sh start`. Binds `127.0.0.1:9777` (9999 = Tor bridge); env `~/.config/pustaka/rebuildd.env`. Stop finishes build in flight.
- Refuses dirty frontend CODE (`git status --porcelain` over `frontend/src/{pages,components,layouts,styles,utils,scripts}`, `middleware.ts`, `astro.config.ts`, `Dockerfile`); skip reason in `/status`; `REBUILD_ALLOW_DIRTY=1` overrides. `frontend/src/data` excluded (seed rewrites it). Prevents publishing half-finished working-tree code.
- Control: `POST /rebuild` queues one refresh (`X-Frontend-Token` when `REBUILD_TOKEN` set); `GET /status` (next run, last exit/skip reason, 40-line log tail); `GET /healthz`; `--once [--dry-run]` JSON. Log filter defaults `info`.
- Flask rebuild trigger deleted; `settings.config_frontend_rebuild_token` stays an unused `app.db` column (do not drop). `rebuildd` is the only trigger.
- Refresh can cause up to ~11 s 502 on Astro pages. Rollback image `pustaka-astro:pre-autoreseed`.
- `src/data/books/` read at request time (`process.cwd()/src/data/books`), never build-imported; `.dockerignore` excludes it, compose mounts `./frontend/src/data/books` ro at `/app/src/data/books`. Fresh clone MUST seed before `docker compose up` (else no detail fields).
- `seed.ts` copies `metadata.db`/`app.db` + WAL to temp when live `-shm` cannot open (dir owned by another user: seed as `devuser`, Calibre as `wibi`; else `SQLITE_READONLY_DIRECTORY`). Tests `cargo test --release`; real edit detection NOT verified.
- `seed.ts` `writeJson()` writes MINIFIED JSON (`JSON.stringify(data)`) because omp `commit.draft()` line-attributes changed text ignoring `.git/info/attributes` (huge slowdown on pretty data). Escape hatch: `git update-index --skip-worktree frontend/src/data/<file>.json` (undo `--no-skip-worktree`). Commit data with `git add frontend/src/data && git commit`, code with `commit.draft()`.
- Seed output must stay world-readable (`0644`, dirs `0755`): the backend container runs as uid 1000 and reads `seed-data/book-slugs.json`, while `rebuildd` runs as `devuser` (1001). The supervisor sets `umask 022` and `writeJson`/clipping/entity writers pass `mode: 0o644`; a `077` umask made rewritten files `0600` and broke every legacy `/book/<id>` redirect with 404 (2026-12-24).

### User admin (`/admin/user/*`)
- `rust/backend/src/users_admin.rs` serves `/admin/user/<id>`, `/admin/user/new`, `/admin/user/<id>/restrictions`, `/admin/resetpassword/<id>`; `userrules.rs` = pure rules (roles, sidebar bits, `valid_email`; vectors `tests/data/user_vectors.json`); `password.rs` generates werkzeug `scrypt:32768:8:1$<16 chars>$<128 hex>` hashes + `config_password_*` (`Policy`); `mailer.rs` = SMTP (`lettre`, rustls). Four `/ajax/*restriction*` routes + `restriction_addition/deletion` STAY for UI-config page (`config_view_edit.html`/`table.js`, user id 0). `/me` renders trimmed `plain_user_edit.html`.
- Restrictions are server-rendered forms (per row + add) naming list/index, redirect back; Rust removes by index (Flask's plain editor omitted `submit_allow`/`submit_deny`, so Remove was broken).
- Flask learns Rust writes: every Rust write Flask caches bumps `rust_changes.stamp` (`authdb::touch_external`, same transaction); `ub.refresh_after_external_write()` (from `web.py` `before_request_recover_session`) expires ORM session and reloads `config` when stamp moved. Future Rust writes to `user`, `settings` or restriction columns MUST call `touch_external`. `config.reload()` drops cached `_Settings`; hook calls it + `calibre_db.create_functions(config)`.
- Deliberate: password mail sent BEFORE new hash stored; lowercase `show_detail_random` fixed; Kobo "Sync only selected shelves" ON refused (unported; sync off); no Gmail-transport mail from Rust (says "configure SMTP"); flash results `?done=`/`?error=`; profile untouched.
- Delete turns `PRAGMA foreign_keys` OFF on its connection (Flask ORM did) because `audit_log` rows point at deleted accounts (see "FK policy"); child rows removed in Flask order.
- Tests `tests/users_admin.rs` (real schema `tests/data/app_schema.sql`): gate, CSRF, save, create, delete with children, Guest/last-admin guards, restrictions, failed mail. Flask `check_password_hash` accepts Rust hashes. Not verified: real SMTP, browser.

### Audit log, log viewer and debug pack
- `rust/backend/src/audit_admin.rs` (50 rows/page, newest first, Flask page window, seconds, deleted account "Unknown") and `logs_admin.rs`; Flask views/`/ajax/log/<n>` deleted.
- Viewer server-rendered (`?log=0|1`, last 1 MiB, cut line dropped); `/dev/stdout`/`/dev/stderr` (`config_logfile`) undownloadable (404); `?page=abc` = page 1; debug zip `libs.txt` is `versions.txt`. `settings.txt` keeps Flask filter (no `_e` column, names `api`/`token`/`secret`); test checks planted secrets absent.

### UI configuration page (`/admin/viewconfig`)
- Shared admin-config write discipline (all config pages below): one transaction with `authdb::touch_external` (Flask reloads `config` next request), one audit row, result in redirect (`?done=1`/`?error=…`).
- `rust/backend/src/viewconfig.rs` serves `GET`/`POST /admin/viewconfig` and `POST /admin/viewconfig/restrictions`: View Configuration (title, books/page, random books, authors max, theme, columns, title regex), new-account defaults (role bits, locale, book language), sidebar visibilities (`show_<bit>`).
- Four new-account restriction lists (`config_allowed_tags`, `config_denied_tags`, `config_allowed_column_value`, `config_denied_column_value`): plain forms per row + add form reusing `restrictions`; replace Flask `/ajax/{edit,add,delete,list}restriction*` for user 0.
- Validation: read column = existing `bool` custom column, restricted column `text` (both `mark_for_delete = 0`); non-numeric number/unknown theme refused (Flask 500).
- Audit row `config`/`ui` or `restriction`/`<kind>:0`. `src/locale_names.tsv` = UI language list (`value<TAB>display name`) from `tools/gen_locale_names.py`; page applies Jinja `capitalize`. Book languages from `metadata.db` `speaking_language` via `suggest::names_for`, plus "None".
- Dashboard link (`plain_admin.html`) is plain `/admin/viewconfig` href. Tests `tests/viewconfig.rs` (gate, values, save with stamp/audit, refusals, CSRF, template lists).

### Basic configuration page (`/admin/config`)
- `rust/backend/src/config_admin.rs` serves `GET`/`POST /admin/config`: port, cert/key, update channel, trusted hosts, logs, feature flags, external binaries, security (validation below).
- **Login type and LDAP/OAuth credential forms not editable** (unported): hidden login-type field; POST changing it refused.
- Validation before write: ports 1-65535, channel 0/2, log level 10/20/30/40 (`logger.is_valid_logfile`), cert/key exist, password 1-40. No external-binary settings. Remote login off deletes pending `remote_auth_token` rows (token_type 0).
- Save moving port, SSL, logs, Kobo sync, session protection or rate limiter redirects `?restart=1`, saying container must restart; **Rust never restarts Flask** (Flask called `web_server.stop(True)`). Upload formats lower-cased/de-duplicated like `helper.uniq`.
- Same write discipline as `/admin/viewconfig`; audit `config`/`basic`. `/ajax/pathchooser/` stays (legacy `main.js`); Flask config functions/templates and domain-list endpoints deleted.
- Caddy patch `/home/devuser/backups/Caddyfile.config-rust.patch` (+ `.tested`). Tests `tests/config_admin.rs` (gate/render, save with stamp/audit + magic-link cleanup, `?restart=1`, refusals + bad CSRF).

### Database configuration page (`/admin/dbconfig`)
- `rust/backend/src/dbconfig_admin.rs` serves `GET`/`POST /admin/dbconfig`: library location, "separate book files" (`config_calibre_split`), books path. Flask db helpers, `/admin/ajaxdbconfig`, `/ajax/simulatedbchange` deleted.
- **Destructive page behind confirmation POST** (no AJAX/flash): POST to a library whose `library_id.uuid` differs from `config_calibre_uuid` renders what will be deleted; only a second POST with `confirm=yes` writes. Same path saves directly (production uuid matches).
- Library switch clears `downloads`, `archived_book`, `book_read_link`, `book_shelf_link`, `bookmark`, `kobo_reading_state`, `kobo_statistics`, `kobo_synced_books`, COVER thumbnails (type 1; series stay), `cache/thumbnails`, tag/column restrictions, read column. Same write discipline; audit `config`/`database`; read-only `metadata.db` reports `&readonly=1`.
- Validation: dir exists, readable `metadata.db` with `library_id` row (else "DB Location is not Valid"), marked split books path exists; trailing `/metadata.db` (any case) stripped. Google Drive library shows a message; not-configured gate redirects `/admin/dbconfig`.
- Tests `tests/dbconfig.rs` (gate, same-library save, confirmation then clear, invalid paths/CSRF write nothing).

### Mail settings page (`/admin/mailsettings`)
- `rust/backend/src/mail_admin.rs` serves `GET`/`POST /admin/mailsettings`: SMTP host/port/encryption (none/STARTTLS/SSL-TLS)/login/password, From, attachment size (MB, stored bytes).
- Empty password keeps stored one; new password sealed with app `.key` (`secretbox::SecretBox`), byte-compatible with `config_sql`'s Fernet (test verifies with fresh `fernet::Fernet`).
- "Save and Send Test Email" sends from the request (60 s SMTP timeout, 70 s overall), reports result; recipient `user.email`; subject/body "Calibre-Web Test Email" / "This Email has been sent via Calibre-Web."
- Validation: non-empty hostname/From, port 1-65535, encryption 0-2, size 1-600 MB; refusal writes nothing. Gmail transport stays Flask's (`mail_server_type = 1` shows note, no form; `gmail`/`invalidate` refused).
- Same write discipline; audit `config`/`mail`; results `?done=1`, `?sent=1`, `?error=…`. Tests `tests/mail_admin.rs`.

### Reseed and rebuild button (`POST /admin/rebuild`)
- Dashboard "Reseed and Rebuild Frontend" posts to `/admin/rebuild` (`rust/backend/src/rebuild_admin.rs`: admin + CSRF), atomically writes `/config/rebuild-request` (`data/rebuild-request` on host) with timestamp, audit row `rebuild`/`frontend`, redirects `/admin/view?rebuild=queued`. No network/token: the file is the protocol.
- `rust/rebuildd` includes the file in its fingerprint and labels the run `request` (`request_stamp`, `REQUEST_FILE` `src/lib.rs`, watch loop `src/main.rs`); 90 s debounce, 300 s min interval, dirty guard still apply. File owned by container user (1000), readable by host daemon; never deleted; rewrites move mtime.
- Verified except the click (Cloudflare blocks `/admin*` curl). Tests `tests/viewconfig.rs::the_rebuild_button_drops_the_request_file_that_rebuildd_watches` + rebuildd unit test.

### Clippings admin (`/admin/clippings`)
- Admin-only dashboard (sidebar "Clippings", `role_admin`) for press clippings ("kliping"). One Markdown file `<id>.md` per clipping: YAML frontmatter metadata + Markdown body; files are the only source of truth (no DB table).
- `$CLIPPINGS_DIR`, default `<app.db dir>/clippings` (`/config/clippings` = `./data/clippings` on host via `./data:/config`). Delete moves to `clippings/.trash/<timestamp>_<id>.md`, never unlinks.
- Images (`rust/backend/src/clipping_media.rs`): uploads become WebP `clippings/media/<sha256>.webp`, referenced as
  `/kliping/media/<sha256>.webp` (Astro `pages/kliping/media/[hash].webp.ts` proxies `/api/clippings/media/<name>`).
  Agent uploads wait in `media/.pending/` (admin-only preview; unreferenced ones pruned after 24 h). Agent clippings are
  `agent_change` rows with `book_id` 0 and `changes.clipping`; images must be uploaded ones. Removing an image from a
  clipping keeps its file.
- Frontmatter (`rust/backend/src/clippings.rs: KNOWN_KEYS`): `number` (int, store-assigned), `title` (required), `publication`, `date` (`YYYY`/`YYYY-MM`/`YYYY-MM-DD`), `issue`, `page`, `authors[]`, `tags[]`, `language`, `source_url` (http/https), `status` (`draft`|`published`, default `draft`). Unknown keys preserved. `id` = filename from `<date>-<ascii title slug>` (`-2`, `-3` collision), immutable on edit.
- `create()` sets `number` = highest ever used (live + `.trash`) + 1; deleted numbers never reused; `update()` keeps it. `/kliping/<number>/` 308->`/kliping/<id>/` (`pages/kliping/[id].astro`, `clippingByNumber()`); slug canonical. Seed drops duplicate `number` with `[seed]` warning.
- Rust store `clippings.rs` (port of deleted `cps/clippings_store.py`) + pages `clippings_admin.rs`; `tests/data/clippings.json` = 55 Flask vectors, `tests/clippings.rs` = routes. Writer reproduces PyYAML `safe_dump` bytes. `POST /admin/clippings/preview` uses `pulldown-cmark` + `ammonia` (soft breaks `<br>`, `<del>` `<s>`), can differ from markdown2+nh3. No `flash()`: results `?saved=1`/`?deleted=1`/`?imported=N`/`?error=…`, 302. Bulk import uploads `.md`.
- Public site (`/kliping/`, `/kliping/<id>/`): `frontend/scripts/seed-clippings.ts` (run by `seed.ts`; `CLIPPINGS_DIR`, host `data/clippings`) snapshots ONLY `status: published` into `src/data/clippings.json` + `src/data/clippings/<id>.json`. Rebuilt whole: unpublishing/deleting removed next reseed + rebuild; missing source keeps snapshot; unparseable skipped (`[seed]` warning). Seed id/date/key rules MUST mirror `clippings.rs`.
- Public rendering is a SECOND renderer (`frontend/src/data/clippings.ts`, markdown-it `html: false`: raw HTML escaped, `javascript:`/`data:` not linkified). Detail pages emit `NewsArticle` JSON-LD (`<` escaped), in sitemap (`utils/sitemap.ts`) + nav; filtered/paged `noindex`.
- LIVE since 2026-11-30: image `calibre-web:local` (`f90ace32d`), rollback `calibre-web:pre-fulltext-rust`. Caddy routes `/admin/clippings*` (`Caddyfile.clippings-rust.patch`) and `/fulltext/run /admin/fulltext*` (`Caddyfile.fulltext-rust.patch`) to Rust, Flask failover. NOT checked live: admin clicks, full-scale reindex. `/kliping/*` Astro.

### Agent discovery (Link header, WebMCP)
- Homepage `Link` + `BaseLayout.astro` advertise API catalogue, `/.well-known/ard.json`, OPDS OpenSearch description, `/llms.txt`; ARD lists OPDS feed, API linkset, `/mcp`. Browser WebMCP tools are not a remote MCP server; no server card/skills index without working resources.
- WebMCP `frontend/src/scripts/webmcp.ts` (via `BaseLayout.astro`) registers 5 tools with `navigator.modelContext.registerTool()`: `search_catalog`, `search_book_text`, `list_sections`, `navigate`, `get_page_content`. Client-side; parses public SSR HTML (`/search/` via `.book-card`, `#search-status`) — keep selectors in `BookCard.astro`/`search.astro`. `navigate` same-origin only. One `AbortController` (abort `pagehide`, re-register bfcache `pageshow`). Returned text is untrusted (`untrustedContentHint`).
- Remote MCP `POST /mcp`: `rust/backend/src/mcp.rs` public read-only Streamable HTTP JSON-RPC, stateless, no SSE (`initialize`, `ping`, `tools/list`, `tools/call`). Tools `search_catalog`, `search_book_text` (Luxir `search_passages`), `get_book`, `get_book_text` (cached OCR/EPUB only), `list_sections`; guest filters, `no-store`, 120 calls/min/IP. Caddy MUST route `/mcp` + `/mcp/*` to Rust (`@rust_mcp`; rollback = delete). Analytics: `taratsa_mcp_tool_calls_total{tool,status}` on `/metrics`, one `MCP tool call` log line + Umami `mcp-tool` via `src/analytics.rs` (no query/book content; `DNT: 1`/`UMAMI_URL=off` skip). Tests `tests/mcp.rs`. Advertised in ARD (`urn:air:taratsa.id:mcp:server`, `type: application/json`) and `llms.txt` (`frontend/src/pages/llms.txt.ts`).
- Feeds `/feed.atom`, `/rss.xml`: same 50 newest books (`FEED_LIMIT` `utils/feed.ts`), by `timestamp`, never `pubdate` (Calibre placeholder). Atom 1.0 / RSS 2.0, linked from `BaseLayout.astro`, stable `tag:` ids/guide, 400-char plain-text descriptions, XML-illegal chars removed, `max-age=900, s-maxage=900`, stable until catalogue changes. `/feed.xml`/`/index.xml` retired. Test `bun test src/utils/feed.test.ts`. Not checked: real reader, validator, Cloudflare cache.

### Accessibility (WCAG 2.2 AA)
- Public statement `/aksesibilitas/` (`frontend/src/pages/aksesibilitas.astro`, footer, sitemap): "partially conformant", lists NOT tested (keyboard, screen reader, 200% zoom, both readers, third-party audit). Do NOT upgrade claim without that testing; update date/page count on re-audit.
- Conventions (axe-core): `--muted-soft` 4.5:1; `BookGrid`/`BookCard`/`VideoCard` take `level` = heading above grid + 1 (default 2); card cover link `aria-hidden` + `tabindex="-1"`; line-clamped title clamps on `<a>`, not heading; links in `set:html` need `:global()`; disabled pagers `<span aria-disabled>`, never `<a href="#">`; button accessible names MUST contain visible text (WCAG 2.5.3); `scroll-padding-top`; `.skip-link` targets `main#main`; EPUB-text headings never jump >1 level (`previousOutLevel`).
- Audit 2026-12-22: axe-core tags above on 74 URLs covering every page kind (list/detail, pagination, entitas, galeri, both readers, 404) x light/dark: 0 template violations after fixes (inner scroll containers `role=group`; blank author shown "Tanpa nama"; search-text result links >=24 px; dark login button `--plain-on-accent`; EPUB reader `nav`/`main`, iframe `title`, zoomable viewport; OCR EPUB images get `alt=""` in `ocr_epub::rewrite_images`, `EPUB_EXTRACT_VERSION` 5). Remaining: chapter content inside Readium iframes (book's own headings/images); admin UI not audited.

### Structured Data (JSON-LD)

#### Book Pages
- `url`, `name`, `author` (Person array), `image`, `inLanguage`
- `description`, `isbn`, `datePublished`, `publisher`
- `bookFormat` (always `EBook` when file present: Google rejects `Book`, not a schema.org BookFormatType), `aggregateRating`
- `inLanguage`/`og:locale`: Calibre ISO 639-2 (`ind`) mapped to ISO 639-1/locale (`id`, `id_ID`) by `languageTag()`/`ogLocale()` in `frontend/src/data/index.ts`; add languages to `ISO_639_1`. `BaseLayout` emits the only `og:locale`.
- `datePublished`, `book:release_date`, visible "Tahun" row use `reliablePubdate()` (`frontend/src/utils/pubdate.ts`): `pubdate` within 31 days of `timestamp` is Calibre's import-date placeholder, omitted.
- Descriptions: useful Calibre comment first; single-word labels/short non-sentence comments skipped; fallback title, authors, formats, first 3 categories. No `BreadcrumbList`.

#### Video Pages
- `/video/<id>/` emits `VideoObject` (`name`, `description`, `thumbnailUrl`, `uploadDate`, `embedUrl`, channel publisher). Own thumbnail for `og:image`/`og:image:alt`; missing-description fallback `utils/video-seo.ts`.
- `/video-sitemap.xml` (in `robots.txt`) only videos with stable thumbnail. `/video/?q=`, `?sort=`, `?page=` `noindex,follow`, canonical `/video/`; first unfiltered page indexable.

#### Author Pages
- `name`, `image`, `description`, `sameAs` (Goodreads), `url`
### Indexing

- Legacy Calibre-Web URLs are deliberately left 404 (`/author/stored/<n>`, `/category/stored/<n>`, `/formats/<sort>/PDF/<n>`,
  `/newest/<sort>/...`, `/read/<id>/text/*.xhtml`). `/book/<id>/<old-slug>/` 301s to canonical slug
  (`pages/book/[id]/[slug]/index.astro`); relative EPUB links (`Section0006.xhtml`) unwrapped on `/read/<id>/ocr/epub/`
  (`unwrapRelativeLinks`)
- 404 page (`pages/404.astro`) helps a mistyped `/book/<slug>/` while staying 404 + `noindex`; `suggestForBookPath()`
  (`utils/search.ts`) reads a trailing `-<id>` only if that title shares a word with the slug (so "...-1998" is not book
  1998), showing "Apakah maksud Anda buku ini?" + "Buku serupa" (`src/data/books/<id>.json`); else slug words (3+ letters,
  no digits) OR-search the catalog ("Buku yang mungkin Anda cari", up to 12); no usable words -> plain message. Rendered
  only through `BookGrid`
- Astro `trailingSlash: 'always'`: internal `href` and `canonical` MUST end in `/` (`/author/`, `/category/<id>/`,
  `${authorPath(a)}/`); slashless links 301. Do not link `/osd.xml` (Flask serves `/opds/osd`)
- Sitemap `/read/<id>/ocr/<fmt>/` returned `noindex` in 2026-11 from a stale Cloudflare copy of the "not processed" stub
  (origin `private, no-store` + `Cloudflare-CDN-Cache-Control: no-store`; edge `public, max-age=15552000`, HIT), caused by
  a `/read/*` Cache Rule; see "Cloudflare caching"
- Sitemap lists `/read/<id>/ocr/<fmt>/` only for books in `frontend/src/data/ocr-ready.json`, written by `seed.ts` from
  `OCR_CACHE_DIR` (set by `build-frontend.sh`): current `CACHE_VERSION` (`cps/ocr_service.py`) entries `ready` and matching
  the library file's name/size. Format `{pdf: {<book id>: "YYYY-MM-DD"}, epub: {...}}`; date = cache mtime = `<lastmod>`.
  Book pages keep Calibre `last_modified`. Unprocessed books render a `noindex` stub. New OCR appears after next
  `./build-frontend.sh`; without cache dir previous manifest kept
- Image sitemap: `/book/<slug>/` carries `<image:image>` for `/cover/<id>/og` ONLY when real cover (`has_cover` in
  `books.json`); coverless cards (`cps/cover_placeholder.py`) excluded (text-only images)
- EPUB text pages (`/read/<id>/ocr/epub/`, "Baca EPUB (teks)"): crawlable SSR HTML, linked for every EPUB with
  extractable text (`/api/read/<id>/ocr/status/epub` extracts inline, no GPU). Corrupt EPUB (no `container.xml`/no text)
  -> no link, API/page 404 not 503. Extracted on first request; only sitemap needs `./build-frontend.sh`. Reader notice
  and "0.0 detik" meta PDFs only
- EPUB extraction preserves sanitized `id` attributes (footnote refs like `href="#fn15"` / `id="fn15"`). Bump
  `EPUB_EXTRACT_VERSION` in `rust/backend/src/ocr_status.rs` on extraction/sanitization changes (cache key)
- Reader text spacing (`pages/read/[id]/ocr/[format].astro`): the reset (`styles/base.css`) zeroes `p` margins; `.ocr-reader__content p`
  sets `margin: 0 0 0.9em`; `.ocr-footnotes p` keeps tighter 0.35rem. Do not remove the `p` rule. TOC left 1360 px,
  appearance right, 74ch column; narrow: TOC disclosure, appearance hidden
- Reader settings in `localStorage`, applied by inline `<head>` script pre-paint: `ocr-font-scale` (6 steps, 85-175%),
  `ocr-text-align`: left (default, stores nothing) or justify (`data-ocr-align="justify"` on `<html>`, `text-align:
  justify; hyphens: auto`), only `p` justified. Keep allowed values in inline and page scripts in sync
- Reading position bar: sticky `.ocr-progress` shows heading path (title › chapter › subsection, links; `#ocr-top` =
  `<h1>`), percent scrolled, 2 px line; client script only, from `h2-h6[id]`, current section last heading at/above jump
  target (`scroll-margin-top`); no headings -> title + percent. Chain items styled `:global()`
- Download buttons ("Unduh .txt" / "Unduh .md") built in browser from rendered article (DOM walker in `[format].astro`)
  as Markdown or plain text (headings, emphasis, links, blockquotes, lists, tables, indented footnotes). File starts with
  title, authors, source URL, PDF OCR warning; heading levels demoted (top `##`). Name `<title slug>-<pdf|epub>.<md|txt>`
- **Resolved by 2026-12-16:** all 29,364 `data` rows: every `PDF` starts `%PDF-`, every `EPUB` a zip; wrong-type files
  gone, guard stays for uploads. Missing files on disk for books 2074, 2101, 2160, 24648 (2160 only `metadata.opf`, 24648
  empty folder) -> checksum pass reports `missing`
- Non-PDF file under PDF format -> `OcrNoTextError("File is not a PDF")` from `_check_pdf_file()` (`cps/ocr_service.py`,
  `%PDF-` in first KB); status/queue/page answer 404, never queued. `library/` never edited; fix in Calibre
- `TURBOOCR_MODE` (default `ocr`; `auto` keeps a PDF text layer). New PDFs target 200 dpi, reduced for oversized pages.
  Neither invalidates existing OCR
- Never queue again: non-PDF "PDF" files; `INVALID_PDF` 6972, 6967, 6966, 3820; 8365 (`PDF_RENDER_FAILED` 102/110); EPUB
  1339 (images only); junk 7501-7503; `PDF_TOO_LARGE` 17326 (3,053 p), 17813 (2,595 p) — raise `MAX_PDF_PAGES` (default
  2000) on the server (RAGFlow at `TURBOOCR_URL`) before retrying. Queue via `POST /api/read/<id>/ocr/<fmt>` (cap 5
  pending); server is the bottleneck
- **Unreachable server is an outage, not a skip**: `OcrError::is_server_unreachable()` (no answer: `TurboOCR request
  failed`, only `.send()` error) vs unreadable file. `OcrScan` FAILS after `MAX_UNREACHABLE_RUN` (10; was 3 until
  2026-12-21) such answers in a row ("OCR server unreachable: ... Start TurboOCR and run the scan again", on `/tasks`);
  unreached books retried by next scan. Reader-queue job reports `reason: "server_unreachable"`; reader page says server
  unreachable. HTTP errors, interrupted stream, incomplete pages NOT in this class. Test:
  `rust/backend/tests/ocr_outage.rs` (own binary; `TURBOOCR_URL` process-wide)
- **Idle timeout / retry**: idle timeout defaults to `TURBOOCR_TIMEOUT_SECONDS` in code and compose (7200 s; idle 900 s
  between stream bytes). A book with no answer retries once after 1 s; `unanswered` counts requests (not books), reset
  only by success or server answer, not by file-not-found/no-text skip. Test: `tests/ocr_outage.rs`
- **TurboOCR limits** (`/capabilities`, GPU host compose): `MAX_BODY_MB=512`, `MAX_PDF_PAGES=2000` (17326, 17813, 28274
  5,624, 28643 >2,000 -> `400 PDF_TOO_LARGE`), `MAX_PDF_PAGE_PIXELS_MP=40` at `?dpi=100`, image side 16,384 px / 128 MP,
  batch 1,024. To OCR the four biggest: raise `MAX_PDF_PAGES` to 8000, restart TurboOCR, `taratsa_backend ocr-scan
  17326,17813,28274,28643`. Not verified above 2,000 pages. `PDF_RENDER_FAILED` on previously working books = degraded
  renderer, restart. Still open: 8365 streams 110/296 p; `PDF_RENDER_FAILED` 28549, 28731, 28853, 28855, 28856, 28857
- **`ocr-scan` subcommand**: `run_scan` scan loop with callbacks (newest ID first, formats descending), used by `OcrScan`
  and `docker compose exec calibre-web-backend /usr/local/bin/taratsa_backend ocr-scan [ids]` (comma-separated; omit = whole
  library). Retries outage-skipped books. Not a queue task (`/tasks` shows nothing); pushes to Luxir via running server;
  one "Scanning ..." line per file + summary
- **Scan message reports NEW**: `scan_book_ocr` returns `Scanned { source: Cached | Extracted, page_count,
  pages_routed_to_ocr, processing_time_ms }` (`ocr_extract::extract_book_ocr_sourced`); `OcrScan` keeps a `Summary`.
  Message `OCR scan complete: N new, M already cached, S skipped, F failed (of T files)...`; nothing new -> `no new
  files`. Running: `Scanning PDF: <name> (i of T, N new so far)`. Server time PDF-only; names/reasons cut to 60 chars.
  Detail: `analysis/ocr_attempts.jsonl`, `[ocr] Skipped book ...`. Tests: `tests/ocr_scan_summary.rs`, `ocr_job::tests`
- **TurboOCR `feat/pp-doclayout-v4` compatibility**: same `/ocr/stream` NDJSON, page fields, `blocks` `{class, content,
  order_index, bounding_box}` and 25 class labels; Rust parser wire-compatible. Untested on its candidate image; quality
  needs corpus validation
- Flask viewer shells (`/read/<id>/<fmt>` -> epub.js/pdf.js/etc.) send `X-Robots-Tag: noindex` (`add_security_headers`
  in `cps/web.py`); do not `Disallow` them in robots.txt

### PDF compression audit and compression (2026-12-10, single book 2026-12-11)
- `GET /admin/pdf-audit` (admin; dashboard "Library jobs") shows report + "Run dry run" form ("Largest PDFs to
  audit", default 500, `0` = all) queuing cancellable `PDFCompressionAudit` (`rust/backend/src/pdf_audit.rs`, `/tasks`
  "PDF Compression Audit"). Report `<OCR cache dir>/../analysis/pdf_audit.json` beside `corpus.json`; carries
  `library_total`, `limit`; checkpoint every 10 books; entry reused if size+mtime unchanged
- Read-only: `lopdf`; page operators (`q`/`Q`/`cm`/`Do`, incl. form XObjects) give real placed size (exact dpi); unreadable
  stream falls back to pixel size vs MediaBox (lower bound). Dedup by object id. `BitsPerComponent 1`, `ImageMask`,
  CCITT/JBIG2 monochrome, never savings
- Model: target 300 dpi (TurboOCR fallback floor); saving = bytes x (1 - 1.05 x min(1, 300/dx) x min(1, 300/dy)).
  `candidate` if saving >= 1 MiB and 10% of file; `text-only`, `no-gain`, `mono` bytes, image bytes reported otherwise.
  Encrypted, >512 MiB, unreadable skipped. 1.05 = downsample-only quality budget; structural savings/re-encode loss not
  modelled. Inline/JPX/undecodable streams counted from encoded bytes; shared image uses best placement. Page shows top
  100; report holds audited PDFs
- Bulk: "Top candidates" has checkboxes and `POST /admin/pdf-audit/bulk/compress` (admin + CSRF, <=100 books, replace also needs
  `confirm=yes`); one `PDF Bulk Compression` task runs books one at a time, a failed book does not stop the rest. Refused while
  any compression is queued or running.
- Single book: "One book" form + per-row Audit/Compress. `POST /admin/pdf-audit/book/audit` re-audits **synchronously**
  (`audit_book`, merges into report); `POST /admin/pdf-audit/book/compress` queues `PDF Compression: book <id>`
  (`PdfCompress`, cancellable). Both need admin + CSRF; book must have PDF format and existing file
- Compression (`compress_pdf`, no Ghostscript): re-encodes JPEG (must save 10%) and 8-bit grey/RGB Flate scan images (must
  save 50%) at JPEG quality 75 in place with `lopdf`, downsampling those above 300 dpi. Text, fonts and page content are
  untouched. Ghostscript `pdfwrite` was dropped: it lost 2-9% of the words of the hidden OCR text layer on 2027-01-02
  samples. Refused books show `refused`/`unverifiable` in the audit instead of `candidate`.
- **`/admin/pdf-audit` leads with changing files**: opens with "Compress a book": book ID, "Also shrink large page images"
  (`lossy=1`), **Compress and replace PDF** (`replace=1`, confirm) and **Make a copy only**; then "Compression results"
  and candidate table ("Compress…" links to `/admin/pdf-audit?book=<id>#compress`). Measuring tools in closed `<details>`
  at bottom (opened while audit running/queued). Copy-only writes `<app.db dir>/processed_books/pdf_compression/<id>/<name>
  - compressed.pdf` + `result.json` (`CompressionRecord`), served by `GET /admin/pdf-audit/compressed/<id>` (`private,
  no-store`), never pruned; replace keeps no copy. Test:
  `pdf_audit::tests::the_page_leads_with_changing_files_and_keeps_the_audit_behind_a_fold`
- Tests: `pdf_audit::tests`; ignored `live_sample` (`PDF_AUDIT_FILES=a.pdf:b.pdf`), `live_compress`
  (`PDF_COMPRESS_FILE=a.pdf`, needs `pdftotext` and `pdf_render`)
- LIVE 2026-12-11 (image `calibre-web:local`; rollback `calibre-web:pre-pdf-audit-fix-20261210`): routes 303 to login
  anonymously; `live_compress` ran in the image; authenticated browser click-through not done
- Audit is an estimate; files whose bytes are mostly 1-bit or already small JPEG gain nothing.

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
- A new file version needs NO purge: `/download` recomputes `version` -> new `/files` URL fetched once by the edge. Old URL
  keeps serving old bytes. `version` includes `last_modified`. Purge `/files/<id>/*` in Cloudflare ONLY on book delete
  or file replaced without Calibre updating `last_modified`/size
- Kindle/Kobo and the Google Drive path skip the redirect, use `get_download_link()`
- **Cloudflare**: a dashboard Cache Rule must NOT match `/download/*` (a cached 200/302 bypasses the counter). Cache
  `/files/*` only
- **PDF reader file** (`get_pdf_reader_url()` in `cps/helper.py`, `read_book()` -> `readpdf.html` `pdf_url`): viewer loads
  signed `/files/<id>/pdf/...`, NOT `/show/<id>/pdf` (`private, no-store`, re-streamed through Flask). `/files` is same
  bytes, edge-cached, supports Range, never counts. Google Drive / no PDF format keep `/show`. `/show/<id>/<fmt>` still
  used by txt/cbr/djvu/audio readers and EPUB routes. Reader PAGE (`/read/<id>/pdf`) still Flask-rendered every load
  (session CSRF token, must not be cached)
- **Search engines index raw PDFs**: `/files/<id>/<fmt>` is the stable canonical URL (stored bytes, no export,
  `Cache-Control: public, max-age=3600`); signed downloads stay cacheable capability URLs with `Link: rel="canonical"` ->
  stable URL. No `X-Robots-Tag` on files (only viewer shells). EPUB is a ZIP; discovery is `/read/<id>/ocr/epub/` (linked;
  sitemapped when ready)
- Sitemap (`file-urls.json`, `seed.ts` from `metadata.db`; visible books, pdf/epub only) uses stable URLs. Purge
  `/files/*` after a canonical-shape change (edge copies may carry old signed canonical/headers)

### Cover Images
- `Cache-Control: public, max-age=86400` from Caddy's `@covers`; unversioned URL, changed cover stale up to a day.
  `Vary: Accept, Accept-Encoding`; WebP via `?fm=webp` or `Accept`
- **Cover WebP quality explicit** (`WEBP_QUALITY` = 80 in `rust/backend/src/thumbnail_job.rs`; writers use
  `thumbnail_job::convert_webp`/`write_thumbnail`). Only NEW files use q80; existing cache/`cover.webp` untouched until
  deleted (delete `cover_<id>_r*.webp` / `cover.webp` to redo; `library/` never touched by agents, ask first). Placeholders
  stay lossless
- **PDF upload cover (`book_create::pdf_cover`)**: render page 1 with PDFium (`pdf_render` child process, `rust/backend/src/bin/pdf_render.rs`; JPEG q88; 150 dpi, lowered so
  the longest side is at most 2000 px), Ghostscript only as fallback (72 dpi if `pdfinfo` cannot read the page size). Ghostscript 10.05.1 renders ICCBased scanned pages (macOS/iOS Quartz, PyPDF2) blank white (books
  40773/40774/40778 fixed 2026-12-24); a uniform render counts as failure -> generic card, `has_cover` stays 0.
  `replace_cover` (admin editor) also stamps `last_modified` (new catalog `?v=` busts CDN/OG cache) and forgets
  thumbnails.
- **Thumbnail store WebP-only**: nightly job pre-generates `cache/thumbnails/cover_<id>_r{1,2,4}.webp` from `cover.jpg`
  and removes stale `.jpg`; `cover.rs` generates `.jpg` on demand for non-WebP clients (`Accept: */*` accepts WebP).
  `thumbnail` rows stay (generated_at, resolution set, delete bookkeeping); `filename`/`format` columns legacy.
- **AVIF NOT adopted**: same-SSIM ~0-7% vs WebP q75, 2-8x encode time; q40-50 lowers SSIM. Revisit only for `lg` with
  `Accept: image/avif`
- **Thumbnail index**: `ub._ensure_thumbnail_index()` creates `ix_thumbnail_entity (type, entity_id)` at startup
  (`CREATE INDEX IF NOT EXISTS`). NOT unique on purpose (517 duplicate groups; data fix). LIVE 2026-11-28 (image
  `calibre-web:legacy-index`, rollback `calibre-web:pre-legacy-index`)
- **Generated covers**: no cover -> title+publisher card from `cps/cover_placeholder.py` (Pillow, bundled Open Sans, grey,
  2:3, import-linter `cover-placeholder-is-pure`) via `get_cover_on_failure()` (`cps/helper.py`) at SAME URLs as real
  covers (`/cover/<id>`, `/cover_thumb/<id>[/sm|md|lg]`, `/opds/cover/<id>`), no consumer special case. Rendered ONCE,
  persisted by `cover_placeholder.render_persisted()` at
  `cache/placeholders/<sha256(title \0 publisher \0 height \0 fmt)[:32]>.<webp|jpg>` (atomic tmp+rename); Rust uses the
  same name (`cover::placeholder_name`) and serves it. Hash recipe is a contract between `cover_placeholder.cache_name`
  and Rust (mismatch -> Rust proxies to Flask, never wrong card). No ETag/Last-Modified/`Accept-Ranges`. `/cover*`:
  `max-age=86400` + `Vary: Accept, Cookie`; `/cover_thumb*`: `max-age=604800` + `Vary: Accept-Encoding, Cookie`. Unknown
  id -> `generic_cover.jpg`. Retitled book -> new filename, old not pruned. Edit `cover_placeholder.py` to change look
  (edge within a day). LIVE 2026-11-28 (image `calibre-web:placeholder-live`, rollback `calibre-web:pre-placeholder`)
- **Errors not cacheable at origin**: `/cover*` Caddy rule sets `public, max-age=86400` only in `handle_response` for
  `status 2xx`, `no-store` for 3xx/4xx/5xx via `header >Name "v"` inside `handle_response ... { ...; copy_response }`
  (`header_down`/`copy_response_headers`/bare `header Name` fail or duplicate). Test with `caddy-caddy:latest` before
  reloading (backup `/home/devuser/backups`)
- **Cloudflare own TTL by status**: a 404 cover with origin `no-store` was still served as HIT with `max-age=14400`; 5xx
  untested, so after an outage `curl -I` extensionless cover URLs and purge by URL. Check Cache Rule "books cover caching"

### Cloudflare caching
Cache policy lives in nginx and the app, not in Cloudflare (decided 2026-11).
- **One HTML rule (2027-01-01)**: "Cache public Pustaka pages at the edge" marks `/` and the public catalogue
  prefixes (book, author, category, publisher, series, language, memorial, video, entitas, ...) eligible, following
  origin headers (`bypass_by_default`, so a page without `Cache-Control` is not cached; `s-maxage=300`). Search, gallery,
  readers, admin and `/api` are not matched. A new public page prefix must be added to the rule. API token:
  `~/.config/cloudflare/api-token`; pre-change rules: `cache-rules.before-pustaka.json` beside it. After a code deploy,
  edge HTML can reference the previous `/_astro` files for up to 5 minutes.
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
- Resolved 2026-11-17: the 180-day `cache-control` on `/read/*` and `/download/*` (14 days on `/cover/*`) came from three
  disabled Cloudflare "Modify Response Header" overrides ("override books download/cover/read caching ttl"); do not
  re-enable. Keep Cache Rules `books caching` (`/files/*`, immutable) and `books cover caching` (Edge TTL = origin
  header) ENABLED: `.epub` and extensionless `/cover*` are `DYNAMIC` (uncached) without them

## Environment Configuration

Copy `.env.example` to `.env` and configure:
```bash
HARDCOVER_TOKEN=      # Optional: Hardcover API token
WEBHOOK_TOKEN=        # Optional: Frontend rebuild webhook token
```
