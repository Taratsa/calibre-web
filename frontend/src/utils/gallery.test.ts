import { photoSizes, photoSrcset } from './gallery';
import { describe, expect, test } from 'bun:test';
import {
  galleryHref,
  parseDecadeParam,
  parseDecades,
  parseBookCounts,
  parseBookParam,
  parsePhoto,
  parseSitemapPage,
  photoAlt,
  photoCreators,
  photoDescription,
} from './gallery';
import { galleryChunkCount, galleryChunkPath, renderGallerySitemap } from './gallery-sitemap';
import { SitemapPageCache } from './gallery-sitemap-cache';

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

  test('keeps the decade filter, including "none", on every page', () => {
    expect(galleryHref(1, undefined, 1960)).toBe('/galeri/?decade=1960');
    expect(galleryHref(3, undefined, 1960)).toBe('/galeri/?decade=1960&page=3');
    expect(galleryHref(1, undefined, 'none')).toBe('/galeri/?decade=none');
    expect(galleryHref(2, 7, 1980)).toBe('/galeri/?book=7&decade=1980&page=2');
  });

  test('keeps a search query on every page and beside a decade', () => {
    expect(galleryHref(1, undefined, undefined, 'reformasi')).toBe('/galeri/?q=reformasi');
    expect(galleryHref(2, undefined, 1960, 'hak asasi')).toBe('/galeri/?decade=1960&q=hak+asasi&page=2');
  });
});

describe('parseDecadeParam', () => {
  test('accepts a decade of 1800-2029 and "none"; anything else is no filter', () => {
    expect(parseDecadeParam('1960')).toBe(1960);
    expect(parseDecadeParam('1800')).toBe(1800);
    expect(parseDecadeParam('2020')).toBe(2020);
    expect(parseDecadeParam('none')).toBe('none');
    for (const bad of [null, '', '1965', '1790', '2030', '196', '19600', 'abc', '-1960', '0x7a0', '1960 ']) {
      expect(parseDecadeParam(bad)).toBeUndefined();
    }
  });
});

describe('parseDecades', () => {
  test('reads the counts and rejects a shape off the contract', () => {
    expect(parseDecades({ decades: [[1950, 3], [1960, 9]], undated: 4, total: 16 })).toEqual({
      decades: [[1950, 3], [1960, 9]],
      undated: 4,
      total: 16,
    });
    expect(parseDecades({ decades: [], undated: 0, total: 0 })?.decades).toEqual([]);
    expect(parseDecades({ decades: [[1965, 3]], undated: 0, total: 3 })).toBeNull();
    expect(parseDecades({ decades: [[1960, 0]], undated: 0, total: 0 })).toBeNull();
    expect(parseDecades({ decades: [[1960]], undated: 0, total: 0 })).toBeNull();
    expect(parseDecades({ decades: [], undated: -1, total: 0 })).toBeNull();
    expect(parseDecades({ undated: 0, total: 0 })).toBeNull();
    expect(parseDecades(null)).toBeNull();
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

describe('photoDescription', () => {
  test('says where the photo is and when the book came out, without naming its author', () => {
    expect(photoDescription({ ...pdf, format: 'pdf', alt: '' }, '1948')).toBe(
      'Foto dari halaman 12 buku “Majalah Tempo” terbit 1948 di koleksi Pustaka Taratsa, ukuran 900×600 piksel.',
    );
  });

  test('leads with the author caption when there is one and drops the size', () => {
    const text = photoDescription({ ...pdf, format: 'epub', page: 4, alt: 'Peta Jawa' }, '1948');
    expect(text).toBe('Peta Jawa (gambar ke-4 buku “Majalah Tempo” terbit 1948, Pustaka Taratsa).');
  });

  test('is still a sentence for a book without a trusted year', () => {
    expect(photoDescription({ ...pdf, format: 'pdf', alt: '' }, null)).toBe(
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

  test('caches full pages longer than the page that is still filling', () => {
    const cache = new SitemapPageCache(2, 3600_000, 60_000);
    cache.set(0, '<full/>', true, 0);
    cache.set(1, '<partial/>', false, 0);
    expect(cache.get(0, 120_000)?.xml).toBe('<full/>');
    expect(cache.get(1, 120_000)).toBeUndefined();
    cache.set(2, '<third/>', true, 120_000);
    cache.set(3, '<fourth/>', true, 120_000);
    expect(cache.get(0, 180_000)).toBeUndefined();
  });

  test('needs one file per page of photos, and none when nothing qualifies', () => {
    expect(galleryChunkCount(0, 10000)).toBe(0);
    expect(galleryChunkCount(1, 10000)).toBe(1);
    expect(galleryChunkCount(10000, 10000)).toBe(1);
    expect(galleryChunkCount(10001, 10000)).toBe(2);
    expect(galleryChunkPath(3)).toBe('/sitemaps/galeri/3.xml');
  });
});

describe('parseBookCounts', () => {
  test('maps each book to its photo count', () => {
    const parsed = parseBookCounts({ books: [[1, 5], [2, 3]], indexable: 8, sitemap_page_size: 10000 });
    expect(parsed?.counts.get(2)).toBe(3);
    expect(parsed?.indexable).toBe(8);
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

describe('photoCreators', () => {
  const site = 'https://pustaka.taratsa.id';
  const publisher = { id: 572, name: 'Lembaga Informasi Perburuhan Sedane (LIPS)' };

  test('real authors are the creators, each linked to their page', () => {
    expect(photoCreators([{ id: 4, name: 'Soekarno' }, { id: 9, name: 'Hatta| Mohammad' }], publisher, site)).toEqual([
      { '@type': 'Person', name: 'Soekarno', url: `${site}/author/4/` },
      { '@type': 'Person', name: 'Hatta, Mohammad', url: `${site}/author/9/` },
    ]);
  });

  test('placeholder authors give way to the publisher, as on the book cards', () => {
    expect(photoCreators([{ id: 1, name: 'Tidak diketahui' }], publisher, site)).toEqual([
      { '@type': 'Organization', name: publisher.name, url: `${site}/publisher/572/` },
    ]);
    expect(photoCreators([{ id: 1, name: 'Unknown' }], publisher, site)?.[0]['@type']).toBe('Organization');
  });

  test('a name with no letters names nobody', () => {
    expect(photoCreators([{ id: 1, name: '1667-1745.' }, { id: 2, name: 'Swift' }], null, site)).toEqual([
      { '@type': 'Person', name: 'Swift', url: `${site}/author/2/` },
    ]);
  });

  test('entities are decoded once; nothing real to name returns null, so no creator is claimed', () => {
    expect(photoCreators([{ id: 3, name: 'Pramoedya &amp; Co' }], null, site)?.[0].name).toBe('Pramoedya & Co');
    expect(photoCreators([{ id: 1, name: 'Anonim' }], { id: 2, name: '[s.n.]' }, site)).toBeNull();
    expect(photoCreators([], null, site)).toBeNull();
  });
});

describe('gallery detail variants', () => {
  test('offers only variants smaller than the original, with their real widths', () => {
    expect(photoSrcset({ id: 7, width: 1200, height: 1800 })).toBe(
      '/galeri/7/image?size=sm 320w, /galeri/7/image?size=md 640w, /galeri/7/image 1200w',
    );
    expect(photoSrcset({ id: 7, width: 800, height: 400 })).toBe('/galeri/7/image?size=sm 480w, /galeri/7/image 800w');
    expect(photoSrcset({ id: 7, width: 480, height: 200 })).toBeUndefined();
    expect(photoSizes({ width: 1200, height: 1800 })).toContain('1200px, 53.3vh');
  });
});
