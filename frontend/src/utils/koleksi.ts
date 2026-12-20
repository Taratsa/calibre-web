import type { BookSummary } from '~/data/types';
import { reliablePubdate } from './pubdate';

/** The orders the Koleksi page offers. `terbaru` is the order `books.json` is written in (newest added first). */
export const KOLEKSI_SORTS = [
  { key: 'terbaru', label: 'Terbaru ditambahkan' },
  { key: 'terbit-baru', label: 'Tahun terbit: terbaru' },
  { key: 'terbit-lama', label: 'Tahun terbit: terlama' },
  { key: 'unduh-banyak', label: 'Paling banyak diunduh' },
  { key: 'unduh-sedikit', label: 'Paling sedikit diunduh' },
] as const;

export type KoleksiSort = (typeof KOLEKSI_SORTS)[number]['key'];
export const DEFAULT_KOLEKSI_SORT: KoleksiSort = 'terbaru';

/** A `?urut=` value, or the default when it is missing or not one of ours. */
export function parseSort(value: string | null | undefined): KoleksiSort {
  return KOLEKSI_SORTS.find((sort) => sort.key === value)?.key ?? DEFAULT_KOLEKSI_SORT;
}

/** A `?page=` value as a page number; anything that is not a positive integer is page 1. */
export function parsePage(value: string | null | undefined): number {
  return value && /^[1-9]\d{0,6}$/.test(value) ? Number(value) : 1;
}

/** The Koleksi URL for a sort and page; the default sort and page 1 are left out so the plain `/page/` stays canonical. */
export function koleksiHref(sort: KoleksiSort, page: number): string {
  const params = new URLSearchParams();
  if (sort !== DEFAULT_KOLEKSI_SORT) params.set('urut', sort);
  if (page > 1) params.set('page', String(page));
  const query = params.toString();
  return query ? `/page/?${query}` : '/page/';
}

/**
 * `books` in the requested order. `books` must already be newest-added first: every tie is left in that order (the sort is
 * stable), so equal years and equal download counts still show the most recently added book first.
 *
 * Publication years use `reliablePubdate`, so Calibre's import-date placeholder does not pose as a year; a book without a
 * trusted date goes last in BOTH directions. A book nobody downloaded counts 0, so "least downloaded" starts with the newest
 * of those.
 */
export function sortBooks(books: BookSummary[], sort: KoleksiSort, downloads: ReadonlyMap<number, number>): BookSummary[] {
  switch (sort) {
    case 'terbaru':
      return books;
    case 'terbit-baru':
    case 'terbit-lama': {
      const direction = sort === 'terbit-baru' ? -1 : 1;
      const dated = books.map((book) => ({ book, date: reliablePubdate(book)?.slice(0, 10) ?? null }));
      dated.sort((a, b) => {
        if (a.date === null || b.date === null) return a.date === b.date ? 0 : a.date === null ? 1 : -1;
        return a.date < b.date ? -direction : a.date > b.date ? direction : 0;
      });
      return dated.map((entry) => entry.book);
    }
    case 'unduh-banyak':
    case 'unduh-sedikit': {
      const direction = sort === 'unduh-banyak' ? -1 : 1;
      return books
        .map((book) => ({ book, count: downloads.get(book.id) ?? 0 }))
        .sort((a, b) => direction * (a.count - b.count))
        .map((entry) => entry.book);
    }
  }
}
