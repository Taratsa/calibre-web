import { fuzzyEligible } from './fulltext';
import { clampVideoPage, matchExpression } from './video-fulltext';

describe('video full-text query helpers', () => {
  test('uses the shared full-text query syntax for words, phrases and exclusions', () => {
    expect(matchExpression('buruh mogok -komunis')).toBe(
      'buruh mogok -komunis',
    );
    expect(matchExpression('"hak asasi manusia"')).toBe('"hak asasi manusia"');
    expect(matchExpression('***')).toBeNull();
  });

  test('clamps pages to the indexed result window', () => {
    expect(clampVideoPage(0)).toBe(1);
    expect(clampVideoPage(2.9)).toBe(2);
    expect(clampVideoPage(100)).toBe(25);
    expect(clampVideoPage(Number.NaN)).toBe(1);
  });

  test('retries with typo tolerance only for short queries', () => {
    expect(fuzzyEligible(matchExpression('perburuhn')!)).toBe(true);
    expect(fuzzyEligible(matchExpression('"hak asasi manusia"')!)).toBe(true);
    expect(fuzzyEligible(matchExpression('satu dua tiga empat lima enam')!)).toBe(true);
    expect(fuzzyEligible(matchExpression('satu dua tiga empat lima enam tujuh')!)).toBe(false);
    expect(fuzzyEligible(matchExpression('"satu dua tiga empat lima enam tujuh"')!)).toBe(false);
    expect(fuzzyEligible(matchExpression('satu dua tiga empat lima enam tujuh -delapan')!)).toBe(false);
  });
});
