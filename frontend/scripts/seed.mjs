#!/usr/bin/env bun
/**
 * Seed Astro content snapshots from the live Calibre SQLite database.
 *
 *   bun scripts/seed.mjs [CALIBRE_DB_PATH]
 *
 * Reads:
 *   metadata.db (default /srv/calibre/metadata.db or $CALIBRE_DB_PATH)
 *
 * Writes:
 *   src/content/books.json         – flat index
 *   src/content/books/<id>.json    – per-book detail with joins
 *   src/content/authors.json, authors/<id>.json
 *   src/content/series.json, series/<id>.json
 *   src/content/publishers.json, publishers/<id>.json
 *   src/content/categories.json, categories/<id>.json
 *   src/content/languages.json, languages/<code>.json
 *   src/content/formats.json
 *   src/content/ratings.json
 *   src/content/shelves.json
 *
 * Read-only — never writes to the calibre DB. PRAGMA query_only=1 enforces it.
 */

import { zstdDecompressSync } from 'node:zlib';
import { Database } from 'bun:sqlite';
import { mkdir, open, readdir, readFile, rename, stat, writeFile } from 'node:fs/promises';
import { accessSync, constants as fsConstants, copyFileSync, existsSync, mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { tmpdir } from 'node:os';
import { fileURLToPath } from 'node:url';
import { seedClippings } from './seed-clippings.mjs';
import { buildEntityIndex, buildEntityRelated, storeIsUsable } from './entity-index.mjs';
import { buildCollectionAnalytics } from './collection-analytics.mjs';
import { slugBase } from './slug.mjs';

const __dirname = dirname(fileURLToPath(import.meta.url));
const ROOT = resolve(__dirname, '..');
const OUT = join(ROOT, 'src', 'data');

const DB_PATH = process.argv[2]
  || process.env.CALIBRE_DB_PATH
  || '/srv/calibre/metadata.db';

const APP_DB_PATH = process.env.APP_DB_PATH
  || '/srv/calibre/app.db';

const SITE = 'https://pustaka.taratsa.id';

const madeDirs = new Set();

async function writeJson(relPath, data) {
  const full = join(OUT, relPath);
  const directory = dirname(full);
  if (!madeDirs.has(directory)) {
    await mkdir(directory, { recursive: true });
    madeDirs.add(directory);
  }
  // Minified on purpose: pretty-printing put every number on its own line, so a reseed changed ~50k lines
  // and made omp's commit.draft() line attribution run for 5-15 minutes (see AGENTS.md).
  const text = JSON.stringify(data);
  // Unchanged output is left alone: a reseed rewrote ~29,600 per-book files of which 29,613 were byte-identical,
  // and a rewritten file moves its mtime for nothing (disk writes, backups, watchers).
  try {
    if ((await readFile(full, 'utf8')) === text) return;
  } catch (error) {
    if (error.code !== 'ENOENT') throw error;
  }
  // The running site now reads this directory through a bind mount, so a reader must never see a half-written file:
  // write beside it and rename (atomic on one filesystem).
  const temporary = `${full}.${process.pid}.tmp`;
  await writeFile(temporary, text, 'utf8');
  await rename(temporary, full);
}

/**
 * Run `worker` over every item with at most `limit` in flight. A reseed writes ~28k small JSON files and inspects
 * ~30k OCR cache heads; sequential awaits spent minutes waiting on one syscall at a time on the overlay filesystem.
 */
async function mapLimit(items, limit, worker) {
  const results = new Array(items.length);
  let next = 0;
  const runners = Array.from({ length: Math.min(limit, items.length) }, async () => {
    while (true) {
      const index = next++;
      if (index >= items.length) return;
      results[index] = await worker(items[index], index);
    }
  });
  await Promise.all(runners);
  return results;
}

async function readJsonIfExists(relPath, fallback) {
  try {
    return JSON.parse(await readFile(join(OUT, relPath), 'utf8'));
  } catch (error) {
    if (error.code === 'ENOENT') return fallback;
    throw error;
  }
}

// Cached OCR/extracted-text documents (written by Rust's OCR job). Only a book whose document is cached and
// current renders an indexable /read/<id>/ocr/<format>/ page; the rest show a "not processed" page marked noindex.
const OCR_CACHE_DIR = process.env.OCR_CACHE_DIR || '/config/ocr-cache/results';
const OCR_CACHE_HEAD_BYTES = 16384;
// Parallelism for the per-book JSON writes and the OCR cache scan; the filesystem is the bottleneck, not the CPU.
const SEED_WRITE_CONCURRENCY = 16;
const SEED_WRITE_BATCH = 256;
const OCR_SCAN_CONCURRENCY = 32;

function ocrCacheVersion() {
  // Keep this in sync with rust/backend/src/ocr_status.rs CACHE_VERSION. It is a cache-key contract, not a runtime setting.
  return 6;
}

/**
 * Per format, the books with a ready cache entry of the current CACHE_VERSION whose file name and size still match
 * the library, each mapped to the UTC date (YYYY-MM-DD) its text was last written (the cache file's mtime: entries are
 * replaced atomically, so it moves only when the text itself changes). The sitemap needs that date for `<lastmod>` of
 * /read/<id>/ocr/<format>/, whose content is that text and not the book's metadata.
 * Reads only the head of each cache file (`{"request": {...}, "result": {"status": ...`). A file is `<name>.json.zst`
 * (zstd, how the backend stores it since 2026-12-18, see rust/backend/src/ocr_cache.rs) or a plain `<name>.json` an
 * older build wrote; a name that exists in both forms counts once. A zstd frame cannot be read partially, so the
 * whole file is decompressed (0.15 ms each, ~5 s for the library) and only its head is looked at.
 * Returns null when the cache directory is absent so a stale manifest is kept instead of emptied.
 */
export async function loadReadyOcr(db, directory = OCR_CACHE_DIR) {
  let files;
  try {
    files = await readdir(directory);
  } catch (error) {
    if (error.code === 'ENOENT') return null;
    throw error;
  }
  const version = ocrCacheVersion();
  const current = new Map();
  for (const row of db.prepare(`SELECT book, upper(format) AS format, name, uncompressed_size AS size FROM data WHERE upper(format) IN ('PDF', 'EPUB')`).all()) {
    current.set(`${row.book}:${row.format}`, row);
  }
  const requestPrefix = '{"request": ';
  const resultMarker = '}, "result": ';
  const ready = { pdf: new Map(), epub: new Map() };
  const logicalNames = new Set(files.filter((file) => file.endsWith('.json.zst') && !file.startsWith('.')).map((file) => file.slice(0, -4)));
  const scanned = await mapLimit(files, OCR_SCAN_CONCURRENCY, async (file) => {
    if (file.startsWith('.')) return null;
    const compressed = file.endsWith('.json.zst');
    if (!compressed && !file.endsWith('.json')) return null;
    // The compressed copy is the current one; a plain file of the same name is a leftover of an interrupted migration.
    if (!compressed && logicalNames.has(file)) return null;
    let head;
    let modified;
    if (compressed) {
      const path = join(directory, file);
      try {
        head = zstdDecompressSync(await readFile(path)).toString('utf8', 0, OCR_CACHE_HEAD_BYTES);
      } catch {
        return null;
      }
      modified = (await stat(path)).mtime.toISOString().slice(0, 10);
    } else {
      const buffer = Buffer.alloc(OCR_CACHE_HEAD_BYTES);
      const handle = await open(join(directory, file), 'r');
      try {
        const { bytesRead } = await handle.read(buffer, 0, buffer.length, 0);
        head = buffer.toString('utf8', 0, bytesRead);
        modified = (await handle.stat()).mtime.toISOString().slice(0, 10);
      } finally {
        await handle.close();
      }
    }
    const end = head.indexOf(resultMarker);
    if (!head.startsWith(requestPrefix) || end < 0) return null;
    if (!head.startsWith('{"status": "ready"', end + resultMarker.length)) return null;
    let request;
    try {
      request = JSON.parse(head.slice(requestPrefix.length, end + 1));
    } catch {
      return null;
    }
    if (request.version !== version) return null;
    const live = current.get(`${request.book_id}:${request.format}`);
    if (!live || live.name !== request.name || Number(live.size) !== request.size) return null;
    return { book: request.book_id, format: String(request.format).toLowerCase(), modified };
  });
  for (const entry of scanned) {
    if (!entry) continue;
    const formatReady = ready[entry.format];
    if (!formatReady) continue;
    const previous = formatReady.get(entry.book);
    if (!previous || entry.modified > previous) formatReady.set(entry.book, entry.modified);
  }
  const toObject = (formatReady) => Object.fromEntries([...formatReady].sort((a, b) => a[0] - b[0]));
  return { pdf: toObject(ready.pdf), epub: toObject(ready.epub) };
}

function cleanAuthorName(name) {
  return (name || '').replace(/\|/g, ', ').trim();
}


function buildSlugMap(allBooks, authorsByBook) {
  const maxBaseLength = 120;
  const entries = allBooks.map(book => {
    const authors = authorsByBook.get(book.id) || [];
    const base = slugBase(`${book.title} ${authors.map(a => a.name).join(' ')}`);
    const shortened = base.slice(0, maxBaseLength).replace(/-+$/, '') || 'book';
    return { book, base, shortened };
  });
  const counts = new Map();
  for (const entry of entries) counts.set(entry.shortened, (counts.get(entry.shortened) || 0) + 1);

  const slugs = new Map();
  for (const { book, base, shortened } of entries) {
    const needsSuffix = /^\d+$/.test(base) || counts.get(shortened) > 1 || base.length > maxBaseLength;
    if (!needsSuffix) {
      slugs.set(book.id, shortened);
      continue;
    }
    const suffix = `-${book.id}`;
    slugs.set(book.id, `${shortened.slice(0, maxBaseLength - suffix.length).replace(/-+$/, '')}${suffix}`);
  }
  return slugs;
}

function buildLegacySlugMap(previousBooks, previousAliases, currentBooks) {
  const currentIds = new Set(currentBooks.map((book) => book.id));
  const currentSlugs = new Set(currentBooks.map((book) => book.slug));
  const aliases = {};

  for (const [slug, bookId] of Object.entries(previousAliases || {})) {
    const id = Number(bookId);
    if (Number.isInteger(id) && currentIds.has(id) && !currentSlugs.has(slug)) aliases[slug] = id;
  }

  const previousSlugsById = new Map(
    (Array.isArray(previousBooks) ? previousBooks : [])
      .filter((book) => Number.isInteger(book.id) && typeof book.slug === 'string')
      .map((book) => [book.id, book.slug]),
  );
  for (const book of currentBooks) {
    const previousSlug = previousSlugsById.get(book.id);
    if (previousSlug && previousSlug !== book.slug && !currentSlugs.has(previousSlug)) {
      aliases[previousSlug] = book.id;
    }
  }
  return aliases;
}

function openDb() {
  return openReadOnly(DB_PATH);
}

/**
 * A read-only SQLite handle. When a WAL exists but its directory is not writable by this user, SQLite cannot open
 * the `-shm` and fails with `SQLITE_CANTOPEN` (or `SQLITE_READONLY_DIRECTORY` on older SQLite); rebuildd and the
 * manual seed run as the repo user while Calibre writes as another one. Copy the database and its WAL to a private
 * snapshot first. Copying the WAL before the database means a checkpoint between the two copies leaves the database
 * no older than the WAL, and SQLite's WAL salts/checksums ignore frames from an earlier generation.
 */
function snapshotReadOnly(path) {
  const directory = mkdtempSync(join(tmpdir(), 'pustaka-seed-'));
  process.once('exit', () => rmSync(directory, { recursive: true, force: true }));
  const snapshot = join(directory, 'snapshot.db');
  // WAL first: a checkpoint between the two copies then leaves the database no older than the WAL, and SQLite's WAL
  // salts ignore frames from an earlier generation.
  if (existsSync(`${path}-wal`)) copyFileSync(`${path}-wal`, `${snapshot}-wal`);
  copyFileSync(path, snapshot);
  const db = new Database(snapshot, { readonly: true, create: false });
  db.prepare('SELECT 1').get();
  db.exec('PRAGMA query_only = 1');
  return db;
}

function openReadOnly(path) {
  // A WAL database needs to create/write its `-shm` in the database directory. rebuildd and a manual seed run as the
  // repo user while Calibre writes as another one, so a directory we cannot write always gets a private snapshot
  // (Bun opens eagerly, so a failed live open is caught here and retried on a private snapshot).
  let writable = true;
  try {
    accessSync(dirname(path), fsConstants.W_OK);
  } catch {
    writable = false;
  }
  if (!writable) return snapshotReadOnly(path);
  let db;
  try {
    db = new Database(path, { readonly: true, create: false });
    db.prepare('SELECT 1').get();
    db.exec('PRAGMA query_only = 1');
    return db;
  } catch (error) {
    try {
      db?.close();
    } catch {}
    if (!['SQLITE_READONLY_DIRECTORY', 'SQLITE_CANTOPEN', 'SQLITE_READONLY'].includes(error.code)) throw error;
    return snapshotReadOnly(path);
  }
}

// Text profiles written next to the corpus statistics by `build_corpus` in rust/backend/src/analysis_job.rs:
// book_text.json ({books: {id: {words, longer_than, top, distinct, phrases, similar, sentiment}}}) and
// author_text.json ({authors: {id: {books, cloud}}}). Read the supported version window from the writer's constants:
// v13 remains usable without v14's optional book fields (e.g. spelling); incompatible older and future files are ignored.
export async function loadAnalysis(file, key, what, directory = join(OCR_CACHE_DIR, '..', 'analysis')) {
  const none = new Map();
  const source = readFileSync(join(ROOT, '..', 'rust', 'taratsa_text', 'src', 'constants.rs'), 'utf8');
  const version = Number(source.match(/pub const ANALYSIS_VERSION: u32 = (\d+);/)?.[1]);
  const minimum = Number(source.match(/pub const MIN_SUPPORTED_ANALYSIS_VERSION: u32 = (\d+);/)?.[1]);
  let payload;
  try {
    payload = JSON.parse(await readFile(join(directory, file), 'utf8'));
  } catch (error) {
    if (error.code === 'ENOENT') {
      console.warn(`[seed] ${file} not found; ${what}`);
      return none;
    }
    throw error;
  }
  if (!Number.isInteger(payload.version) || !(payload.version >= minimum && payload.version <= version)) {
    console.warn(`[seed] ${file} is version ${payload.version}, expected ${minimum}..${version}; ${what}`);
    return none;
  }
  return new Map(Object.entries(payload[key]).map(([id, profile]) => [Number(id), profile]));
}

// Sentence-level tone from the transformer classifier (rust/taratsa_text/src/tone.rs): sentiment_sentences.json
// ({books: {id: {score, positive_share, sentences}}}). Its own version counter (SENTENCE_TONE_VERSION in
// rust/taratsa_text/src/constants.rs) because it changes on a different schedule than the corpus: a new model or
// calibration.
async function loadSentenceTone() {
  const none = new Map();
  const source = readFileSync(join(ROOT, '..', 'rust', 'taratsa_text', 'src', 'constants.rs'), 'utf8');
  const version = Number(source.match(/pub const SENTENCE_TONE_VERSION: u32 = (\d+);/)?.[1]);
  let payload;
  try {
    payload = JSON.parse(await readFile(join(OCR_CACHE_DIR, '..', 'analysis', 'sentiment_sentences.json'), 'utf8'));
  } catch (error) {
    if (error.code === 'ENOENT') {
      console.warn('[seed] sentiment_sentences.json not found; book pages get no sentence tone');
      return none;
    }
    throw error;
  }
  if (payload.version !== version) {
    console.warn(`[seed] sentiment_sentences.json is version ${payload.version}, expected ${version}; no sentence tone`);
    return none;
  }
  return new Map(Object.entries(payload.books).map(([id, tone]) => [Number(id), tone]));
}

async function loadEntityAttempts() {
  let text;
  try {
    text = await readFile(join(OCR_CACHE_DIR, '..', 'analysis', 'entity_attempts.jsonl'), 'utf8');
  } catch (error) {
    if (error.code === 'ENOENT') return null;
    throw error;
  }
  const attempts = [];
  for (const line of text.split('\n')) {
    if (!line.trim()) continue;
    let attempt;
    try {
      attempt = JSON.parse(line);
    } catch {
      continue;
    }
    if (attempt && typeof attempt === 'object' && Number.isFinite(attempt.book)) attempts.push(attempt);
  }
  return attempts;
}

// Entity mentions are built independently of the corpus and may cover only part of the library.
async function loadEntities() {
  const source = readFileSync(join(ROOT, '..', 'rust', 'taratsa_text', 'src', 'constants.rs'), 'utf8');
  const version = Number(source.match(/pub const ENTITY_VERSION: u32 = (\d+);/)?.[1]);
  let payload;
  try {
    payload = JSON.parse(await readFile(join(OCR_CACHE_DIR, '..', 'analysis', 'entities.json'), 'utf8'));
  } catch (error) {
    if (error.code === 'ENOENT') return { books: new Map(), version, builtAt: null };
    throw error;
  }
  if (!storeIsUsable(payload.version, version)) {
    console.warn(
      `[seed] entities.json is version ${payload.version}, this seed understands up to ${version}; no entities`,
    );
    return { books: new Map(), version, builtAt: null };
  }
  if (payload.version < version) {
    console.warn(
      `[seed] entities.json is version ${payload.version}, expected ${version}; showing it, new categories stay empty until the entity job rebuilds the store`,
    );
  }
  return {
    books: new Map(Object.entries(payload.books).map(([id, entities]) => [Number(id), entities])),
    version: payload.version,
    builtAt: payload.built_at ?? null,
  };
}

async function loadBooks(db, bookText, sentenceTone, entities) {
  const stmt = db.prepare(`
    SELECT
      b.id            AS id,
      b.title         AS title,
      b.path          AS path,
      b.uuid          AS uuid,
      b.pubdate       AS pubdate,
      b.timestamp     AS timestamp,
      b.last_modified AS last_modified,
      b.sort          AS title_sort,
      b.series_index  AS series_index,
      b.has_cover     AS has_cover
    FROM books b
    ORDER BY b.timestamp DESC
  `);
  const books = stmt.all();
  let pending = [];

  const authorsStmt = db.prepare(`
    SELECT bal.book AS book_id, a.id AS id, a.name AS name, a.sort AS sort
    FROM books_authors_link bal
    JOIN authors a ON a.id = bal.author
    ORDER BY bal.book, a.sort
  `);
  const authorsByBook = new Map();
  for (const row of authorsStmt.all()) {
    if (!authorsByBook.has(row.book_id)) authorsByBook.set(row.book_id, []);
    authorsByBook.get(row.book_id).push({
      id: row.id,
      name: cleanAuthorName(row.name),
      sort: row.sort,
    });
  }

  const tagsStmt = db.prepare(`
    SELECT btl.book AS book_id, t.id AS id, t.name AS name
    FROM books_tags_link btl
    JOIN tags t ON t.id = btl.tag
    ORDER BY t.name
  `);
  const tagsByBook = new Map();
  for (const row of tagsStmt.all()) {
    if (!row.name || row.name === '[]') continue;
    if (!tagsByBook.has(row.book_id)) tagsByBook.set(row.book_id, []);
    tagsByBook.get(row.book_id).push({ id: row.id, name: row.name });
  }

  const seriesStmt = db.prepare(`
    SELECT bsl.book AS book_id, s.id AS id, s.name AS name
    FROM books_series_link bsl
    JOIN series s ON s.id = bsl.series
  `);
  const seriesByBook = new Map();
  for (const row of seriesStmt.all()) {
    if (!seriesByBook.has(row.book_id)) seriesByBook.set(row.book_id, []);
    seriesByBook.get(row.book_id).push({
      id: row.id,
      name: row.name,
      series_index: row.series_index,
    });
  }

  const publishersStmt = db.prepare(`
    SELECT bpl.book AS book_id, p.id AS id, p.name AS name
    FROM books_publishers_link bpl
    JOIN publishers p ON p.id = bpl.publisher
  `);
  const publishersByBook = new Map();
  for (const row of publishersStmt.all()) {
    if (!publishersByBook.has(row.book_id)) publishersByBook.set(row.book_id, []);
    publishersByBook.get(row.book_id).push({ id: row.id, name: row.name });
  }

  const languagesStmt = db.prepare(`
    SELECT bll.book AS book_id, l.id AS code, l.lang_code AS lang_code
    FROM books_languages_link bll
    JOIN languages l ON l.id = bll.lang_code
  `);
  const languagesByBook = new Map();
  for (const row of languagesStmt.all()) {
    const code = row.lang_code || row.code;
    if (!code) continue;
    if (!languagesByBook.has(row.book_id)) languagesByBook.set(row.book_id, []);
    languagesByBook.get(row.book_id).push(code);
  }

  const identifiersStmt = db.prepare(`
    SELECT id.book AS book_id, id.type AS type, id.val AS value
    FROM identifiers id
  `);
  const identifiersByBook = new Map();
  for (const row of identifiersStmt.all()) {
    if (!identifiersByBook.has(row.book_id)) identifiersByBook.set(row.book_id, []);
    identifiersByBook.get(row.book_id).push({ type: row.type, value: row.value });
  }

  const commentsStmt = db.prepare(`SELECT book, text FROM comments`);
  const commentsByBook = new Map();
  for (const row of commentsStmt.all()) {
    commentsByBook.set(row.book, row.text);
  }

  const dataStmt = db.prepare(`
    SELECT book, format, uncompressed_size, name
    FROM data
  `);
  const dataByBook = new Map();
  for (const row of dataStmt.all()) {
    if (!dataByBook.has(row.book)) dataByBook.set(row.book, []);
    dataByBook.get(row.book).push({
      format: (row.format || '').toLowerCase(),
      size: row.uncompressed_size,
      name: row.name,
    });
  }

  const ratingsStmt = db.prepare(`
    SELECT rl.book AS book_id, ROUND(AVG(r.rating), 1) AS avg_rating, COUNT(*) AS count
    FROM books_ratings_link rl
    JOIN ratings r ON r.id = rl.rating
    GROUP BY rl.book
  `);
  const ratingsByBook = new Map();
  for (const row of ratingsStmt.all()) {
    ratingsByBook.set(row.book_id, { avg: row.avg_rating, count: row.count });
  }

  const index = [];
  const slugMap = buildSlugMap(books, authorsByBook);
  function coverVersion(book) {
    const ts = book.last_modified || book.timestamp;
    if (ts) {
      const d = new Date(String(ts));
      if (!isNaN(d.getTime())) return Math.floor(d.getTime() / 1000);
    }
    return book.id;
  }

  for (const book of books) {
    const authors = authorsByBook.get(book.id) || [];
    const tags = tagsByBook.get(book.id) || [];
    const series = seriesByBook.get(book.id) || [];
    const publishers = publishersByBook.get(book.id) || [];
    const langCodes = languagesByBook.get(book.id) || [];
    const identifiers = identifiersByBook.get(book.id) || [];
    const formats = dataByBook.get(book.id) || [];
    const rating = ratingsByBook.get(book.id) || null;
    const comment = commentsByBook.get(book.id) || null;

    const seriesIndex = book.series_index || (series[0] && series[0].series_index) || null;
    const slug = slugMap.get(book.id);

    const pubdateStr = book.pubdate ? String(book.pubdate).slice(0, 10) : null;
    const cleanPubdate = pubdateStr && pubdateStr !== '0101-01-01' ? pubdateStr : null;
    const summary = {
      id: book.id,
      title: book.title.trim(),
      slug,
      authors: authors.map(a => ({ id: a.id, name: a.name })),
      tags: tags.map(t => t.name),
      publisher: publishers[0] ? { id: publishers[0].id, name: publishers[0].name } : null,
      publishers: publishers,
      languages: langCodes,
      pubdate: cleanPubdate,
      timestamp: book.timestamp ? String(book.timestamp) : null,
      last_modified: book.last_modified ? String(book.last_modified) : null,
      series: series[0] ? { id: series[0].id, name: series[0].name, index: seriesIndex } : null,
      identifiers: identifiers,
      formats: [...new Set(formats.map(f => f.format))].filter(Boolean),
      // Books without a cover are served a generated title/publisher card by Flask (rust/backend/src/cover_render.rs) from the
      // same URLs, so every book has a /cover_thumb and /cover URL.
      cover_url: `/cover_thumb/${book.id}?v=${coverVersion(book)}`,
      cover_og_url: `/cover/${book.id}/og?v=${coverVersion(book)}`,
      // True only for a real cover file; false means Flask serves the generated text card. The sitemap lists images
      // for real covers only (Google advises against indexing generic or text-only images).
      has_cover: book.has_cover === 1,
      rating: rating,
    };

    const detail = {
      ...summary,
      comment,
      data: formats.map(f => ({ format: f.format, size: f.size, name: f.name })),
      ...((bookText.has(book.id) || sentenceTone.has(book.id) || entities.has(book.id))
        ? {
            text: {
              ...(bookText.get(book.id) ?? {}),
              ...(sentenceTone.has(book.id) ? { tone: sentenceTone.get(book.id) } : {}),
              ...(entities.has(book.id) ? { entities: entities.get(book.id) } : {}),
            },
          }
        : {}),
    };

    index.push(summary);
    pending.push([book.id, detail]);
    if (pending.length >= SEED_WRITE_BATCH) {
      const batch = pending;
      pending = [];
      await mapLimit(batch, SEED_WRITE_CONCURRENCY, ([id, value]) => writeJson(`books/${id}.json`, value));
    }
  }
  await mapLimit(pending, SEED_WRITE_CONCURRENCY, ([id, value]) => writeJson(`books/${id}.json`, value));

  return index;
}

function groupBy(db, tableSql, key) {
  const rows = db.prepare(tableSql).all();
  const map = new Map();
  for (const row of rows) {
    const k = row[key];
    if (!map.has(k)) map.set(k, []);
    map.get(k).push(row);
  }
  return map;
}

async function main() {
  console.log(`[seed] reading ${DB_PATH}`);
  const previousBooks = await readJsonIfExists('books.json', []);
  const previousAliases = await readJsonIfExists('legacy-book-slugs.json', {});
  const db = openDb();
  try {
    const bookText = await loadAnalysis('book_text.json', 'books', 'book pages get no text profile');
    const sentenceTone = await loadSentenceTone();
    const entityStore = await loadEntities();
    const entities = entityStore.books;
    const index = await loadBooks(db, bookText, sentenceTone, entities);
    await writeJson('books.json', index);
    console.log(`[seed] wrote ${index.length} books`);
    // Homepage ranking of names. A store that is missing or of another version gives no new ranking, and the previous
    // file stays (like ocr-ready.json): the section keeps showing the last good data until the job rebuilds the store.
    if (entities.size > 0) {
      const { index: entityIndex, pages: entityPages } = buildEntityIndex(entities, {
        version: entityStore.version,
        builtAt: entityStore.builtAt,
      });
      await writeJson('entity-index.json', entityIndex);
      await writeJson('entity-pages.json', entityPages);
      const related = buildEntityRelated(entities, entityPages);
      await writeJson('entity-related.json', related);
      console.log(`[seed] wrote related entities for ${Object.keys(related).length} name pages`);
      console.log(
        `[seed] wrote entity ranking from ${entities.size} books (${Object.keys(entityPages).length} name pages)`,
      );
    } else {
      console.warn('[seed] no matching entity store; kept the existing entity-index.json, entity-pages.json and entity-related.json');
    }
    if (bookText.size || sentenceTone.size || entities.size) {
      const analytics = buildCollectionAnalytics({ books: index, bookText, sentenceTone, entities, entityStore, attempts: await loadEntityAttempts() });
      await writeJson('collection-analytics.json', analytics);
      console.log(`[seed] wrote collection analytics for ${index.length} books`);
    } else {
      console.warn('[seed] no matching analysis stores; kept the existing collection-analytics.json');
    }
    const readyOcr = await loadReadyOcr(db);
    if (readyOcr) {
      await writeJson('ocr-ready.json', readyOcr);
      console.log(`[seed] wrote OCR manifest (${Object.keys(readyOcr.pdf).length} pdf, ${Object.keys(readyOcr.epub).length} epub)`);
    } else {
      console.warn(`[seed] OCR cache dir ${OCR_CACHE_DIR} not found; kept existing ocr-ready.json`);
    }
    await writeJson('book-slugs.json', Object.fromEntries(index.map(book => [book.id, book.slug])));
    console.log(`[seed] wrote ${index.length} book slugs`);
    await writeJson('legacy-book-slugs.json', buildLegacySlugMap(previousBooks, previousAliases, index));
    const authorsAll = db.prepare(`SELECT id, name, sort FROM authors ORDER BY name`).all();
    const authorsClean = authorsAll.map(a => ({
      id: a.id,
      name: cleanAuthorName(a.name),
      sort: a.sort,
    }));
    await writeJson('authors.json', authorsClean);
    console.log(`[seed] wrote ${authorsClean.length} authors`);
    // Word clouds of the author pages: only authors that have one (see AUTHOR_MIN_BOOKS in rust/taratsa_text/src/constants.rs).
    const authorText = await loadAnalysis('author_text.json', 'authors', 'author pages get no word cloud');
    await writeJson('author-text.json', Object.fromEntries(authorText));
    console.log(`[seed] wrote ${authorText.size} author word clouds`);

    const seriesAll = db.prepare(`SELECT id, name, sort FROM series ORDER BY name`).all();
    await writeJson('series.json', seriesAll);
    console.log(`[seed] wrote ${seriesAll.length} series`);

    const publishersAll = db.prepare(`SELECT id, name, sort FROM publishers ORDER BY name`).all();
    await writeJson('publishers.json', publishersAll);
    console.log(`[seed] wrote ${publishersAll.length} publishers`);

    const categoriesAll = db.prepare(`SELECT id, name FROM tags WHERE name != '' AND name != '[]' ORDER BY name`).all();
    await writeJson('categories.json', categoriesAll);
    console.log(`[seed] wrote ${categoriesAll.length} categories (tags)`);

    const languagesAll = db.prepare(`SELECT id, lang_code FROM languages ORDER BY lang_code`).all();
    await writeJson('languages.json', languagesAll);
    console.log(`[seed] wrote ${languagesAll.length} languages`);

    await writeJson('formats.json', [
      { key: 'pdf', label: 'PDF' },
      { key: 'epub', label: 'EPUB' },
      { key: 'mobi', label: 'MOBI' },
      { key: 'azw3', label: 'AZW3' },
      { key: 'cbr', label: 'CBR' },
      { key: 'cbz', label: 'CBZ' },
      { key: 'djvu', label: 'DJVU' },
      { key: 'txt', label: 'TXT' },
      { key: 'mp3', label: 'MP3' },
    ]);

    const ratingsStmt = db.prepare(`
      SELECT r.id AS id, r.rating AS rating, COUNT(rl.book) AS count
      FROM ratings r
      LEFT JOIN books_ratings_link rl ON rl.rating = r.id
      GROUP BY r.id
      ORDER BY r.rating DESC
    `);
    await writeJson('ratings.json', ratingsStmt.all());
    console.log('[seed] wrote ratings');

    // Public shelves live in app.db (SQLAlchemy), not metadata.db.
    const exists = await import('node:fs').then(m => m.existsSync(APP_DB_PATH));
    if (exists) {
      const appDb = openReadOnly(APP_DB_PATH);
      try {
        const shelfRows = appDb.prepare(`SELECT id, name FROM shelf WHERE is_public = 1 ORDER BY name`).all();
        const shelfBooks = appDb.prepare(`
          SELECT bsl.shelf AS shelf_id, bsl.book_id AS book_id, bsl."order" AS ord
          FROM book_shelf_link bsl
          JOIN shelf s ON s.id = bsl.shelf
          WHERE s.is_public = 1
          ORDER BY bsl.shelf, bsl."order"
        `).all();

        const shelfMap = new Map();
        for (const s of shelfRows) shelfMap.set(s.id, { ...s, book_ids: [] });
        for (const row of shelfBooks) {
          if (shelfMap.has(row.shelf_id)) shelfMap.get(row.shelf_id).book_ids.push(row.book_id);
        }

        const shelves = [...shelfMap.values()];
        await writeJson('shelves.json', shelves);
        console.log(`[seed] wrote ${shelves.length} public shelves`);
        // Most downloaded books (Buku Terpopuler). Rows whose book no longer
        // exists in metadata.db are dropped so public popularity stays truthful.
        const validBookIds = new Set(index.map(b => b.id));
        const popularRows = appDb.prepare(`
          SELECT book_id, SUM(COALESCE(hit_count, 1)) AS total_downloads
          FROM downloads
          GROUP BY book_id
          ORDER BY total_downloads DESC, book_id ASC
        `).all().filter(row => validBookIds.has(row.book_id));
        await writeJson('popular.json', popularRows);
        console.log(`[seed] wrote ${popularRows.length} popular books`);

        // Canonical file URLs for the sitemap: the stable, version-free shape the Rust backend serves and declares
        // canonical for both itself and the signed download URLs. `lastmod` is the book row's timestamp.
        const fileRows = db.prepare(`
          SELECT d.book AS id, lower(d.format) AS format, b.last_modified AS modified
          FROM data d
          JOIN books b ON b.id = d.book
          WHERE lower(d.format) IN ('pdf', 'epub')
        `).all();
        const fileCanonicals = [];
        for (const row of fileRows) {
          if (!validBookIds.has(row.id)) continue;
          fileCanonicals.push({
            url: `/files/${row.id}/${row.format}`,
            lastmod: row.modified.slice(0, 10),
          });
        }
        await writeJson('file-urls.json', fileCanonicals);
        console.log(`[seed] wrote ${fileCanonicals.length} canonical file URLs`);
      } finally {
        appDb.close();
      }
    } else {
      await writeJson('shelves.json', []);
      await writeJson('popular.json', []);
      await writeJson('file-urls.json', []);
      console.log('[seed] no app.db — wrote empty shelves, popular.json and file-urls.json');
    }
  } finally {
    db.close();
  }
  await seedClippings(process.env.CLIPPINGS_DIR || '/config/clippings');
}

if (import.meta.main) {
  main().catch(err => {
    console.error('[seed] failed:', err);
    process.exit(1);
  });
}
