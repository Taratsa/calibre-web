import { describe, expect, test } from 'bun:test';
import { catalogQuery } from './catalog-index';
import { MAX_SEARCH_TERMS, normalizeText, parseQuery, sortedRange } from './search';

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

describe('catalogue query', () => {
  const q = (words: string[], field?: 'title') => catalogQuery({ words, field }).simple_query as Record<string, unknown>;

  test('typed operators never reach the engine', () => {
    const words = normalizeText('a|b ~2 (c) title:x* -y "').split(' ');
    expect(q(words).q).toBe('(a | a*) (b | b*) (2 | 2*) (c | c*) (title | title*) (x | x*) (y | y*)');
  });

  test('the main box tolerates typos and old spellings, a field box does neither', () => {
    expect(q(['sukarno'])).toMatchObject({ q: '(soekarno | sukarno | sukarno*)', typos: [4, 8] });
    expect(q(['sukarno'], 'title').q).toBe('(sukarno | sukarno*)');
    expect(q(['sukarno'], 'title').typos).toBeUndefined();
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
