import { readDataJson } from '~/data/load';
import type { BookSummary } from '~/data/types';
import { catalogScores, fieldText, type CatalogLookup } from '~/utils/catalog-index';
import { reliablePubdate } from '~/utils/pubdate';

/** Stands for "no year": the catalog only has Calibre's import-date placeholder, or nothing. */
const NO_YEAR = -32768;

interface Catalog {
  /** The canonical `books.json` objects, shared with `~/data`: never copied or mutated here. */
  books: BookSummary[];
  /** Book id to its position in `books` and the side tables. */
  position: Map<number, number>;
  /** Publication year, or `NO_YEAR`. */
  years: Int16Array;
  /** Import time in ms, for "newest first". */
  added: Float64Array;
}

let catalogCache: Catalog | null = null;

function catalog(): Catalog {
  if (catalogCache) return catalogCache;
  const books = readDataJson<BookSummary[]>('books');
  const position = new Map<number, number>();
  const years = new Int16Array(books.length);
  const added = new Float64Array(books.length);
  books.forEach((book, index) => {
    position.set(book.id, index);
    const published = reliablePubdate(book);
    const year = published ? Number.parseInt(published.slice(0, 4), 10) : Number.NaN;
    years[index] = Number.isNaN(year) ? NO_YEAR : year;
    const time = book.timestamp ? Date.parse(book.timestamp.slice(0, 10)) : Number.NaN;
    added[index] = Number.isNaN(time) ? 0 : time;
  });
  catalogCache = { books, position, years, added };
  return catalogCache;
}

function catalogBook(id: number): BookSummary | undefined {
  const { books, position } = catalog();
  const index = position.get(id);
  return index === undefined ? undefined : books[index];
}

// ── Query syntax ──────────────────────────────────────────────────────────

export interface ParsedQuery {
  /** Plain words, matched like the simple search (all must match, prefix and typo tolerant). */
  words: string[];
  /** "exact phrase": whole words in order, inside one field. */
  phrases: string[];
  /** -word: books matching it (prefix match) are removed. */
  notWords: string[];
  /** -"exact phrase": books containing it are removed. */
  notPhrases: string[];
}

/** Lower-case, accent-free, punctuation collapsed to single spaces, so "Soekarno," equals "soekarno". */
export function normalizeText(value: string): string {
  return value
    .normalize('NFKD')
    .replace(/[\u0300-\u036f]/g, '')
    .toLowerCase()
    .replace(/[^\p{L}\p{N}]+/gu, ' ')
    .trim();
}

/**
 * Split a search box into words, "phrases" and -exclusions. An unclosed quote is read as plain words, and a lone "-"
 * is ignored, so a half-typed query never throws or silently empties the results.
 */
/** Every term is its own synchronous index search on the single SSR thread, so their number is bounded. */
export const MAX_SEARCH_TERMS = 12;

export function parseQuery(raw: string): ParsedQuery {
  const parsed: ParsedQuery = { words: [], phrases: [], notWords: [], notPhrases: [] };
  const pattern = /(-?)"([^"]*)"|(-?)(\S+)/g;
  const seen = new Set<string>();
  for (const match of raw.matchAll(pattern)) {
    if (seen.size >= MAX_SEARCH_TERMS) break;
    if (seen.has(match[0].toLowerCase())) continue;
    seen.add(match[0].toLowerCase());
    const negative = (match[1] ?? match[3]) === '-';
    if (match[2] !== undefined) {
      const phrase = normalizeText(match[2]);
      if (!phrase) continue;
      (negative ? parsed.notPhrases : parsed.phrases).push(phrase);
      continue;
    }
    const word = (match[4] ?? '').replace(/"/g, '');
    if (!normalizeText(word)) continue;
    (negative ? parsed.notWords : parsed.words).push(word);
  }
  return parsed;
}

// ── Search ────────────────────────────────────────────────────────────────

export type SortKey = 'relevance' | 'newest' | 'title' | 'year';
export const SORT_KEYS: readonly SortKey[] = ['relevance', 'newest', 'title', 'year'];

export interface SearchRequest {
  /** Main box: words, "phrases" and -exclusions. */
  q?: string;
  title?: string;
  author?: string;
  publisher?: string;
  series?: string;
  tag?: string;
  lang?: string;
  format?: string;
  yearFrom?: number | null;
  yearTo?: number | null;
  sort?: SortKey;
}

export interface PublicationCounts {
  /** Books with a reliable publication year, per decade, newest decade first. */
  decades: ReadonlyArray<{ from: number; count: number }>;
  undated: number;
}

export interface SearchOutcome {
  /** Number of matches. */
  total: number;
  /** Matches `start` to `end` (exclusive) in the requested order; only this range is put in order. */
  slice(start: number, end: number): BookSummary[];
  publication: PublicationCounts;
  parsed: ParsedQuery;
  /** Words to highlight in titles. */
  highlight: string[];
  /** True when a year filter was applied, which drops every book without a reliable publication year. */
  yearFilterApplied: boolean;
}

/** Form field to the index field it narrows. */
const FIELD_KEYS = {
  title: 'title',
  author: 'authors',
  publisher: 'publisher',
  series: 'series',
  tag: 'tags',
} as const;

type FieldRequestKey = keyof typeof FIELD_KEYS;

export function hasAdvancedCriteria(request: SearchRequest): boolean {
  return Boolean(
    (Object.keys(FIELD_KEYS) as FieldRequestKey[]).some(key => (request[key] ?? '').trim()) ||
    request.lang ||
    request.format ||
    request.yearFrom != null ||
    request.yearTo != null ||
    (request.sort && request.sort !== 'relevance') ||
    /(^|\s)-?"/.test(request.q ?? '') ||
    /(^|\s)-\S/.test(request.q ?? ''),
  );
}

let phraseText: Array<string | undefined> | null = null;

/**
 * A book's searchable fields, normalised once and kept (about 18 MB for 60,000 books, filled only for books a phrase
 * query actually looks at). The newline between fields stops a phrase from matching across two of them.
 */
function phraseFields(index: number): string {
  phraseText ??= new Array<string | undefined>(catalog().books.length);
  let text = phraseText[index];
  if (text === undefined) {
    const book = catalog().books[index];
    const fields = [
      book.title,
      (book.authors || []).map(a => a.name).join(' '),
      ...(book.tags || []),
      book.series?.name ?? '',
      book.publisher?.name ?? '',
    ];
    text = ` ${fields.map(normalizeText).join(' \n ')} `;
    phraseText[index] = text;
  }
  return text;
}

/**
 * Books matching `lookup`, by id with a relevance score. Luxir answers; if it cannot, a plain word-prefix match over the
 * catalog does (no typo tolerance, every score equal), so search never goes away with the index.
 */
async function lookupScores(lookup: CatalogLookup, signal?: AbortSignal): Promise<Map<number, number>> {
  if (lookup.words.length === 0) return new Map();
  const { books } = catalog();
  const found = await catalogScores(books, lookup, signal);
  if (found) return found;
  const scores = new Map<number, number>();
  books.forEach((book, at) => {
    // `phraseFields` is " title \n authors \n tags… \n series \n publisher ".
    const text = lookup.field ? ` ${normalizeText(fieldText(book, lookup.field))}` : phraseFields(at);
    const has = (word: string) => text.includes(` ${word}`);
    if (lookup.any ? lookup.words.some(has) : lookup.words.every(has)) scores.set(book.id, 0);
  });
  return scores;
}

const tokens = (value: string): string[] => normalizeText(value).split(' ').filter(Boolean);

/** Order of two catalog positions. Every order ends on the unique id, so it is total. */
type Compare = (a: number, b: number) => number;

function byNewest(a: number, b: number): number {
  const { books, added } = catalog();
  return added[b] - added[a] || books[b].id - books[a].id;
}

const titleCollator = new Intl.Collator('id', { sensitivity: 'base' });

const ORDERS: Record<Exclude<SortKey, 'relevance'>, Compare> = {
  newest: byNewest,
  title: (a, b) => {
    const { books } = catalog();
    return titleCollator.compare(books[a].title, books[b].title) || books[a].id - books[b].id;
  },
  // Books without a reliable year go last, whichever direction.
  year: (a, b) => {
    const { years } = catalog();
    return Math.max(years[b], -1) - Math.max(years[a], -1) || byNewest(a, b);
  },
};

const orderCache = new Map<keyof typeof ORDERS, Uint32Array>();

/** Every catalog position in one of the fixed orders, sorted once per process. */
function ordered(sort: keyof typeof ORDERS): Uint32Array {
  let order = orderCache.get(sort);
  if (!order) {
    order = new Uint32Array(catalog().books.length).map((_, i) => i).sort(ORDERS[sort]);
    orderCache.set(sort, order);
  }
  return order;
}

/**
 * Elements `start` to `end` (exclusive) of `items` as sorted by the total order `compare`, without sorting the rest
 * (quickselect). Reorders `items`.
 */
export function sortedRange(items: number[], start: number, end: number, compare: Compare): number[] {
  const to = Math.min(end, items.length);
  if (start >= to) return [];
  // Move the `k` smallest of items[low..] in front of position `k`.
  const select = (k: number, low: number): void => {
    let high = items.length - 1;
    while (low < high) {
      const pivot = items[(low + high) >> 1];
      let i = low;
      let j = high;
      while (i <= j) {
        while (compare(items[i], pivot) < 0) i++;
        while (compare(items[j], pivot) > 0) j--;
        if (i <= j) {
          const swap = items[i];
          items[i++] = items[j];
          items[j--] = swap;
        }
      }
      if (k <= j) high = j;
      else if (k >= i) low = i;
      else return;
    }
  };
  if (start > 0) select(start, 0);
  if (to < items.length) select(to, start);
  return items.slice(start, to).sort(compare);
}

function countPublication(matches: ArrayLike<number>): PublicationCounts {
  const { years } = catalog();
  const counts = new Map<number, number>();
  let undated = 0;
  for (let i = 0; i < matches.length; i++) {
    const year = years[matches[i]];
    if (year === NO_YEAR) {
      undated++;
      continue;
    }
    const decade = Math.floor(year / 10) * 10;
    counts.set(decade, (counts.get(decade) ?? 0) + 1);
  }
  return { decades: [...counts].sort(([a], [b]) => b - a).map(([from, count]) => ({ from, count })), undated };
}

let catalogPublication: PublicationCounts | null = null;

/**
 * Catalog search: free text with "phrases" and -exclusions, per-field boxes,
 * language/format/year filters and sorting. A request with only `q` behaves exactly like the old simple search.
 */
export async function searchCatalog(request: SearchRequest, signal?: AbortSignal): Promise<SearchOutcome> {
  const { books, position, years } = catalog();
  const parsed = parseQuery(request.q ?? '');
  const highlight = new Set<string>();

  let scores: Map<number, number> | null = null;
  const intersect = (hits: Map<number, number>): void => {
    if (scores === null) {
      scores = hits;
      return;
    }
    const next = new Map<number, number>();
    for (const [id, score] of hits) {
      const before = scores.get(id);
      if (before !== undefined) next.set(id, before + score);
    }
    scores = next;
  };

  if (parsed.words.length > 0) {
    intersect(await lookupScores({ words: parsed.words.flatMap(tokens) }, signal));
    for (const word of parsed.words) highlight.add(word.toLowerCase());
  }
  for (const key of Object.keys(FIELD_KEYS) as FieldRequestKey[]) {
    const value = [...new Set((request[key] ?? '').trim().split(/\s+/))].slice(0, MAX_SEARCH_TERMS).join(' ');
    if (!value) continue;
    // Field boxes filter precisely (prefix only): typo tolerance belongs to the main box, and here "aidit" must not
    // return "Audit" in a title or "Adit" as an author.
    intersect(await lookupScores({ words: tokens(value), field: FIELD_KEYS[key] }, signal));
    if (key === 'title') for (const word of value.toLowerCase().split(/\s+/)) if (word) highlight.add(word);
  }
  for (const phrase of parsed.phrases) for (const word of phrase.split(' ')) highlight.add(word);
  // TypeScript does not see the assignment inside `intersect`.
  const candidates = scores as Map<number, number> | null;

  const excluded = new Set<number>();
  for (const word of parsed.notWords) {
    // Exact prefix on the catalog's own text: an exclusion must not drop look-alikes.
    const needles = tokens(word).map((token) => ` ${token}`);
    books.forEach((book, at) => {
      if (needles.some((needle) => phraseFields(at).includes(needle))) excluded.add(book.id);
    });
  }

  const wantedLang = (request.lang ?? '').trim();
  const wantedFormat = (request.format ?? '').trim().toLowerCase();
  const yearFilterApplied = request.yearFrom != null || request.yearTo != null;
  const phrases = parsed.phrases.map(phrase => ` ${phrase} `);
  const notPhrases = parsed.notPhrases.map(phrase => ` ${phrase} `);
  const filtered = Boolean(wantedLang || wantedFormat || yearFilterApplied || phrases.length || notPhrases.length);
  const accepts = (at: number): boolean => {
    const book = books[at];
    if (excluded.has(book.id)) return false;
    if (wantedLang && !book.languages.includes(wantedLang)) return false;
    if (wantedFormat && !book.formats.includes(wantedFormat)) return false;
    if (yearFilterApplied) {
      const year = years[at];
      if (year === NO_YEAR) return false;
      if (request.yearFrom != null && year < request.yearFrom) return false;
      if (request.yearTo != null && year > request.yearTo) return false;
    }
    if (phrases.length === 0 && notPhrases.length === 0) return true;
    const text = phraseFields(at);
    return phrases.every(phrase => text.includes(phrase)) && !notPhrases.some(phrase => text.includes(phrase));
  };

  const hasText = parsed.words.length > 0 || Object.keys(FIELD_KEYS).some(k => (request[k as FieldRequestKey] ?? '').trim());
  const sort: SortKey = request.sort && SORT_KEYS.includes(request.sort) ? request.sort : 'relevance';

  let matches: number[] | Uint32Array;
  // Set only when `matches` still needs ordering: relevance depends on the query, so nothing is memoised for it.
  let compare: Compare | null = null;
  if (sort === 'relevance' && hasText) {
    const ranked: number[] = [];
    for (const id of candidates!.keys()) {
      const at = position.get(id);
      if (at !== undefined && accepts(at)) ranked.push(at);
    }
    matches = ranked;
    compare = (a, b) => (candidates!.get(books[b].id) ?? 0) - (candidates!.get(books[a].id) ?? 0) || byNewest(a, b);
  } else {
    const order = ordered(sort === 'relevance' ? 'newest' : sort);
    matches =
      candidates === null && excluded.size === 0 && !filtered
        ? order
        : order.filter(at => (candidates === null || candidates.has(books[at].id)) && accepts(at));
  }

  // The whole catalog has the same counts in every order.
  const publication =
    matches.length === books.length ? (catalogPublication ??= countPublication(matches)) : countPublication(matches);

  return {
    total: matches.length,
    slice(start, end) {
      const range = compare
        ? sortedRange(matches as number[], start, end, compare)
        : Array.from(matches.slice(start, end));
      return range.map(at => books[at]);
    },
    publication,
    parsed,
    highlight: [...highlight],
    yearFilterApplied,
  };
}

export interface BookPathSuggestions {
  /** The book the slug's trailing "-<id>" points at, when it exists and its title shares a word with the slug. */
  exact: BookSummary | null;
  /** Words read from the slug, as searched. */
  query: string;
  /** Best title/author/tag matches for those words (any of them, best first), without `exact`. */
  books: BookSummary[];
}

/**
 * For a 404 on `/book/<slug>/`: what the visitor probably meant. A mistyped slug keeps most of its words and often the
 * trailing id, so the id finds the book itself and the words (OR, so one garbled word does not empty the result) find
 * its neighbours. Returns null for other paths. A trailing number is only trusted as an id when the book's title shares
 * a word with the slug, because "...-1998" is far more likely a year than book 1998.
 */
export async function suggestForBookPath(pathname: string, limit = 12): Promise<BookPathSuggestions | null> {
  const match = /^\/book\/([^/]+)\/?$/.exec(pathname);
  if (!match) return null;
  let slug: string;
  try {
    slug = decodeURIComponent(match[1]);
  } catch {
    return null;
  }
  if (/^\d+$/.test(slug)) return null;

  const words = [...new Set(normalizeText(slug.replace(/-/g, ' ')).split(' ').filter(word => word.length >= 3 && !/^\d+$/.test(word)))].slice(0, MAX_SEARCH_TERMS);
  const idMatch = /-(\d+)$/.exec(slug);
  const candidate = idMatch ? catalogBook(Number(idMatch[1])) : undefined;
  const exact = candidate && normalizeText(candidate.title).split(' ').some(word => words.includes(word)) ? candidate : null;

  const books: BookSummary[] = [];
  if (words.length > 0) {
    const ranked = Array.from(await lookupScores({ words, any: true })).sort(([, a], [, b]) => b - a);
    for (const [id] of ranked) {
      if (id === exact?.id) continue;
      const book = catalogBook(id);
      if (book) books.push(book);
      if (books.length >= limit) break;
    }
  }
  return { exact, query: words.join(' '), books };
}

// ── Form options ──────────────────────────────────────────────────────────

export interface Facet { value: string; count: number }

interface SearchFacets {
  languages: Facet[];
  formats: Facet[];
  yearMin: number | null;
  yearMax: number | null;
}

let facetsCache: SearchFacets | null = null;

/** Languages and formats present in the catalog with their book counts, most common first. */
export function searchFacets(): SearchFacets {
  if (facetsCache) return facetsCache;
  const languages = new Map<string, number>();
  const formats = new Map<string, number>();
  let yearMin: number | null = null;
  let yearMax: number | null = null;
  const { books, years } = catalog();
  books.forEach((book, at) => {
    for (const lang of book.languages) languages.set(lang, (languages.get(lang) ?? 0) + 1);
    for (const format of book.formats) formats.set(format, (formats.get(format) ?? 0) + 1);
    const year = years[at];
    if (year !== NO_YEAR) {
      yearMin = yearMin === null ? year : Math.min(yearMin, year);
      yearMax = yearMax === null ? year : Math.max(yearMax, year);
    }
  });
  const byCount = ([, a]: [string, number], [, b]: [string, number]) => b - a;
  facetsCache = {
    languages: [...languages].sort(byCount).map(([value, count]) => ({ value, count })),
    formats: [...formats].sort(byCount).map(([value, count]) => ({ value, count })),
    yearMin,
    yearMax,
  };
  return facetsCache;
}
