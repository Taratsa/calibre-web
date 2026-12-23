import { describe, expect, test } from 'bun:test';
import { MAX_SEARCH_TERMS, parseQuery } from './search';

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
