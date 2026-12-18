#!/usr/bin/env node
/**
 * Library-wide entity ranking and the per-name pages.
 *
 * Input: the per-book records of analysis/entities.json, each a list of `[name, mention count]` per category
 * (`person`, `location`, `organization`, `event`, `law`, `year`; see rust/backend/src/entity_job.rs). A store written
 * before ENTITY_VERSION 5 has only the first three.
 *
 * Outputs (both written by seed.mjs through buildEntityIndex):
 *   src/data/entity-index.json  { books, version, built_at, person: [[name, mentions, books, slug], ...], ... }
 *   src/data/entity-pages.json  { "<category>/<slug>": { name, mentions, books: [[book id, mentions], ...] } }
 *
 * `mentions` is the sum of the per-book counts (mentions in each book's whole text as the model read it, so it can differ
 * from a plain string count: OCR damage, spelling variants). `books` is how many books list the name. Names are merged ignoring case and
 * surrounding white space only: spelling variants ("Sukarno", "Soekarno") stay separate rows, because folding them
 * would need the reference spelling the Rust job already applied. Years rank like the rest; the page sorts them.
 *
 * A name the index leaves out (fewer than ENTITY_MIN_BOOKS books) has no page either, so a book-page link always has a
 * target. The pages file covers every name with a page, not only the ten per category the homepage shows.
 *
 * seed.mjs calls buildEntityIndex() with the version-checked store. Run directly to rebuild both files from any
 * store:  node scripts/entity-index.mjs [path/to/entities.json]
 */

import { mkdir, readFile, writeFile } from 'node:fs/promises';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { slugBase } from './slug.mjs';

export const CATEGORIES = ['person', 'organization', 'location', 'event', 'law', 'year'];
/** Rows kept per category in `entity-index.json`. */
export const ENTITY_TOP = 10;
/** A name must be listed by this many books: one OCR-heavy book about a single person must not top the library. */
export const ENTITY_MIN_BOOKS = 2;

/**
 * Whether a store of `storeVersion` may be shown for `expected` (the current `ENTITY_VERSION`). An older store is
 * used and its missing categories stay empty: bumping the version must not blank the entity lists on book pages for
 * the days a full re-extraction takes. A newer store is unknown to this code and is refused.
 */
export function storeIsUsable(storeVersion, expected) {
  return Number.isInteger(storeVersion) && storeVersion >= 1 && storeVersion <= expected;
}

/**
 * @param {Map<number, Record<string, [string, number][]>>} entities book id -> record
 * @param {{top?: number, minBooks?: number, version?: number|null, builtAt?: string|null}} [options]
 * @returns {{
 *   index: {books: number, version: number|null, built_at: string|null} & Record<string, [string, number, number, string][]>,
 *   pages: Record<string, {name: string, mentions: number, books: [number, number][]}>,
 * }}
 */
export function buildEntityIndex(
  entities,
  { top = ENTITY_TOP, minBooks = ENTITY_MIN_BOOKS, version = null, builtAt = null } = {},
) {
  const index = { books: entities.size, version, built_at: builtAt };
  /** `<category>/<slug>`: every name a book page can link to. */
  const pages = {};
  for (const category of CATEGORIES) {
    /** @type {Map<string, {mentions: number, books: Map<number, number>, variants: Map<string, {mentions: number, books: number}>}>} */
    const names = new Map();
    for (const [bookId, record] of entities) {
      const seen = new Set();
      const seenVariants = new Set();
      for (const row of record?.[category] ?? []) {
        const name = String(row?.[0] ?? '').trim();
        const count = Number(row?.[1]);
        if (!name || !Number.isFinite(count) || count <= 0) continue;
        const key = name.toLowerCase();
        let total = names.get(key);
        if (!total) {
          total = { mentions: 0, books: new Map(), variants: new Map() };
          names.set(key, total);
        }
        total.mentions += count;
        if (!seen.has(key)) {
          seen.add(key);
          total.books.set(bookId, count);
        }
        const variant = total.variants.get(name) ?? { mentions: 0, books: 0 };
        variant.mentions += count;
        if (!seenVariants.has(name)) {
          seenVariants.add(name);
          variant.books += 1;
        }
        total.variants.set(name, variant);
      }
    }
    const rows = [...names.values()]
      .filter((total) => total.books.size >= minBooks)
      .map((total) => ({ ...total, best: preferredDisplay(total.variants), slug: '' }))
      .sort(
        (a, b) =>
          b.mentions - a.mentions ||
          b.books.size - a.books.size ||
          (a.best < b.best ? -1 : a.best > b.best ? 1 : 0),
      );
    // Slugs are assigned in rank order, so they never depend on map order; collisions get -2, -3.
    const taken = new Set();
    for (const row of rows) {
      const base = slugBase(row.best, 'entitas');
      let slug = base;
      for (let n = 2; taken.has(slug); n += 1) slug = `${base}-${n}`;
      taken.add(slug);
      row.slug = slug;
      pages[`${category}/${slug}`] = {
        name: row.best,
        mentions: row.mentions,
        books: [...row.books.entries()].sort((a, b) => b[1] - a[1] || a[0] - b[0]),
      };
    }
    index[category] = rows.slice(0, top).map((row) => [row.best, row.mentions, row.books.size, row.slug]);
  }
  return { index, pages };
}

export const RELATED_TOP_PER_CATEGORY = 200;
export const RELATED_MIN_BOOKS = 2;

/** Keep bounded co-occurrence edges pointing to the most widely covered names. */
export function buildEntityRelated(entities, pages, { topPerCategory = RELATED_TOP_PER_CATEGORY, minBooks = RELATED_MIN_BOOKS, limit = 8 } = {}) {
  const lookup = new Map();
  const candidates = new Set();
  const metadata = new Map();
  for (const [key, page] of Object.entries(pages)) {
    const slash = key.indexOf('/');
    const category = key.slice(0, slash);
    metadata.set(key, { category, slug: key.slice(slash + 1), ...page });
    lookup.set(`${category}/${page.name.trim().toLowerCase()}`, key);
  }
  for (const category of CATEGORIES) {
    const ranked = [...metadata].filter(([, page]) => page.category === category).sort((a, b) => b[1].books.length - a[1].books.length || b[1].mentions - a[1].mentions || a[1].name.localeCompare(b[1].name, 'id'));
    for (const [key] of ranked.slice(0, topPerCategory)) candidates.add(key);
  }
  const edges = new Map();
  for (const record of entities.values()) {
    const present = new Set();
    for (const category of CATEGORIES) {
      for (const [name] of record[category] ?? []) {
        const key = lookup.get(`${category}/${name.trim().toLowerCase()}`);
        if (key) present.add(key);
      }
    }
    for (const target of present) {
      if (!candidates.has(target)) continue;
      for (const source of present) {
        if (source === target) continue;
        let neighbors = edges.get(source);
        if (!neighbors) {
          neighbors = new Map();
          edges.set(source, neighbors);
        }
        neighbors.set(target, (neighbors.get(target) ?? 0) + 1);
      }
    }
  }
  const related = {};
  for (const source of [...edges.keys()].sort()) {
    const rows = [...edges.get(source)].filter(([, count]) => count >= minBooks).map(([target, count]) => {
      const page = metadata.get(target);
      return [page.category, page.slug, page.name, count];
    }).sort((a, b) => b[3] - a[3] || CATEGORIES.indexOf(a[0]) - CATEGORIES.indexOf(b[0]) || a[2].localeCompare(b[2], 'id')).slice(0, limit);
    if (rows.length) related[source] = rows;
  }
  return related;
}

/**
 * The spelling to show for one merged name: the variant with the most mentions across the processed books, then a
 * capitalised one (the model emits both "Revolusi Indonesia" and "revolusi Indonesia"; the lowercase form must not
 * head a table), then more books, then alphabetical so the result never depends on file order.
 */
function preferredDisplay(variants) {
  const capitalised = (name) => (/^\p{Lu}/u.test(name) ? 1 : 0);
  return [...variants.entries()].sort(
    (a, b) =>
      b[1].mentions - a[1].mentions ||
      capitalised(b[0]) - capitalised(a[0]) ||
      b[1].books - a[1].books ||
      (a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0),
  )[0][0];
}

async function main() {
  const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
  const source = process.argv[2];
  if (!source) {
    console.error('usage: node scripts/entity-index.mjs <entities.json>');
    process.exit(2);
  }
  const payload = JSON.parse(await readFile(source, 'utf8'));
  const entities = new Map(Object.entries(payload.books).map(([id, record]) => [Number(id), record]));
  const { index, pages } = buildEntityIndex(entities, {
    version: payload.version ?? null,
    builtAt: payload.built_at ?? null,
  });
  for (const [name, data] of [
    ['entity-index.json', index],
    ['entity-pages.json', pages],
  ]) {
    const out = join(root, 'src', 'data', name);
    await mkdir(dirname(out), { recursive: true });
    await writeFile(out, JSON.stringify(data), 'utf8');
    console.log(`[entity-index] ${source} -> ${out}`);
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) await main();
