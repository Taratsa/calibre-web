#!/usr/bin/env bun
/**
 * Library-wide entity ranking and the per-name pages.
 *
 * Input: the per-book records of analysis/entities.json, each a list of `[name, mention count]` per category
 * (`person`, `location`, `organization`, `event`, `law`, `year`; see rust/backend/src/entity_job.rs). A store written
 * before ENTITY_VERSION 5 has only the first three.
 *
 * Outputs (both written by seed.ts through buildEntityIndex):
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
 * seed.ts calls buildEntityIndex() with the version-checked store. Run directly to rebuild both files from any
 * store:  bun scripts/entity-index.ts [path/to/entities.json]
 */

import { chmod, mkdir, readFile, writeFile } from "node:fs/promises";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { slugBase } from "./slug";

export const CATEGORIES = ["person", "organization", "location", "event", "law", "year"] as const;
export type EntityCategory = (typeof CATEGORIES)[number];
export type EntityRows = Iterable<readonly unknown[]>;
export type EntityRecord = Partial<Record<EntityCategory, EntityRows | null | undefined>>;
export type EntityStore = Map<number, EntityRecord | null | undefined>;
export type EntityIndexRow = [name: string, mentions: number, books: number, slug: string];
export type EntityIndex = {
  books: number;
  version: number | null;
  built_at: string | null;
} & Record<EntityCategory, EntityIndexRow[]>;
export interface EntityPage {
  name: string;
  mentions: number;
  books: [bookId: number, mentions: number][];
}
export type EntityPages = Record<string, EntityPage>;
export type EntityRelatedRow = [
  category: EntityCategory,
  slug: string,
  name: string,
  books: number,
];
export type EntityRelated = Record<string, EntityRelatedRow[]>;

export interface EntityIndexOptions {
  top?: number;
  minBooks?: number;
  version?: number | null;
  builtAt?: string | null;
}

export interface EntityRelatedOptions {
  topPerCategory?: number;
  minBooks?: number;
  limit?: number;
}

/** Rows kept per category in `entity-index.json`. */
export const ENTITY_TOP = 10;
/** A name must be listed by this many books: one OCR-heavy book about a single person must not top the library. */
export const ENTITY_MIN_BOOKS = 2;

/**
 * Whether a store of `storeVersion` may be shown for `expected` (the current `ENTITY_VERSION`). An older store is
 * used and its missing categories stay empty: bumping the version must not blank the entity lists on book pages for
 * the days a full re-extraction takes. A newer store is unknown to this code and is refused.
 */
export function storeIsUsable(storeVersion: unknown, expected: number): boolean {
  return (
    Number.isInteger(storeVersion) &&
    typeof storeVersion === "number" &&
    storeVersion >= 1 &&
    storeVersion <= expected
  );
}

export function buildEntityIndex(
  entities: EntityStore,
  {
    top = ENTITY_TOP,
    minBooks = ENTITY_MIN_BOOKS,
    version = null,
    builtAt = null,
  }: EntityIndexOptions = {},
): { index: EntityIndex; pages: EntityPages } {
  const index: { books: number; version: number | null; built_at: string | null } & Partial<
    Record<EntityCategory, EntityIndexRow[]>
  > = {
    books: entities.size,
    version,
    built_at: builtAt,
  };
  /** `<category>/<slug>`: every name a book page can link to. */
  const pages: EntityPages = {};
  for (const category of CATEGORIES) {
    const names = new Map<
      string,
      {
        mentions: number;
        books: Map<number, number>;
        variants: Map<string, { mentions: number; books: number }>;
      }
    >();
    for (const [bookId, record] of entities) {
      const seen = new Set();
      const seenVariants = new Set();
      for (const row of record?.[category] ?? []) {
        const name = String(row?.[0] ?? "").trim();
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
      .map((total) => ({ ...total, best: preferredDisplay(total.variants), slug: "" }))
      .sort(
        (a, b) =>
          b.mentions - a.mentions ||
          b.books.size - a.books.size ||
          (a.best < b.best ? -1 : a.best > b.best ? 1 : 0),
      );
    // Slugs are assigned in rank order, so they never depend on map order; collisions get -2, -3.
    const taken = new Set();
    for (const row of rows) {
      const base = slugBase(row.best, "entitas");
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
    index[category] = rows
      .slice(0, top)
      .map((row) => [row.best, row.mentions, row.books.size, row.slug]);
  }
  return { index: index as EntityIndex, pages };
}

export const RELATED_TOP_PER_CATEGORY = 200;
export const RELATED_MIN_BOOKS = 2;

/** Keep bounded co-occurrence edges pointing to the most widely covered names. */
export function buildEntityRelated(
  entities: EntityStore,
  pages: EntityPages,
  {
    topPerCategory = RELATED_TOP_PER_CATEGORY,
    minBooks = RELATED_MIN_BOOKS,
    limit = 8,
  }: EntityRelatedOptions = {},
): EntityRelated {
  const lookup = new Map<string, string>();
  const candidates = new Set<string>();
  const metadata = new Map<string, EntityPage & { category: EntityCategory; slug: string }>();
  for (const [key, page] of Object.entries(pages)) {
    const slash = key.indexOf("/");
    const category = key.slice(0, slash) as EntityCategory;
    metadata.set(key, { category, slug: key.slice(slash + 1), ...page });
    lookup.set(`${category}/${page.name.trim().toLowerCase()}`, key);
  }
  for (const category of CATEGORIES) {
    const ranked = [...metadata]
      .filter(([, page]) => page.category === category)
      .sort(
        (a, b) =>
          b[1].books.length - a[1].books.length ||
          b[1].mentions - a[1].mentions ||
          a[1].name.localeCompare(b[1].name, "id"),
      );
    for (const [key] of ranked.slice(0, topPerCategory)) candidates.add(key);
  }
  const edges = new Map<string, Map<string, number>>();
  for (const record of entities.values()) {
    if (!record) continue;
    const present = new Set<string>();
    for (const category of CATEGORIES) {
      for (const [nameValue] of record[category] ?? []) {
        const name = nameValue as string;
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
  const related: EntityRelated = {};
  for (const source of [...edges.keys()].sort()) {
    const rows = [...edges.get(source)!.entries()]
      .filter(([, count]) => count >= minBooks)
      .map(([target, count]): EntityRelatedRow => {
        const page = metadata.get(target)!;
        return [page.category, page.slug, page.name, count];
      })
      .sort(
        (a, b) =>
          b[3] - a[3] ||
          CATEGORIES.indexOf(a[0]) - CATEGORIES.indexOf(b[0]) ||
          a[2].localeCompare(b[2], "id"),
      )
      .slice(0, limit);
    if (rows.length) related[source] = rows;
  }
  return related;
}

/**
 * The spelling to show for one merged name: the variant with the most mentions across the processed books, then a
 * capitalised one (the model emits both "Revolusi Indonesia" and "revolusi Indonesia"; the lowercase form must not
 * head a table), then more books, then alphabetical so the result never depends on file order.
 */
function preferredDisplay(variants: Map<string, { mentions: number; books: number }>): string {
  const capitalised = (name: string) => (/^\p{Lu}/u.test(name) ? 1 : 0);
  return [...variants.entries()].sort(
    (a, b) =>
      b[1].mentions - a[1].mentions ||
      capitalised(b[0]) - capitalised(a[0]) ||
      b[1].books - a[1].books ||
      (a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0),
  )[0][0];
}

async function main(): Promise<void> {
  const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
  const source = process.argv[2];
  if (!source) {
    console.error("usage: bun scripts/entity-index.ts <entities.json>");
    process.exit(2);
  }
  const payload: {
    books: Record<string, EntityRecord>;
    version?: number | null;
    built_at?: string | null;
  } = JSON.parse(await readFile(source, "utf8"));
  const entities: EntityStore = new Map(
    Object.entries(payload.books).map(([id, record]): [number, EntityRecord] => [
      Number(id),
      record,
    ]),
  );
  const { index, pages } = buildEntityIndex(entities, {
    version: payload.version ?? null,
    builtAt: payload.built_at ?? null,
  });
  const outputs: [string, EntityIndex | EntityPages][] = [
    ["entity-index.json", index],
    ["entity-pages.json", pages],
  ];
  for (const [name, data] of outputs) {
    const out = join(root, "src", "data", name);
    await mkdir(dirname(out), { recursive: true });
    await writeFile(out, JSON.stringify(data), { encoding: "utf8", mode: 0o644 });
    await chmod(out, 0o644);
    console.log(`[entity-index] ${source} -> ${out}`);
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) await main();
