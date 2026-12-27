import { describe, expect, test } from 'bun:test';
import type { BookSummary } from '~/data/types';
import { bookDecade, booksOfDecade, decadeCounts, yearTimeline, booksOfYear, parseYearParam, yearHref, decadeHref, decadeLabel, parseDecadeParam } from './decades';

function book(id: number, pubdate: string | null, timestamp = '2026-12-01T00:00:00+00:00'): BookSummary {
  return { id, pubdate, timestamp } as BookSummary;
}
const books = [
  book(1, '1965-06-01T00:00:00+00:00'),
  book(2, '1969-12-31T00:00:00+00:00'),
  book(3, '1970-01-01T00:00:00+00:00'),
  // Calibre's placeholder: the pubdate is the import day, so it is not a year.
  book(4, '2026-11-20T00:00:00+00:00', '2026-11-20T00:00:00+00:00'),
  book(5, null),
  book(6, '0101-01-01T00:00:00+00:00'),
  // Outside the decades the gallery and its filter know.
  book(7, '1750-01-01T00:00:00+00:00'),
];

describe('bookDecade / decadeCounts', () => {
  test('a decade holds its first and last year, and a placeholder or missing date is undated', () => {
    expect(books.map(bookDecade)).toEqual([1960, 1960, 1970, 'none', 'none', 'none', 'none']);
  });
  test('counts are oldest first, undated apart, and add up to the total', () => {
    expect(decadeCounts(books)).toEqual({ decades: [[1960, 2], [1970, 1]], undated: 4, total: 7 });
  });
});

describe('parseDecadeParam', () => {
  test('only a decade start or "none" is a filter', () => {
    expect(parseDecadeParam('1960')).toBe(1960);
    expect(parseDecadeParam('none')).toBe('none');
    for (const bad of ['1965', '1790', '2030', '196', '19600', '<script>', '', null, undefined]) expect(parseDecadeParam(bad)).toBeUndefined();
  });
});

describe('booksOfDecade / decadeHref / decadeLabel', () => {
  test('a bucket keeps its books in order', () => {
    expect(booksOfDecade(books, 1960).map((entry) => entry.id)).toEqual([1, 2]);
    expect(booksOfDecade(books, 'none').map((entry) => entry.id)).toEqual([4, 5, 6, 7]);
  });
  test('no bucket is the plain base; page 1 stays out of the query', () => {
    expect([decadeHref('/category/3/', undefined, 4), decadeHref('/category/3/', 1960), decadeHref('/category/3/', 'none', 2)]).toEqual([
      '/category/3/',
      '/category/3/?dekade=1960',
      '/category/3/?dekade=none&page=2',
    ]);
  });
  test('labels', () => {
    expect([decadeLabel(1960), decadeLabel('none')]).toEqual(['1960–1969', 'Tanpa tahun terbit pasti']);
  });
});

test('the year timeline fills gap years and leaves out untrusted dates', () => {
  const book = (pubdate: string | null) => ({ pubdate, timestamp: '2024-05-01' });
  expect(yearTimeline([book('1960-01-01'), book('1958-03-02'), book('1960-07-07'), book(null), book('2024-04-30'), book('1700-01-01')])).toEqual([[1958, 1], [1959, 0], [1960, 2]]);
  expect(yearTimeline([book(null)])).toEqual([]);
});

test('a year filter takes only trusted years, keeps their order and pages by query', () => {
  expect(['1965', '1799', '2030', '65', null].map(parseYearParam)).toEqual([1965, undefined, undefined, undefined, undefined]);
  expect(booksOfYear(books, 1965).map((b) => b.id)).toEqual([1]);
  expect(booksOfYear(books, 2026)).toEqual([]);
  expect([yearHref('/publisher/3/', 1965), yearHref('/publisher/3/', 1965, 2)]).toEqual(['/publisher/3/?tahun=1965', '/publisher/3/?tahun=1965&page=2']);
});
