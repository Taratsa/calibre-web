import { describe, expect, test } from 'bun:test';
import type { BookSummary } from '~/data/types';
import { topFacets, type FacetValue } from './facets';

const book = (tags: string[]) => ({ tags }) as unknown as BookSummary;
const tagValues = (b: BookSummary): FacetValue[] => b.tags.map((t) => ({ key: t, label: t, href: `/category/${t}/` }));

describe('topFacets', () => {
  test('ranks by the number of books, then by label, and cuts at the limit', () => {
    const books = [book(['b', 'a']), book(['b']), book(['c', 'a']), book(['d'])];
    expect(topFacets(books, tagValues, 3).map((r) => [r.label, r.count])).toEqual([
      ['a', 2],
      ['b', 2],
      ['c', 1],
    ]);
  });

  test('counts a value once per book even when the book repeats it', () => {
    expect(topFacets([book(['a', 'a', 'a']), book(['a'])], tagValues, 5)[0].count).toBe(2);
  });

  test('keeps the first link seen for a key and returns nothing for no books', () => {
    expect(topFacets([book(['a'])], tagValues, 5)[0].href).toBe('/category/a/');
    expect(topFacets([], tagValues, 5)).toEqual([]);
  });
});
