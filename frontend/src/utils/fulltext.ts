/**
 * Full-text search over the book text (OCR/EPUB), served by Luxir (docker service `luxir`, internal network).
 * Server-side only: the browser never talks to Luxir. The Rust backend writes the index (`rust/backend/src/luxir.rs`);
 * this file only reads it. The index layout (collection, fields, id scheme) is defined in `rust/backend/src/fulltext.rs`.
 */
import { snippetFrom } from './fulltext-snippet';
import synonymGroups from './search-synonyms.json';

const LUXIR_URL = (process.env.LUXIR_URL || '').replace(/\/$/, '');
const TABLE = 'text_chunks';
// Astro answers a page request: a hung socket would hold it, so nothing waits long.
const TIMEOUT_MS = 6000;

export const PAGE_SIZE = 20;
export const MAX_PAGES = 25;
export const MAX_QUERY_LENGTH = 200;
const MAX_QUERY_WORDS = 12;
// A pasted sentence rarely has every word in one passage: from this many plain words on, only QUORUM must match.
const QUORUM_FROM_WORDS = 7;
const QUORUM = 0.6;
// Fuzzy search expands every term through the dictionary; a 12-word pasted sentence with a typo is slow (3.2 s on
// the old Manticore), and the long-query quorum already tolerates a missing word.
const MAX_FUZZY_WORDS = 6;
const SNIPPET_CHARS = 360;
// Old and current spellings of the same name; the same list as `rust/backend/src/search_synonyms.json`.
const SYNONYMS = new Map(synonymGroups.flatMap((group) => group.map((word) => [word, group] as const)));
/** The engine's highlighter: one window per passage with matches in `[ ]`. */
export const HIGHLIGHT = {
  fields: ['body'],
  pre_tag: '[',
  post_tag: ']',
  escape_html: false,
  max_fragments: 1,
  fragment_size: SNIPPET_CHARS,
};
// Index order of the `fmt` attribute (rust/backend/src/fulltext.rs: FORMATS).
const FORMATS = ['epub', 'pdf', 'desc'] as const;

export type TextFormat = (typeof FORMATS)[number];

export class FulltextUnavailable extends Error {}

export interface FulltextHit {
  bookId: number;
  format: TextFormat;
  /** Chunk text with matches wrapped in [ and ]; HTML-escaped by the caller. */
  snippet: string;
  /** Where the passage sits in the book's text, 0 (start) to 100 (end), from its chunk number. */
  progress: number;
}

export interface FulltextResult {
  hits: FulltextHit[];
  /** Exact number of books with at least one matching passage (only the best MAX_PAGES * PAGE_SIZE can be paged). */
  total: number;
  /** The search string that was read, shown so a person can see how the box was read. */
  expression: string;
  /** True when typo tolerance supplied the matches because the exact words matched nothing. */
  fuzzy: boolean;
}

/** A search box read into the parts both Luxir and the snippet builder need. Mirrors `luxir::ParsedQuery`. */
export interface ParsedQuery {
  plain: string[];
  phrases: string[];
  excludedWords: string[];
  excludedPhrases: string[];
}

const STRIP = /[^\p{L}\p{N}_\s"-]/gu;
const TOKEN = /(-?)"([^"]*)"|(-?)(\S+)/g;

/**
 * Read the search box like `luxir::ParsedQuery::parse`: plain words are all required, `"phrases"` are word
 * sequences, `-word` and `-"phrase"` exclude. Every search operator is removed, so a visitor cannot build a heavy or
 * invalid query. An unclosed quote is read as plain words and a lone "-" is ignored. Mirrors the catalog search syntax
 * in utils/search.ts.
 */
export function parseQuery(raw: string): ParsedQuery | null {
  let text = raw.trim().slice(0, MAX_QUERY_LENGTH);
  if ((text.match(/"/g) ?? []).length % 2 === 1) text = text.replace(/"/g, ' ');
  text = text.replace(STRIP, ' ');
  const parsed: ParsedQuery = { plain: [], phrases: [], excludedWords: [], excludedPhrases: [] };
  for (const match of [...text.matchAll(TOKEN)].slice(0, MAX_QUERY_WORDS)) {
    const negative = (match[1] ?? match[3]) === '-';
    if (match[2] !== undefined) {
      const inner = match[2].replace(/-/g, ' ').split(/\s+/).filter(Boolean).join(' ');
      if (!inner) continue;
      (negative ? parsed.excludedPhrases : parsed.phrases).push(inner);
      continue;
    }
    const word = (match[4] ?? '').replace(/"/g, '').replace(/^-+|-+$/g, '');
    if (!word) continue;
    if (negative) parsed.excludedWords.push(word);
    else parsed.plain.push(word);
  }
  if (parsed.plain.length === 0 && parsed.phrases.length === 0) return null;
  return parsed;
}

export function isQuorum(parsed: ParsedQuery): boolean {
  return (
    parsed.plain.length >= QUORUM_FROM_WORDS &&
    parsed.phrases.length === 0 &&
    parsed.excludedWords.length === 0 &&
    parsed.excludedPhrases.length === 0
  );
}

/** The human-readable form of a parsed query (shown as `expression` in results). */
export function queryExpression(parsed: ParsedQuery): string {
  if (isQuorum(parsed)) return `"${parsed.plain.join(' ')}"/${QUORUM}`;
  return [
    ...parsed.plain,
    ...parsed.phrases.map((phrase) => `"${phrase}"`),
    ...parsed.excludedWords.map((word) => `-${word}`),
    ...parsed.excludedPhrases.map((phrase) => `-"${phrase}"`),
  ].join(' ');
}

/** Whether a typo-tolerance retry is worth its cost (its words, including quoted and excluded clauses). */
export function fuzzyEligible(parsed: ParsedQuery): boolean {
  const phraseWords = (phrases: string[]) =>
    phrases.reduce((total, phrase) => total + phrase.split(/\s+/).filter(Boolean).length, 0);
  const words =
    parsed.plain.length +
    phraseWords(parsed.phrases) +
    parsed.excludedWords.length +
    phraseWords(parsed.excludedPhrases);
  return words <= MAX_FUZZY_WORDS;
}

/**
 * The Luxir `simple_query` for `body`: every plain word is required (a quorum of them for a pasted sentence), phrases
 * are exact, synonyms are alternatives and words close together rank higher. `fuzzy` lets plain words differ by one
 * edit. The words were already stripped of operators by `parseQuery`, so they cannot change the syntax.
 */
export function buildLuxirQuery(parsed: ParsedQuery, fuzzy: boolean): Record<string, unknown> {
  const term = (word: string, withFuzzy: boolean): string => {
    const edit = withFuzzy ? '~1' : '';
    const group = SYNONYMS.get(word.toLowerCase());
    return group ? `(${group.map((other) => other + edit).join(' | ')})` : word + edit;
  };
  const q = [
    ...parsed.plain.map((word) => term(word, fuzzy)),
    ...parsed.phrases.map((phrase) => `"${phrase}"`),
    ...parsed.excludedWords.map((word) => `-${term(word, false)}`),
    ...parsed.excludedPhrases.map((phrase) => `-"${phrase}"`),
  ].join(' ');
  return {
    simple_query: {
      q,
      fields: ['body'],
      proximity: true,
      ...(isQuorum(parsed)
        ? { min_match: Math.max(1, Math.floor(parsed.plain.length * QUORUM)) }
        : { operator: 'and' }),
    },
  };
}

export function fulltextConfigured(): boolean {
  return LUXIR_URL !== '';
}

interface LuxirError {
  message?: string;
  code?: string;
}

interface LuxirAnswer {
  error?: LuxirError | string;
  found?: unknown;
  docs?: Array<Record<string, unknown>>;
  ops?: Record<string, unknown>;
}

async function luxirSearch(signal: AbortSignal | undefined, collection: string, body: Record<string, unknown>): Promise<LuxirAnswer> {
  if (!LUXIR_URL) throw new FulltextUnavailable('LUXIR_URL is not set');
  let answer: LuxirAnswer;
  try {
    signal?.throwIfAborted();
    const timeout = AbortSignal.timeout(TIMEOUT_MS);
    const response = await fetch(`${LUXIR_URL}/collections/${collection}/_search`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(body),
      signal: signal ? AbortSignal.any([signal, timeout]) : timeout,
    });
    if (!response.ok) {
      const text = await response.text();
      let message = `HTTP ${response.status}: ${text.slice(0, 200)}`;
      try {
        const parsed = JSON.parse(text) as LuxirAnswer;
        if (parsed.error && typeof parsed.error === 'object' && parsed.error.message) {
          message = parsed.error.message;
        } else if (typeof parsed.error === 'string' && parsed.error) {
          message = parsed.error;
        }
      } catch {
        // The text is already in `message`.
      }
      throw new FulltextUnavailable(message);
    }
    answer = (await response.json()) as LuxirAnswer;
  } catch (error) {
    if (error instanceof FulltextUnavailable) throw error;
    throw new FulltextUnavailable(error instanceof Error ? error.message : String(error));
  }
  if (answer.error) {
    const message =
      typeof answer.error === 'string'
        ? answer.error
        : (answer.error.message ?? answer.error.code ?? JSON.stringify(answer.error));
    throw new FulltextUnavailable(message);
  }
  return answer;
}

async function run(
  parsed: ParsedQuery,
  page: number,
  fuzzy: boolean,
  filter: Record<string, unknown>[],
  signal?: AbortSignal,
): Promise<FulltextResult> {
  const offset = (Math.max(1, page) - 1) * PAGE_SIZE;
  const answer = await luxirSearch(signal, TABLE, {
    query: buildLuxirQuery(parsed, fuzzy),
    collapse: 'book',
    limit: PAGE_SIZE,
    offset,
    count_limit: -1,
    get_scores: true,
    fields: ['book', 'fmt', 'seq', 'last', 'body'],
    highlight: HIGHLIGHT,
    ...(filter.length > 0 ? { filter } : {}),
  });
  const hits = (answer.docs ?? []).flatMap((row): FulltextHit[] => {
    const bookId = Number(row.book);
    const format = FORMATS[Number(row.fmt)] ?? 'pdf';
    if (!Number.isFinite(bookId)) return [];
    const seq = Number(row.seq) || 0;
    const last = Number(row.last) || 0;
    return [
      {
        bookId,
        format,
        snippet: snippetFrom(row),
        progress: last > 0 ? Math.min(100, Math.round((100 * seq) / last)) : 0,
      },
    ];
  });
  return {
    hits,
    total: Number(answer.found ?? 0),
    expression: queryExpression(parsed),
    fuzzy,
  };
}

/**
 * Best passage per book for a search box. When a SHORT query's exact words match nothing it is retried with typo
 * tolerance, so "perburuhn" still finds "perburuhan"; OCR damage inside the book text cannot be repaired this way.
 * Longer queries skip the retry: their quorum already tolerates missing words.
 */
export async function searchFulltext(
  raw: string,
  page: number,
  signal?: AbortSignal,
  /** Restrict the search to these books (language and year filters are read from the catalogue, not the index). */
  bookIds?: number[],
): Promise<FulltextResult | null> {
  const parsed = parseQuery(raw);
  if (parsed === null) return null;
  const filter = bookIds ? [{ any_of: { field: 'book', values: bookIds } }] : [];
  const exact = await run(parsed, page, false, filter, signal);
  if (exact.total > 0 || page > 1 || !fuzzyEligible(parsed)) return exact;
  return run(parsed, page, true, filter, signal);
}

export interface Suggestion {
  bookId: number;
  title: string;
  authors: string;
}

/** Books whose title or author matches what is being typed (`titles` collection, typo tolerant). */
export async function suggestTitles(raw: string, signal?: AbortSignal): Promise<Suggestion[]> {
  const q = raw.replace(STRIP, ' ').replace(/["-]/g, ' ').trim().slice(0, 60);
  if (q.length < 2) return [];
  const answer = await luxirSearch(signal, 'titles', {
    query: { instant_query: { q, fields: ['title', 'authors'] } },
    limit: 8,
    fields: ['book', 'title', 'authors'],
  });
  return (answer.docs ?? []).map((row) => ({
    bookId: Number(row.book),
    title: String(row.title ?? ''),
    authors: String(row.authors ?? ''),
  }));
}

/** Number of books that can be searched; null when the index cannot be read (the caller just omits the number). */
export async function searchableBooks(signal?: AbortSignal): Promise<number | null> {
  try {
    const answer = await luxirSearch(signal, TABLE, {
      query: { all: true },
      limit: 0,
      ops: { books: 'cardinality(book, 40000)' },
    });
    const value = answer.ops?.books;
    return typeof value === 'number' ? value : null;
  } catch {
    return null;
  }
}
