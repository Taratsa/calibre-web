import { describe, expect, test } from 'bun:test';
import type { BookSummary } from '~/data/types';
import { koleksiHref, parsePage, parseSort, sortBooks } from './koleksi';

// Newest added first, like books.json.
function book(id: number, pubdate: string | null, timestamp: string): BookSummary {
  return { id, pubdate, timestamp } as BookSummary;
}
const books = [
  book(5, '2020-03-01T00:00:00+00:00', '2026-12-01T00:00:00+00:00'),
  // Calibre's placeholder: the pubdate is the import day, so it is not a year.
  book(4, '2026-11-20T00:00:00+00:00', '2026-11-20T00:00:00+00:00'),
  book(3, '1965-01-01T00:00:00+00:00', '2026-11-10T00:00:00+00:00'),
  book(2, null, '2026-11-05T00:00:00+00:00'),
  book(1, '1965-01-01T00:00:00+00:00', '2026-11-01T00:00:00+00:00'),
];
const ids = (list: BookSummary[]) => list.map((entry) => entry.id);

describe('parseSort / parsePage / koleksiHref', () => {
  test('an unknown sort is the default, a known one is kept', () => {
    expect(parseSort('terbit-lama')).toBe('terbit-lama');
    expect(parseSort('<script>')).toBe('terbaru');
    expect(parseSort(null)).toBe('terbaru');
  });
  test('only a positive integer is a page', () => {
    expect([parsePage('3'), parsePage('0'), parsePage('-2'), parsePage('1e3'), parsePage('abc'), parsePage(null)]).toEqual([3, 1, 1, 1, 1, 1]);
  });
  test('the default sort and page 1 stay out of the URL', () => {
    expect([koleksiHref('terbaru', 1), koleksiHref('terbaru', 4), koleksiHref('unduh-banyak', 1), koleksiHref('unduh-sedikit', 2)]).toEqual([
      '/page/',
      '/page/?page=4',
      '/page/?urut=unduh-banyak',
      '/page/?urut=unduh-sedikit&page=2',
    ]);
  });
});

describe('sortBooks', () => {
  const none = new Map<number, number>();

  test('newest added keeps the stored order', () => {
    expect(sortBooks(books, 'terbaru', none)).toBe(books);
  });

  test('publication year puts undated and placeholder-dated books last in both directions, ties newest added first', () => {
    expect(ids(sortBooks(books, 'terbit-baru', none))).toEqual([5, 3, 1, 4, 2]);
    expect(ids(sortBooks(books, 'terbit-lama', none))).toEqual([3, 1, 5, 4, 2]);
  });

  test('most downloaded, ties newest added first, and the input is not changed', () => {
    const downloads = new Map([[1, 9], [3, 9], [5, 2]]);
    expect(ids(sortBooks(books, 'unduh-banyak', downloads))).toEqual([3, 1, 5, 4, 2]);
    expect(ids(books)).toEqual([5, 4, 3, 2, 1]);
  });

  test('least downloaded starts with the newest never-downloaded book', () => {
    const downloads = new Map([[1, 9], [3, 9], [5, 2]]);
    expect(ids(sortBooks(books, 'unduh-sedikit', downloads))).toEqual([4, 2, 5, 3, 1]);
  });
});
