import { describe, expect, test } from 'bun:test';
import { galleryHref, parseBookParam } from './gallery';

describe('parseBookParam', () => {
  test('accepts a positive integer id only', () => {
    expect(parseBookParam('38847')).toBe(38847);
    for (const bad of [null, '', '0', '-3', '1.5', '1e3', 'abc', '007', '99999999999999999999']) {
      expect(parseBookParam(bad)).toBeUndefined();
    }
  });
});

describe('galleryHref', () => {
  test('omits what is default and keeps the book filter on every page', () => {
    expect(galleryHref(1)).toBe('/galeri/');
    expect(galleryHref(3)).toBe('/galeri/?page=3');
    expect(galleryHref(1, 12)).toBe('/galeri/?book=12');
    expect(galleryHref(2, 12)).toBe('/galeri/?book=12&page=2');
  });
});
