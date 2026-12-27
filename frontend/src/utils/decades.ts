import type { BookSummary } from '~/data/types';
import { reliablePubdate } from './pubdate';

/** A decade bucket: the first year of the decade (1960 = 1960-1969), or `none` for a book without a trusted publication year. */
export type DecadeBucket = number | 'none';

/** The oldest and newest decade a filter may name; the same range as the gallery's (`parseDecadeParam`). */
const FIRST_DECADE = 1800;
const LAST_DECADE = 2020;

/** The trusted publication year within the shown decades, from `reliablePubdate` so Calibre's import-date placeholder is never a year. */
function bookYear(book: Pick<BookSummary, 'pubdate' | 'timestamp'>): number | undefined {
  const year = Number(reliablePubdate(book)?.slice(0, 4));
  return Number.isInteger(year) && year >= FIRST_DECADE && year <= LAST_DECADE + 9 ? year : undefined;
}

export function bookDecade(book: Pick<BookSummary, 'pubdate' | 'timestamp'>): DecadeBucket {
  const year = bookYear(book);
  return year === undefined ? 'none' : Math.floor(year / 10) * 10;
}

/** `?tahun=` as a year, or undefined when it is absent or outside the years we show. */
export function parseYearParam(value: string | null | undefined): number | undefined {
  if (!value || !/^\d{4}$/.test(value)) return undefined;
  const year = Number(value);
  return year >= FIRST_DECADE && year <= LAST_DECADE + 9 ? year : undefined;
}

/** The books of one publication year, in their order. */
export function booksOfYear<T extends Pick<BookSummary, 'pubdate' | 'timestamp'>>(books: T[], year: number): T[] {
  return books.filter((book) => bookYear(book) === year);
}

/** `<base>?tahun=<year>&page=<n>`. */
export function yearHref(base: string, year: number, page = 1): string {
  return `${base}?tahun=${year}${page > 1 ? `&page=${page}` : ''}`;
}

/** `[year, books]` for every year from the first to the last dated book, oldest first; empty years count 0. */
export function yearTimeline(books: Pick<BookSummary, 'pubdate' | 'timestamp'>[]): [number, number][] {
  const byYear = new Map<number, number>();
  for (const book of books) {
    const year = bookYear(book);
    if (year !== undefined) byYear.set(year, (byYear.get(year) ?? 0) + 1);
  }
  if (byYear.size === 0) return [];
  const first = Math.min(...byYear.keys());
  const length = Math.max(...byYear.keys()) - first + 1;
  return Array.from({ length }, (_, offset) => [first + offset, byYear.get(first + offset) ?? 0]);
}

export interface DecadeCounts {
  /** `[decade, books]`, oldest first. */
  decades: [number, number][];
  /** Books without a trusted publication year. */
  undated: number;
  total: number;
}

export function decadeCounts(books: Pick<BookSummary, 'pubdate' | 'timestamp'>[]): DecadeCounts {
  const byDecade = new Map<number, number>();
  let undated = 0;
  for (const book of books) {
    const decade = bookDecade(book);
    if (decade === 'none') undated += 1;
    else byDecade.set(decade, (byDecade.get(decade) ?? 0) + 1);
  }
  return { decades: [...byDecade].sort((a, b) => a[0] - b[0]), undated, total: books.length };
}

/** `?dekade=` as a bucket, or undefined when it is absent or not a decade we show. */
export function parseDecadeParam(value: string | null | undefined): DecadeBucket | undefined {
  if (value === 'none') return 'none';
  if (!value || !/^\d{4}$/.test(value)) return undefined;
  const decade = Number(value);
  return decade % 10 === 0 && decade >= FIRST_DECADE && decade <= LAST_DECADE ? decade : undefined;
}

/** The books of one bucket, in their order. */
export function booksOfDecade<T extends Pick<BookSummary, 'pubdate' | 'timestamp'>>(books: T[], decade: DecadeBucket): T[] {
  return books.filter((book) => bookDecade(book) === decade);
}

/** `<base>?dekade=<bucket>&page=<n>`; no bucket is the plain `<base>`, which keeps its path-style pages. */
export function decadeHref(base: string, decade: DecadeBucket | undefined, page = 1): string {
  if (decade === undefined) return base;
  const params = new URLSearchParams({ dekade: String(decade) });
  if (page > 1) params.set('page', String(page));
  return `${base}?${params}`;
}

/**
 * The publication-period filter of a list page, from `?tahun=` or `?dekade=`. A year is the narrower filter, so it wins.
 * `label` and `hrefFor` are unset without a filter; `sidebarDecade` is the row the decade sidebar marks.
 */
export function periodFilter<T extends Pick<BookSummary, 'pubdate' | 'timestamp'>>(books: T[], params: URLSearchParams, base: string) {
  const year = parseYearParam(params.get('tahun'));
  const decade = year === undefined ? parseDecadeParam(params.get('dekade')) : undefined;
  if (year !== undefined) {
    return {
      year,
      decade,
      shown: booksOfYear(books, year),
      label: String(year),
      sidebarDecade: Math.floor(year / 10) * 10,
      hrefFor: (page: number) => yearHref(base, year, page),
    };
  }
  if (decade !== undefined) {
    return {
      year,
      decade,
      shown: booksOfDecade(books, decade),
      label: decadeLabel(decade),
      sidebarDecade: decade,
      hrefFor: (page: number) => decadeHref(base, decade, page),
    };
  }
  return { year, decade, shown: books, label: undefined, sidebarDecade: undefined, hrefFor: undefined };
}

export function decadeLabel(decade: DecadeBucket): string {
  return decade === 'none' ? 'Tanpa tahun terbit pasti' : `${decade}–${decade + 9}`;
}
