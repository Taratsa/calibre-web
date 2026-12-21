import {
  buildLuxirQuery,
  fuzzyEligible,
  isQuorum,
  parseQuery,
  queryExpression,
} from './fulltext';
import { buildSnippet } from './fulltext-snippet';

describe('book full-text query parsing and Luxir query building', () => {
  test('keeps words required, phrases exact and exclusions out', () => {
    const parsed = parseQuery('reformasi "hak asasi" -mahasiswa -"orde baru"')!;
    expect(parsed).toEqual({
      plain: ['reformasi'],
      phrases: ['hak asasi'],
      excludedWords: ['mahasiswa'],
      excludedPhrases: ['orde baru'],
    });
    const tree = buildLuxirQuery(parsed, false) as {
      boolean: { required: unknown[]; prohibited: unknown[] };
    };
    expect(tree.boolean.required).toEqual([
      { match: { field: 'body', val: 'reformasi', operator: 'and' } },
      { phrase: { field: 'body', text: 'hak asasi' } },
    ]);
    expect(tree.boolean.prohibited).toEqual([
      { match: { field: 'body', val: 'mahasiswa', operator: 'and' } },
      { phrase: { field: 'body', text: 'orde baru' } },
    ]);
  });

  test('a pasted sentence needs sixty percent of its words, floored', () => {
    const parsed = parseQuery('satu dua tiga empat lima enam tujuh')!;
    expect(isQuorum(parsed)).toBe(true);
    expect(buildLuxirQuery(parsed, false)).toEqual({
      match: { field: 'body', val: 'satu dua tiga empat lima enam tujuh', min_match: 4 },
    });
    expect(queryExpression(parsed)).toBe('"satu dua tiga empat lima enam tujuh"/0.6');
    expect(buildLuxirQuery(parseQuery('reformasi -mahasiswa')!, false)).toEqual({
      boolean: {
        required: [{ match: { field: 'body', val: 'reformasi', operator: 'and' } }],
        prohibited: [{ match: { field: 'body', val: 'mahasiswa', operator: 'and' } }],
      },
    });
  });

  test('typo tolerance applies to plain words, not phrases, and only to short queries', () => {
    expect(buildLuxirQuery(parseQuery('reformsi')!, true)).toEqual({
      match: { field: 'body', val: 'reformsi', operator: 'and', fuzziness: '1' },
    });
    expect(buildLuxirQuery(parseQuery('"hak asasi manusia"')!, true)).toEqual({
      phrase: { field: 'body', text: 'hak asasi manusia' },
    });
    expect(fuzzyEligible(parseQuery('satu dua tiga empat lima enam')!)).toBe(true);
    expect(fuzzyEligible(parseQuery('satu dua tiga empat lima enam tujuh')!)).toBe(false);
    expect(fuzzyEligible(parseQuery('satu dua tiga empat lima enam -tujuh')!)).toBe(false);
  });
});

describe('snippet builder', () => {
  test('marks matched words and phrases with brackets in a window around the match', () => {
    const filler = 'kata biasa '.repeat(80);
    const body = `${filler}ini adalah reformasi mahasiswa dan hak asasi manusia ${filler}`;
    const snippet = buildSnippet(body, { plain: ['reformasi'], phrases: ['hak asasi manusia'] });
    expect(snippet).toContain('[reformasi]');
    expect(snippet).toContain('[hak] [asasi] [manusia]');
    expect(snippet.startsWith('... ')).toBe(true);
    expect(snippet.endsWith(' ...')).toBe(true);
    expect(snippet.length).toBeLessThan(500);
  });

  test('a fuzzy retry marks a one-edit spelling in the book', () => {
    const snippet = buildSnippet(
      'teks tentang perburuhan dan upah',
      { plain: ['perburuhn'], phrases: [] },
      true,
    );
    expect(snippet).toContain('[perburuhan]');
  });

  test('no match returns the start of the body and leaves brackets alone for the renderer', () => {
    expect(buildSnippet('alpha beta gamma', { plain: ['zzz'], phrases: [] })).toBe(
      'alpha beta gamma',
    );
    expect(buildSnippet('   ', { plain: ['a'], phrases: [] })).toBe('');
  });
});
