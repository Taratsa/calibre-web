import { fuzzyEligible, parseQuery } from './fulltext';
import { clampVideoPage, parseQuery as parseVideoQuery } from './video-fulltext';

describe('video full-text query helpers', () => {
  test('uses the shared full-text query syntax for words, phrases and exclusions', () => {
    expect(parseQuery('buruh mogok -komunis')).toMatchObject({
      plain: ['buruh', 'mogok'],
      excludedWords: ['komunis'],
    });
    expect(parseQuery('"hak asasi manusia"')).toMatchObject({
      phrases: ['hak asasi manusia'],
    });
    expect(parseQuery('***')).toBeNull();
    expect(parseVideoQuery('"hak asasi" -"orde baru"')).toMatchObject({
      phrases: ['hak asasi'],
      excludedPhrases: ['orde baru'],
    });
  });

  test('clamps pages to the indexed result window', () => {
    expect(clampVideoPage(0)).toBe(1);
    expect(clampVideoPage(2.9)).toBe(2);
    expect(clampVideoPage(100)).toBe(25);
    expect(clampVideoPage(Number.NaN)).toBe(1);
  });

  test('retries with typo tolerance only for short queries', () => {
    expect(fuzzyEligible(parseQuery('perburuhn')!)).toBe(true);
    expect(fuzzyEligible(parseQuery('"hak asasi manusia"')!)).toBe(true);
    expect(fuzzyEligible(parseQuery('satu dua tiga empat lima enam')!)).toBe(true);
    expect(fuzzyEligible(parseQuery('satu dua tiga empat lima enam tujuh')!)).toBe(false);
    expect(fuzzyEligible(parseQuery('"satu dua tiga empat lima enam tujuh"')!)).toBe(false);
    expect(fuzzyEligible(parseQuery('satu dua tiga empat lima enam tujuh -delapan')!)).toBe(false);
  });
});
