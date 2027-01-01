// The catalogue search index, held by Luxir instead of this process (an in-process index cost about 250 MB). It is
// built from the very `books.json` objects the pages render, so it cannot drift from them: the collection is named after
// their content, and whichever process first needs a missing one fills it.
import { statSync } from 'node:fs';
import { join } from 'node:path';
import synonymGroups from './search-synonyms.json';
import type { BookSummary } from '~/data/types';

const LUXIR_URL = (process.env.LUXIR_URL || '').replace(/\/$/, '');
const LUXIR_ADMIN_URL = (process.env.LUXIR_ADMIN_URL || LUXIR_URL.replace(/:9400$/, ':9402')).replace(/\/$/, '');
const PREFIX = 'catalog_';
const QUERY_TIMEOUT_MS = 4000;
const BUILD_TIMEOUT_MS = 30_000;
const BATCH = 2000;
/** After a failure the index is left alone for this long, so a Luxir outage does not cost every search a timeout. */
const RETRY_MS = 30_000;

export const CATALOG_FIELDS = ['title', 'authors', 'tags', 'series', 'publisher'] as const;
export type CatalogField = (typeof CATALOG_FIELDS)[number];

const WEIGHTED = ['title^4', 'authors^3', 'tags^2', 'series^2', 'publisher'];
const SYNONYMS = new Map(synonymGroups.flatMap((group) => group.map((word) => [word, group] as const)));

export interface CatalogLookup {
  /** Normalised words: letters and digits only, so they cannot change the query syntax. */
  words: string[];
  /** One field to search; absent means every field, weighted, with typo tolerance and old spellings. */
  field?: CatalogField;
  /** True when one matching word is enough. */
  any?: boolean;
}

export function fieldText(book: BookSummary, field: CatalogField): string {
  switch (field) {
    case 'title': return book.title;
    case 'authors': return (book.authors || []).map((author) => author.name).join(' ');
    case 'tags': return (book.tags || []).join(' ');
    case 'series': return book.series?.name ?? '';
    case 'publisher': return book.publisher?.name ?? '';
  }
}

function document(book: BookSummary): Record<string, unknown> {
  const doc: Record<string, unknown> = { id: String(book.id), book: book.id };
  for (const field of CATALOG_FIELDS) doc[field] = fieldText(book, field);
  return doc;
}

export function catalogQuery({ words, field, any }: CatalogLookup): Record<string, unknown> {
  // Every word also matches as a prefix, so a half-typed name still finds its books.
  const clause = words
    .map((word) => `(${field ? word : (SYNONYMS.get(word)?.join(' | ') ?? word)} | ${word}*)`)
    .join(' ');
  return {
    simple_query: {
      q: clause,
      fields: field ? [field] : WEIGHTED,
      operator: any ? 'or' : 'and',
      // One wrong letter from four letters on, two from eight; field boxes stay exact.
      ...(field ? {} : { typos: [4, 8] }),
    },
  };
}

/** The parts of a Luxir reply read here; the server is ours, so the shape is not re-validated. */
interface LuxirLine {
  found?: number;
  docs?: Array<{ book: number; _score_: number }>;
  error?: { message?: string };
}

async function post(url: string, body: unknown, signal: AbortSignal): Promise<LuxirLine[]> {
  const response = await fetch(url, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body),
    signal,
  });
  // Large results arrive as one JSON object per line.
  const lines = (await response.text()).split('\n').filter(Boolean).map((line) => JSON.parse(line) as LuxirLine);
  if (!response.ok || lines[0]?.error) throw new Error(lines[0]?.error?.message ?? `HTTP ${response.status}`);
  return lines;
}

async function build(books: BookSummary[]): Promise<string> {
  const signal = AbortSignal.timeout(BUILD_TIMEOUT_MS);
  let digest = 0n;
  for (const book of books) digest = Bun.hash.wyhash(JSON.stringify(document(book)), digest);
  // The file time only orders the names, so that the newest can be told from stale ones.
  const written = Math.trunc(statSync(join(process.cwd(), 'src', 'data', 'books.json')).mtimeMs / 1000);
  const name = `${PREFIX}${written}_${digest.toString(16)}`;

  const listed = await fetch(`${LUXIR_ADMIN_URL}/collections`, { signal });
  const { collections } = (await listed.json()) as { collections: string[] };
  const data = `${LUXIR_URL}/collections/${name}`;
  if (collections.includes(name)) {
    const [answer] = await post(`${data}/_search`, { query: { all: true }, limit: 0, count_limit: -1 }, signal);
    if (answer.found === books.length) return name;
  } else {
    const text = { type: 'text', analyzer: { tokenizer: 'unicode_word', filters: ['nfkc_cf', 'fold'] } };
    const fields = Object.fromEntries([...CATALOG_FIELDS.map((field) => [field, text]), ['book', { type: 'int' }]]);
    // Another process may create it between the listing and here; filling it twice is harmless.
    await post(`${LUXIR_ADMIN_URL}/collections/_create`, { name, schema: { fields } }, signal).catch((error) => {
      if (!/exist/i.test(String(error))) throw error;
    });
  }
  for (let start = 0; start < books.length; start += BATCH) {
    await post(`${data}/_update`, { docs: books.slice(start, start + BATCH).map(document) }, signal);
  }
  await post(`${data}/_update`, { commit: {} }, signal);
  // Keep the previous one: the replica being replaced may still be searching it.
  const stale = collections.filter((other) => other.startsWith(PREFIX) && other !== name).sort().slice(0, -1);
  for (const other of stale) await post(`${LUXIR_ADMIN_URL}/collections/_delete`, { name: other }, signal);
  return name;
}

let ready: Promise<string> | null = null;
let failedAt = 0;

/** Book id to relevance score, or null when Luxir cannot answer (the caller then matches by itself). */
export async function catalogScores(
  books: BookSummary[],
  lookup: CatalogLookup,
  signal?: AbortSignal,
): Promise<Map<number, number> | null> {
  if (!LUXIR_URL || Date.now() - failedAt < RETRY_MS) return null;
  try {
    ready ??= build(books);
    const name = await ready;
    const timeout = AbortSignal.timeout(QUERY_TIMEOUT_MS);
    const lines = await post(
      `${LUXIR_URL}/collections/${name}/_search`,
      { query: catalogQuery(lookup), limit: -1, fields: ['book', '_score_'] },
      signal ? AbortSignal.any([signal, timeout]) : timeout,
    );
    const scores = new Map<number, number>();
    for (const line of lines) for (const doc of line.docs ?? []) scores.set(doc.book, doc._score_);
    return scores;
  } catch (error) {
    if (signal?.aborted) throw error;
    console.error(`[catalog] ${error instanceof Error ? error.message : error}`);
    ready = null;
    failedAt = Date.now();
    return null;
  }
}
