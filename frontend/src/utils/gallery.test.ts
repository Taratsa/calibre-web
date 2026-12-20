import { describe, expect, test } from 'bun:test';
import {
  bookCredit,
  galleryHref,
  parseBookCounts,
  parseBookParam,
  parsePhoto,
  parseSitemapPage,
  photoAlt,
  photoDescription,
} from './gallery';
import { galleryChunkCount, galleryChunkPath, renderGallerySitemap } from './gallery-sitemap';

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

describe('indexable', () => {
  // The numbers are in gallery.rs `indexable!`; this only pins how the page reads the flag it is given.
  test('is read from the backend, and a backend that does not send it is read as indexable', () => {
    expect(parsePhoto({ ...pdf, indexable: false })?.indexable).toBe(false);
    expect(parsePhoto({ ...pdf, indexable: true })?.indexable).toBe(true);
    expect(parsePhoto(pdf)?.indexable).toBe(true);
  });
});

describe('bookCredit', () => {
  const none = { authors: [], year: null, publisher: null };

  test('names up to three authors, then "dkk.", with the year', () => {
    expect(bookCredit({ ...none, authors: ['Tan Malaka'], year: '1948' })).toBe('karya Tan Malaka (1948)');
    expect(bookCredit({ ...none, authors: ['A', 'B'] })).toBe('karya A dan B');
    expect(bookCredit({ ...none, authors: ['A', 'B', 'C'], year: '1950' })).toBe('karya A, B dan C (1950)');
    expect(bookCredit({ ...none, authors: ['A', 'B', 'C', 'D'] })).toBe('karya A, B dan C dkk.');
  });

  test('falls back to the year alone, or to nothing, and ignores blank names', () => {
    expect(bookCredit({ ...none, year: '1965' })).toBe('terbit 1965');
    expect(bookCredit(none)).toBe('');
    expect(bookCredit({ ...none, authors: ['  ', ''] })).toBe('');
  });
});

describe('photoDescription', () => {
  const context = { authors: ['Tan Malaka'], year: '1948', publisher: null };

  test('says where the photo is and whose book it is, without an author caption', () => {
    expect(photoDescription({ ...pdf, format: 'pdf', alt: '' }, context)).toBe(
      'Foto dari halaman 12 buku “Majalah Tempo” karya Tan Malaka (1948) di koleksi Pustaka Taratsa, ukuran 900×600 piksel.',
    );
  });

  test('leads with the author caption when there is one and drops the size', () => {
    const text = photoDescription({ ...pdf, format: 'epub', page: 4, alt: 'Peta Jawa' }, context);
    expect(text).toBe('Peta Jawa (gambar ke-4 buku “Majalah Tempo” karya Tan Malaka (1948), Pustaka Taratsa).');
  });

  test('is still a sentence for a book the catalogue does not know', () => {
    expect(photoDescription({ ...pdf, format: 'pdf', alt: '' }, { authors: [], year: null, publisher: null })).toBe(
      'Foto dari halaman 12 buku “Majalah Tempo” di koleksi Pustaka Taratsa, ukuran 900×600 piksel.',
    );
  });
});

describe('the sitemap listing', () => {
  const item = { id: 5, book: 9, page: 3, format: 'pdf', width: 800, height: 600, alt: '', title: 'Buku & <Foto>' };

  test('parses a page and rejects anything off the contract', () => {
    expect(parseSitemapPage({ total: 1, page_size: 10000, items: [item] })?.items[0]).toMatchObject({ id: 5, title: 'Buku & <Foto>' });
    expect(parseSitemapPage({ total: 1, page_size: 10000, items: [{ ...item, format: 'djvu' }] })).toBeNull();
    expect(parseSitemapPage({ total: 1, page_size: 0, items: [] })).toBeNull();
    expect(parseSitemapPage({ total: 1, page_size: 10, items: [{ ...item, id: 0 }] })).toBeNull();
  });

  test('renders the photo page with its image, escaped, and only the entries it was given', () => {
    const xml = renderGallerySitemap([item as never]);
    expect(xml).toContain('<loc>https://pustaka.taratsa.id/galeri/5/</loc>');
    expect(xml).toContain('<image:loc>https://pustaka.taratsa.id/galeri/5/image</image:loc>');
    expect(xml).toContain('<image:title>Buku &amp; &lt;Foto&gt;</image:title>');
    expect(xml).not.toContain('<Foto>');
    expect(renderGallerySitemap([])).toBe(
      '<?xml version="1.0" encoding="UTF-8"?><urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9" xmlns:image="http://www.google.com/schemas/sitemap-image/1.1"></urlset>\n',
    );
  });

  test('strips control characters XML 1.0 forbids from an OCR caption', () => {
    const xml = renderGallerySitemap([{ ...item, alt: 'Presiden\u0000 \u0008berpidato\u000b' } as never]);
    expect(xml).toContain('Presiden berpidato');
    expect(xml).not.toMatch(/[\u0000-\u0008\u000b\u000c\u000e-\u001f]/);
  });

  test('needs one file per page of photos, and none when nothing qualifies', () => {
    expect(galleryChunkCount(0, 10000)).toBe(0);
    expect(galleryChunkCount(1, 10000)).toBe(1);
    expect(galleryChunkCount(10000, 10000)).toBe(1);
    expect(galleryChunkCount(10001, 10000)).toBe(2);
    expect(galleryChunkPath(3)).toBe('/sitemaps/galeri-3.xml');
  });
});

describe('parseBookCounts', () => {
  test('maps each book to its photo count', () => {
    const parsed = parseBookCounts({ books: [[1, 5], [2, 3]], indexable: 6, sitemap_page_size: 10000 });
    expect(parsed?.counts.get(2)).toBe(3);
    expect(parsed?.indexable).toBe(6);
    expect(parseBookCounts({ books: [[1, 0]], indexable: 0, sitemap_page_size: 10000 })).toBeNull();
    expect(parseBookCounts({ books: [], indexable: 'x', sitemap_page_size: 10000 })).toBeNull();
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
