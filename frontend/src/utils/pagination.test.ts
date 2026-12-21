import { describe, expect, test } from 'bun:test';
import { PAGE_PLACEHOLDER, jumpHref, jumpTarget, pageWindow } from './pagination';

describe('pageWindow', () => {
  test('a short list shows every page', () => {
    expect(pageWindow(1, 1)).toEqual([1]);
    expect(pageWindow(3, 6)).toEqual([1, 2, 3, 4, 5, 6]);
  });
  test('the ends and two pages either side, with one gap marker', () => {
    expect(pageWindow(1, 47)).toEqual([1, 2, 3, '…', 47]);
    expect(pageWindow(24, 47)).toEqual([1, '…', 22, 23, 24, 25, 26, '…', 47]);
    expect(pageWindow(47, 47)).toEqual([1, '…', 45, 46, 47]);
  });
  test('a gap of exactly one page shows that page instead of a lone ellipsis', () => {
    expect(pageWindow(5, 47)).toEqual([1, 2, 3, 4, 5, 6, 7, '…', 47]);
    expect(pageWindow(43, 47)).toEqual([1, '…', 41, 42, 43, 44, 45, 46, 47]);
  });
  test('for every list: ascending, no repeats, the ends and the current page and its neighbours shown, and an ellipsis only hides 2+ pages', () => {
    for (let total = 1; total <= 40; total++) {
      for (let page = 1; page <= total; page++) {
        const entries = pageWindow(page, total);
        const numbers = entries.filter((entry): entry is number => entry !== '…');
        expect(numbers).toEqual([...numbers].sort((a, b) => a - b));
        expect(new Set(numbers).size).toBe(numbers.length);
        expect(numbers[0]).toBe(1);
        expect(numbers.at(-1)).toBe(total);
        for (let n = Math.max(1, page - 2); n <= Math.min(total, page + 2); n++) expect(numbers).toContain(n);
        entries.forEach((entry, index) => {
          if (entry !== '…') return;
          const before = entries[index - 1] as number;
          const after = entries[index + 1] as number;
          expect(after - before - 1).toBeGreaterThanOrEqual(2);
        });
      }
    }
  });
});

describe('jumpTarget / jumpHref', () => {
  test('only a whole number inside the list is a page', () => {
    expect([jumpTarget('12', 47), jumpTarget(' 7 ', 47), jumpTarget('47', 47), jumpTarget('1', 47)]).toEqual([12, 7, 47, 1]);
    for (const bad of ['', '0', '48', '-3', '1.5', '1e2', 'abc', '١٢', '99999999']) expect(jumpTarget(bad, 47)).toBeNull();
  });
  test('page 1 is the list URL; other pages fill the template for both path and query forms', () => {
    const path = `/category/3/page/${PAGE_PLACEHOLDER}/`;
    const query = `/page/?urut=unduh-banyak&page=${PAGE_PLACEHOLDER}`;
    expect(jumpHref(1, '/category/3/', path)).toBe('/category/3/');
    expect(jumpHref(12, '/category/3/', path)).toBe('/category/3/page/12/');
    expect(jumpHref(12, '/page/?urut=unduh-banyak', query)).toBe('/page/?urut=unduh-banyak&page=12');
  });
});
