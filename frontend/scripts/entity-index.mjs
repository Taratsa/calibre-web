#!/usr/bin/env node
/**
 * Library-wide entity ranking for the homepage section "Tokoh, organisasi, tempat, peristiwa, dan hukum".
 *
 * Input: the per-book records of analysis/entities.json, each a list of `[name, sampled mention count]` per category
 * (`person`, `location`, `organization`, `event`, `law`, `year`; see rust/backend/src/entity_job.rs). A store written
 * before ENTITY_VERSION 5 has only the first three. Output `src/data/entity-index.json`:
 *
 *   { books, version, built_at, person: [[name, mentions, books], ...], organization: [...], location: [...],
 *     event: [...], law: [...], year: [...] }
 *
 * `mentions` is the sum of the per-book sampled counts (up to 120 sentences per book), so it ranks names; it is not a
 * count of occurrences in the texts. `books` is how many books list the name. Names are merged ignoring case and
 * surrounding white space only: spelling variants ("Sukarno", "Soekarno") stay separate rows, because folding them
 * would need the reference spelling the Rust job already applied. Years rank like the rest; the page sorts them.
 *
 * seed.mjs calls buildEntityIndex() with the version-checked store. Run directly to build the file from any store,
 * e.g. an older snapshot:  node scripts/entity-index.mjs [path/to/entities.json]
 */

import { mkdir, readFile, writeFile } from 'node:fs/promises';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

export const CATEGORIES = ['person', 'organization', 'location', 'event', 'law', 'year'];
/** Rows kept per category. */
export const ENTITY_TOP = 10;

/**
 * Whether a store of `storeVersion` may be shown for `expected` (the current `ENTITY_VERSION`). An older store is
 * used and its missing categories stay empty: bumping the version must not blank the entity lists on book pages for
 * the days a full re-extraction takes. A newer store is unknown to this code and is refused.
 */
export function storeIsUsable(storeVersion, expected) {
  return Number.isInteger(storeVersion) && storeVersion >= 1 && storeVersion <= expected;
}
/** A name must be listed by this many books: one OCR-heavy book about a single person must not top the library. */
export const ENTITY_MIN_BOOKS = 2;

/**
 * @param {Map<number, Record<string, [string, number][]>>} entities book id -> record
 * @param {{top?: number, minBooks?: number, version?: number|null, builtAt?: string|null}} [options]
 * @returns {{books: number, version: number|null, built_at: string|null} & Record<string, [string, number, number][]>}
 */
export function buildEntityIndex(
  entities,
  { top = ENTITY_TOP, minBooks = ENTITY_MIN_BOOKS, version = null, builtAt = null } = {},
) {
  const index = { books: entities.size, version, built_at: builtAt };
  for (const category of CATEGORIES) {
    /** @type {Map<string, {mentions: number, books: number, best: string, bestCount: number}>} */
    const names = new Map();
    for (const record of entities.values()) {
      const seen = new Set();
      for (const row of record?.[category] ?? []) {
        const name = String(row?.[0] ?? '').trim();
        const count = Number(row?.[1]);
        if (!name || !Number.isFinite(count) || count <= 0) continue;
        const key = name.toLowerCase();
        let total = names.get(key);
        if (!total) {
          total = { mentions: 0, books: 0, best: name, bestCount: 0 };
          names.set(key, total);
        }
        total.mentions += count;
        if (!seen.has(key)) {
          seen.add(key);
          total.books += 1;
        }
        // The spelling shown is the most mentioned one, so "KONTRAS" and "KontraS" do not depend on file order.
        if (count > total.bestCount || (count === total.bestCount && name < total.best)) {
          total.best = name;
          total.bestCount = count;
        }
      }
    }
    index[category] = [...names.values()]
      .filter((total) => total.books >= minBooks)
      .sort((a, b) => b.mentions - a.mentions || b.books - a.books || (a.best < b.best ? -1 : a.best > b.best ? 1 : 0))
      .slice(0, top)
      .map((total) => [total.best, total.mentions, total.books]);
  }
  return index;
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
  const index = buildEntityIndex(entities, { version: payload.version ?? null, builtAt: payload.built_at ?? null });
  const out = join(root, 'src', 'data', 'entity-index.json');
  await mkdir(dirname(out), { recursive: true });
  await writeFile(out, JSON.stringify(index), 'utf8');
  console.log(`[entity-index] ${source} (store version ${payload.version}, ${entities.size} books) -> ${out}`);
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) await main();
