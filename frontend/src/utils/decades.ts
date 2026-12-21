import type { BookSummary } from '~/data/types';
import { reliablePubdate } from './pubdate';

/** A decade bucket: the first year of the decade (1960 = 1960-1969), or `none` for a book without a trusted publication year. */
export type DecadeBucket = number | 'none';

/** The oldest and newest decade a filter may name; the same range as the gallery's (`parseDecadeParam`). */
const FIRST_DECADE = 1800;
const LAST_DECADE = 2020;

/** The decade a book was published in, from `reliablePubdate` so Calibre's import-date placeholder is never a year. */
export function bookDecade(book: Pick<BookSummary, 'pubdate' | 'timestamp'>): DecadeBucket {
  const year = Number(reliablePubdate(book)?.slice(0, 4));
  if (!Number.isInteger(year)) return 'none';
  const decade = Math.floor(year / 10) * 10;
  return decade >= FIRST_DECADE && decade <= LAST_DECADE ? decade : 'none';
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

export function decadeLabel(decade: DecadeBucket): string {
  return decade === 'none' ? 'Tanpa tahun terbit pasti' : `${decade}–${decade + 9}`;
}
