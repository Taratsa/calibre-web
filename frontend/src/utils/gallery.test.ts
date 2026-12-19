import { describe, expect, test } from 'bun:test';
import { galleryHref, parseBookParam, parsePhoto, photoAlt } from './gallery';

const pdf = { id: 3, book: 9, title: 'Majalah Tempo', page: 12, width: 900, height: 600, score: 0.93 };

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

describe('parsePhoto', () => {
  test('a record without format and alt is a PDF photo with no author text', () => {
    expect(parsePhoto(pdf)).toMatchObject({ format: 'pdf', alt: '', score: 0.93 });
  });

  test('keeps an EPUB image with a null score and tidies its alt text', () => {
    const photo = parsePhoto({ ...pdf, format: 'epub', score: null, alt: '  Peta \n  Jawa  ' });
    expect(photo).toMatchObject({ format: 'epub', score: null, alt: 'Peta Jawa' });
  });

  test('rejects what the contract does not allow', () => {
    expect(parsePhoto({ ...pdf, format: 'djvu' })).toBeNull();
    expect(parsePhoto({ ...pdf, alt: 5 })).toBeNull();
    expect(parsePhoto({ ...pdf, score: 'high' })).toBeNull();
    expect(parsePhoto({ ...pdf, score: undefined })).toBeNull();
    expect(parsePhoto({ ...pdf, page: 0 })).toBeNull();
  });
});

describe('photoAlt', () => {
  const epub = { ...pdf, format: 'epub' as const, page: 4, score: null, alt: '' };

  test('is never empty and says where an image without author text came from', () => {
    expect(photoAlt({ ...pdf, format: 'pdf', alt: '' })).toBe('Foto dari halaman 12 buku Majalah Tempo');
    expect(photoAlt(epub)).toBe('Gambar ke-4 dari buku Majalah Tempo');
    expect(photoAlt({ ...epub, alt: ' \n\t ' })).toBe('Gambar ke-4 dari buku Majalah Tempo');
  });

  test('puts the author text first and the place after it', () => {
    expect(photoAlt({ ...epub, alt: 'Peta  Pulau\nJawa' })).toBe('Peta Pulau Jawa (gambar ke-4, Majalah Tempo)');
    expect(photoAlt({ ...pdf, format: 'pdf', alt: 'Presiden berpidato' })).toBe('Presiden berpidato (halaman 12, Majalah Tempo)');
  });

  test('cuts a long author text on a word and marks the cut', () => {
    const long = Array.from({ length: 80 }, (_, i) => `kata${i}`).join(' ');
    const alt = photoAlt({ ...epub, alt: long });
    const own = alt.slice(0, alt.indexOf(' (gambar ke-4'));
    expect(own.length).toBeLessThanOrEqual(201);
    expect(own.endsWith('…')).toBe(true);
    expect(long.startsWith(own.slice(0, -1))).toBe(true);
    expect(long[own.length - 1]).toBe(' ');
  });

  test('keeps a long unbroken string within the cap', () => {
    const own = photoAlt({ ...epub, alt: 'x'.repeat(500) }).split(' (')[0];
    expect(own.length).toBe(201);
  });
});
