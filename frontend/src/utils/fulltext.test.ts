import {
  buildLuxirQuery,
  fuzzyEligible,
  isQuorum,
  parseQuery,
  queryExpression,
} from './fulltext';
import { snippetFrom } from './fulltext-snippet';

describe('book full-text query parsing and Luxir query building', () => {
  test('keeps words required, phrases exact and exclusions out', () => {
    const parsed = parseQuery('reformasi "hak asasi" -mahasiswa -"orde baru"')!;
    expect(parsed).toEqual({
      plain: ['reformasi'],
      phrases: ['hak asasi'],
      excludedWords: ['mahasiswa'],
      excludedPhrases: ['orde baru'],
    });
    expect(buildLuxirQuery(parsed, false)).toEqual({
      simple_query: {
        q: 'reformasi "hak asasi" -mahasiswa -"orde baru"',
        fields: ['body'],
        proximity: true,
        operator: 'and',
      },
    });
  });

  test('a pasted sentence needs sixty percent of its words, floored', () => {
    const parsed = parseQuery('satu dua tiga empat lima enam tujuh')!;
    expect(isQuorum(parsed)).toBe(true);
    expect(buildLuxirQuery(parsed, false)).toMatchObject({
      simple_query: { q: 'satu dua tiga empat lima enam tujuh', min_match: 4 },
    });
    expect(queryExpression(parsed)).toBe('"satu dua tiga empat lima enam tujuh"/0.6');
  });

  test('old and current spellings are alternatives, also when excluded', () => {
    expect(buildLuxirQuery(parseQuery('Sukarno -Djakarta')!, false)).toMatchObject({
      simple_query: { q: '(soekarno | sukarno) -(djakarta | jakarta)' },
    });
  });

  test('typo tolerance applies to plain words, not phrases, and only to short queries', () => {
    expect(buildLuxirQuery(parseQuery('reformsi "hak asasi"')!, true)).toMatchObject({
      simple_query: { q: 'reformsi~1 "hak asasi"' },
    });
    expect(fuzzyEligible(parseQuery('satu dua tiga empat lima enam')!)).toBe(true);
    expect(fuzzyEligible(parseQuery('satu dua tiga empat lima enam tujuh')!)).toBe(false);
    expect(fuzzyEligible(parseQuery('satu dua tiga empat lima enam -tujuh')!)).toBe(false);
  });
});

describe('highlighted passage', () => {
  test('marks where the window was cut and keeps the marks', () => {
    const row = { body: 'awal sekali\nteks [reformasi] di tengah dan akhir', _highlight_: { body: ['teks [reformasi]\ndi tengah'] } };
    expect(snippetFrom(row)).toBe('... teks [reformasi] di tengah ...');
    expect(snippetFrom({ body: 'halo dunia', _highlight_: { body: ['halo [dunia]'] } })).toBe('halo [dunia]');
  });

  test('without marks it is the start of the passage', () => {
    expect(snippetFrom({ body: 'alpha beta' })).toBe('alpha beta');
    expect(snippetFrom({})).toBe('');
  });
});
