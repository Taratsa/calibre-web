import {
  clampVideoPage,
  matchExpression,
  videoFulltextHref,
} from './video-fulltext';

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

  test('builds encoded search and bounded pager URLs', () => {
    expect(videoFulltextHref('hak asasi manusia')).toBe(
      '/search/video/?q=hak+asasi+manusia',
    );
    expect(videoFulltextHref('a & b', 3)).toBe(
      '/search/video/?q=a+%26+b&page=3',
    );
    expect(videoFulltextHref('', 100)).toBe('/search/video/?page=25');
  });
});
