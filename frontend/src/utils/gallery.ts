// Galeri: photographs the backend detected on the pages of the library's PDFs, and the images embedded in its EPUBs
// (rust/backend/src/gallery.rs). GET /api/gallery?page=N (24 per page, newest book first) -> { total, items },
// GET /api/gallery/<id> -> Photo, GET /api/gallery/<id>/image[?size=sm] -> the image as WebP. A 404 means a missing photo or a disabled gallery.

import { decodeHTML } from 'entities';
import { isUnknownAuthor, isUnknownPublisher } from './authors';

export const GALLERY_PAGE_SIZE = 24;
/** Longest side of the grid thumbnail the backend serves for `?size=sm`. */
export const THUMB_EDGE = 480;

export type PhotoFormat = 'pdf' | 'epub';

export interface Photo {
  id: number;
  book: number;
  title: string;
  /** The PDF page for `pdf`; the 1-based position of the image in the book (spine order) for `epub`. */
  page: number;
  width: number;
  height: number;
  /** Detector confidence in 0..1, or null when a whole embedded EPUB image was kept without a detector. */
  score: number | null;
  format: PhotoFormat;
  /** The EPUB author's own alt text or figure caption; always "" for a PDF. Untrusted text: never `set:html`. */
  alt: string;
}

export interface GalleryPage {
  total: number;
  items: Photo[];
}

export type Fetched<T> = { status: 'ok'; value: T } | { status: 'missing' } | { status: 'unavailable' };

export function backendUrl(): string {
  return process.env.BACKEND_URL || 'http://calibre-web-automated:8084';
}

const isPositiveInt = (value: unknown): value is number => Number.isSafeInteger(value) && (value as number) > 0;
const isNonNegativeInt = (value: unknown): value is number => Number.isSafeInteger(value) && (value as number) >= 0;

/** A backend photo record, or null when any field is not what the contract promises. */
export function parsePhoto(raw: unknown): Photo | null {
  if (typeof raw !== 'object' || raw === null) return null;
  const r = raw as Record<string, unknown>;
  if (!isPositiveInt(r.id) || !isPositiveInt(r.book) || !isPositiveInt(r.page)) return null;
  if (!isPositiveInt(r.width) || !isPositiveInt(r.height)) return null;
  if (r.score !== null && (typeof r.score !== 'number' || !Number.isFinite(r.score))) return null;
  if (r.format !== undefined && r.format !== 'pdf' && r.format !== 'epub') return null;
  if (r.alt !== undefined && typeof r.alt !== 'string') return null;
  const title = typeof r.title === 'string' ? r.title.trim() : '';
  return {
    id: r.id,
    book: r.book,
    title: title || `Buku #${r.book}`,
    page: r.page,
    width: r.width,
    height: r.height,
    score: r.score === null ? null : Math.min(1, Math.max(0, r.score as number)),
    format: r.format === 'epub' ? 'epub' : 'pdf',
    alt: normalizeText((r.alt as string | undefined) ?? ''),
  };
}

const normalizeText = (value: string): string => value.replace(/\s+/g, ' ').trim();

/** The longest author alt text kept in an `alt` attribute; longer text is cut on a word and ends in "…". */
export const ALT_MAX = 200;

export function clipText(value: string, max = ALT_MAX): string {
  const text = normalizeText(value);
  if (text.length <= max) return text;
  const cut = text.slice(0, max);
  const space = cut.lastIndexOf(' ');
  // A single huge word has no boundary to cut on: keep the hard cut.
  const head = space >= max / 2 ? cut.slice(0, space) : cut;
  return `${head.replace(/[\s,.;:!?–-]+$/, '')}…`;
}

/** Where in the book a photo sits: "halaman 5" for a PDF, "gambar ke-5" for an EPUB. */
export const photoPlace = (photo: Pick<Photo, 'format' | 'page'>): string =>
  photo.format === 'epub' ? `gambar ke-${photo.page}` : `halaman ${photo.page}`;

/** A non-empty Indonesian description for `alt`: the author's text when there is one, else where the image came from. */
export function photoAlt(photo: Pick<Photo, 'format' | 'page' | 'title' | 'alt'>): string {
  const title = normalizeText(photo.title);
  const own = clipText(photo.alt);
  if (own) return `${own} (${photoPlace(photo)}, ${title})`;
  return photo.format === 'epub'
    ? `Gambar ke-${photo.page} dari buku ${title}`
    : `Foto dari halaman ${photo.page} buku ${title}`;
}

/** schema.org `creator` of a photo: the book's authors, or its publisher when no real author is recorded. */
export type PhotoCreator = { '@type': 'Person' | 'Organization'; name: string; url?: string };

/**
 * Who the structured data credits as creator. The picture's own maker is not recorded, so by decision (2026-12-21) the
 * book's authors stand in for it, and the publisher when every author is a placeholder ("Tidak diketahui", "Unknown").
 * Returns null when there is nothing real to name, so no `creator` is claimed. Names are decoded once (the catalogue
 * stores HTML entities) and the JSON-LD writer escapes them.
 */
export function photoCreators(
  authors: { id: number; name: string }[],
  publisher: { id: number; name: string } | null,
  site: string,
): PhotoCreator[] | null {
  const real = authors
    // Calibre stores a comma inside a name as `|`.
    .map((author) => ({ id: author.id, name: decodeHTML(author.name).replace(/\s*\|\s*/g, ', ').replace(/\s+/g, ' ').trim() }))
    // A name with no letter ("1667-1745.", a life-dates fragment some records carry as an author) names nobody.
    .filter((author) => /\p{L}/u.test(author.name) && !isUnknownAuthor(author.name) && !/^(anonim|dkk\.?)$/i.test(author.name));
  if (real.length > 0) {
    return real.map((author) => ({ '@type': 'Person', name: author.name, url: `${site}/author/${author.id}/` }));
  }
  const name = publisher ? decodeHTML(publisher.name).replace(/\s+/g, ' ').trim() : '';
  if (!publisher || !name || isUnknownPublisher(name)) return null;
  return [{ '@type': 'Organization', name, url: `${site}/publisher/${publisher.id}/` }];
}

/**
 * The meta description of a photo's page: where it sits, which book and when it came out (`year`: a trusted four-digit
 * year from `reliablePubdate`, or null) and, when known, the author's own caption. The book's author is not named: who
 * wrote the book is not who made the picture.
 */
export function photoDescription(
  photo: Pick<Photo, 'format' | 'page' | 'title' | 'alt' | 'width' | 'height'>,
  year: string | null,
): string {
  const book = `buku “${normalizeText(photo.title)}”${year ? ` terbit ${year}` : ''}`;
  const own = clipText(photo.alt, 150);
  if (own) return `${own} (${photoPlace(photo)} ${book}, Pustaka Taratsa).`;
  const what = photo.format === 'epub' ? `Gambar ke-${photo.page}` : `Foto dari halaman ${photo.page}`;
  return `${what} ${book} di koleksi Pustaka Taratsa, ukuran ${photo.width}×${photo.height} piksel.`;
}

export function parseGalleryPage(raw: unknown): GalleryPage | null {
  if (typeof raw !== 'object' || raw === null) return null;
  const r = raw as Record<string, unknown>;
  if (!Number.isSafeInteger(r.total) || (r.total as number) < 0 || !Array.isArray(r.items)) return null;
  const items: Photo[] = [];
  for (const entry of r.items) {
    const photo = parsePhoto(entry);
    if (!photo) return null;
    items.push(photo);
  }
  return { total: r.total as number, items };
}

/** `?page=` as a 1-based page number; anything that is not a positive integer is the first page. */
export function parsePageParam(value: string | null): number {
  if (!value || !/^[1-9]\d*$/.test(value)) return 1;
  const page = Number(value);
  return Number.isSafeInteger(page) ? page : 1;
}

/** Longest side of the backend's `?size=` variants (rust/backend/src/gallery.rs). */
const MEDIUM_EDGE = 960;

function scaledSize(photo: Pick<Photo, 'width' | 'height'>, edge: number): { width: number; height: number } {
  const longest = Math.max(photo.width, photo.height);
  if (longest <= edge) return { width: photo.width, height: photo.height };
  const scale = edge / longest;
  return { width: Math.max(1, Math.round(photo.width * scale)), height: Math.max(1, Math.round(photo.height * scale)) };
}

/** Pixel size of the `?size=sm` thumbnail: the crop scaled down to THUMB_EDGE on its longest side, never up. */
export function thumbSize(photo: Pick<Photo, 'width' | 'height'>): { width: number; height: number } {
  return scaledSize(photo, THUMB_EDGE);
}

export const photoPath = (id: number): string => `/galeri/${id}/`;
export const photoImagePath = (id: number, size?: 'sm' | 'md'): string =>
  `/galeri/${id}/image${size ? `?size=${size}` : ''}`;

/** Responsive candidates for the detail page, or nothing when the original is already the smallest variant. */
export function photoSrcset(photo: Pick<Photo, 'id' | 'width' | 'height'>): string | undefined {
  const longest = Math.max(photo.width, photo.height);
  const variants = ([['sm', THUMB_EDGE], ['md', MEDIUM_EDGE]] as const)
    .filter(([, edge]) => edge < longest)
    .map(([size, edge]) => `${photoImagePath(photo.id, size)} ${scaledSize(photo, edge).width}w`);
  return variants.length ? [...variants, `${photoImagePath(photo.id)} ${photo.width}w`].join(', ') : undefined;
}

/** The slot the detail image occupies: never wider than the file, the column, or what 80vh of height allows. */
export function photoSizes(photo: Pick<Photo, 'width' | 'height'>): string {
  const limit = `${photo.width}px, ${((80 * photo.width) / photo.height).toFixed(1)}vh`;
  return `(max-width: 900px) min(${limit}, calc(100vw - 3.5rem)), min(${limit}, calc(100vw - 26rem))`;
}

async function getJson<T>(
  path: string, parse: (raw: unknown) => T | null, timeoutMs: number, signal?: AbortSignal,
): Promise<Fetched<T>> {
  if (signal?.aborted) return { status: 'unavailable' };
  try {
    const timeout = AbortSignal.timeout(timeoutMs);
    const response = await fetch(new URL(path, backendUrl()), {
      headers: { accept: 'application/json' },
      signal: signal ? AbortSignal.any([timeout, signal]) : timeout,
    });
    if (response.status === 404) return { status: 'missing' };
    if (!response.ok) return { status: 'unavailable' };
    const value = parse(await response.json());
    return value === null ? { status: 'unavailable' } : { status: 'ok', value };
  } catch {
    return { status: 'unavailable' };
  }
}

/** A decade filter: the first year of the decade (1960 = 1960-1969), or `none` for books without a trusted year. */
export type DecadeFilter = number | 'none';

/** `?decade=` as a filter, or undefined when it is absent or not a decade the gallery can have (1800s-2020s). */
export function parseDecadeParam(value: string | null): DecadeFilter | undefined {
  if (value === 'none') return 'none';
  if (!value || !/^(18|19|20)\d0$/.test(value)) return undefined;
  const decade = Number(value);
  return decade >= 1800 && decade <= 2020 ? decade : undefined;
}

export interface GalleryQuery {
  /** Only this book's photographs. */
  book?: number;
  /** Only photographs whose book metadata or EPUB caption contains every word of this query. */
  q?: string;
  /** Only photographs of books published in this decade. */
  decade?: DecadeFilter;
  /** Leave this photo out (the one the visitor is already looking at). */
  exclude?: number;
  /** One photograph per book, newest book first (the homepage strip), instead of every photograph. */
  perBook?: boolean;
}

export const fetchGalleryPage = (
  page: number, query: GalleryQuery = {}, timeoutMs = 5000, signal?: AbortSignal,
): Promise<Fetched<GalleryPage>> => {
  const params = new URLSearchParams({ page: String(page) });
  if (query.book) params.set('book', String(query.book));
  if (query.q) params.set('q', query.q);
  if (query.decade !== undefined) params.set('decade', String(query.decade));
  if (query.exclude) params.set('exclude', String(query.exclude));
  if (query.perBook) params.set('per_book', '1');
  return getJson(`/api/gallery?${params}`, parseGalleryPage, timeoutMs, signal);
};

/** `?book=` as a book id, or undefined when it is absent or not a positive integer. */
export function parseBookParam(value: string | null): number | undefined {
  if (!value || !/^[1-9]\d*$/.test(value)) return undefined;
  const id = Number(value);
  return Number.isSafeInteger(id) ? id : undefined;
}

/** How many photographs come from books of each decade (`GET /api/gallery/decades`). */
export interface DecadeCounts {
  /** `[first year of the decade, photo count]`, oldest first. */
  decades: [number, number][];
  /** Photos whose book has no trusted publication year. */
  undated: number;
  total: number;
}

export function parseDecades(raw: unknown): DecadeCounts | null {
  if (typeof raw !== 'object' || raw === null) return null;
  const r = raw as Record<string, unknown>;
  if (!Array.isArray(r.decades) || !isNonNegativeInt(r.undated) || !isNonNegativeInt(r.total)) return null;
  const decades: [number, number][] = [];
  for (const entry of r.decades) {
    if (!Array.isArray(entry) || entry.length !== 2) return null;
    const [decade, count] = entry as unknown[];
    if (!Number.isSafeInteger(decade) || !isPositiveInt(count)) return null;
    if ((decade as number) % 10 !== 0 || parseDecadeParam(String(decade)) === undefined) return null;
    decades.push([decade as number, count as number]);
  }
  return { decades, undated: r.undated as number, total: r.total as number };
}

export const fetchDecades = (timeoutMs = 4000, signal?: AbortSignal): Promise<Fetched<DecadeCounts>> =>
  getJson('/api/gallery/decades', parseDecades, timeoutMs, signal);

/** The grid's URL for a page of the whole gallery, one book's photographs, one decade or a gallery search. */
export function galleryHref(page: number, book?: number, decade?: DecadeFilter, q?: string): string {
  const params = new URLSearchParams();
  if (book) params.set('book', String(book));
  if (decade !== undefined) params.set('decade', String(decade));
  if (q) params.set('q', q);
  if (page > 1) params.set('page', String(page));
  const query = params.toString();
  return query ? `/galeri/?${query}` : '/galeri/';
}

/** One photo of the sitemap listing (`GET /api/gallery/sitemap`): no image bytes, only what an entry needs. */
export interface SitemapPhoto {
  id: number;
  book: number;
  page: number;
  format: PhotoFormat;
  width: number;
  height: number;
  alt: string;
  title: string;
}

export interface SitemapPage {
  total: number;
  pageSize: number;
  items: SitemapPhoto[];
}

export function parseSitemapPage(raw: unknown): SitemapPage | null {
  if (typeof raw !== 'object' || raw === null) return null;
  const r = raw as Record<string, unknown>;
  if (!Number.isSafeInteger(r.total) || !isPositiveInt(r.page_size) || !Array.isArray(r.items)) return null;
  const items: SitemapPhoto[] = [];
  for (const entry of r.items) {
    if (typeof entry !== 'object' || entry === null) return null;
    const e = entry as Record<string, unknown>;
    if (!isPositiveInt(e.id) || !isPositiveInt(e.book) || !isPositiveInt(e.page)) return null;
    if (!isPositiveInt(e.width) || !isPositiveInt(e.height)) return null;
    if (e.format !== 'pdf' && e.format !== 'epub') return null;
    if (typeof e.alt !== 'string' || typeof e.title !== 'string') return null;
    items.push({
      id: e.id, book: e.book, page: e.page, format: e.format, width: e.width, height: e.height,
      alt: normalizeText(e.alt), title: normalizeText(e.title) || `Buku #${e.book}`,
    });
  }
  return { total: r.total as number, pageSize: r.page_size, items };
}

export const fetchSitemapPage = (page: number, timeoutMs = 30000): Promise<Fetched<SitemapPage>> =>
  getJson(`/api/gallery/sitemap?page=${page}`, parseSitemapPage, timeoutMs);

/** Every visible book with a photograph and how many it has, plus how many photos the sitemap will list. */
export interface BookCounts {
  /** book id -> number of photos, all of them (the book's own gallery shows the weak ones too). */
  counts: Map<number, number>;
  indexable: number;
  sitemapPageSize: number;
}

export function parseBookCounts(raw: unknown): BookCounts | null {
  if (typeof raw !== 'object' || raw === null) return null;
  const r = raw as Record<string, unknown>;
  if (!Array.isArray(r.books) || !Number.isSafeInteger(r.indexable) || !isPositiveInt(r.sitemap_page_size)) return null;
  const counts = new Map<number, number>();
  for (const pair of r.books) {
    if (!Array.isArray(pair) || !isPositiveInt(pair[0]) || !isPositiveInt(pair[1])) return null;
    counts.set(pair[0], pair[1]);
  }
  return { counts, indexable: r.indexable as number, sitemapPageSize: r.sitemap_page_size };
}

export const fetchBookCounts = (timeoutMs = 5000): Promise<Fetched<BookCounts>> =>
  getJson('/api/gallery/books', parseBookCounts, timeoutMs);

export const fetchPhoto = (id: number, timeoutMs = 5000, signal?: AbortSignal): Promise<Fetched<Photo>> =>
  getJson(`/api/gallery/${id}`, parsePhoto, timeoutMs, signal);
