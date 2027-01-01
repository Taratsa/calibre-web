import { describe, expect, test } from 'bun:test';
import { MAX_SEARCH_TERMS, parseQuery, sortedRange } from './search';

describe('catalogue search limits', () => {
  test('a flood of terms, phrases and exclusions is bounded in total', () => {
    const parsed = parseQuery(Array.from({ length: 60 }, (_, i) => `w${i} -x${i} "p ${i}"`).join(' '));
    const total =
      parsed.words.length + parsed.notWords.length + parsed.phrases.length + parsed.notPhrases.length;
    expect(total).toBe(MAX_SEARCH_TERMS);
  });

  test('a repeated term is searched once', () => {
    expect(parseQuery('a a A a -b -b').words).toEqual(['a']);
    expect(parseQuery('a a A a -b -b').notWords).toEqual(['b']);
  });
});

describe('result paging without a full sort', () => {
  test('every range equals the same slice of the sorted list', () => {
    const items = Array.from({ length: 101 }, (_, i) => (i * 37) % 101);
    const sorted = [...items].sort((a, b) => a - b);
    for (const [start, end] of [[0, 10], [10, 20], [50, 51], [96, 144], [0, 101], [101, 149]]) {
      expect(sortedRange([...items], start, end, (a, b) => a - b)).toEqual(sorted.slice(start, end));
    }
  });
});
