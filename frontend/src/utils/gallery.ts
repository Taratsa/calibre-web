// Galeri: photographs the backend detected on the pages of the library's PDFs, and the images embedded in its EPUBs
// (rust/backend/src/gallery.rs). GET /api/gallery?page=N (24 per page, newest book first) -> { total, items },
// GET /api/gallery/<id> -> Photo, GET /api/gallery/<id>/image[?size=sm] -> the image as WebP. A 404 means a missing photo or a disabled gallery.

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

/** Pixel size of the `?size=sm` thumbnail: the crop scaled down to THUMB_EDGE on its longest side, never up. */
export function thumbSize(photo: Pick<Photo, 'width' | 'height'>): { width: number; height: number } {
  const longest = Math.max(photo.width, photo.height);
  if (longest <= THUMB_EDGE) return { width: photo.width, height: photo.height };
  const scale = THUMB_EDGE / longest;
  return { width: Math.max(1, Math.round(photo.width * scale)), height: Math.max(1, Math.round(photo.height * scale)) };
}

export const photoPath = (id: number): string => `/galeri/${id}/`;
export const photoImagePath = (id: number, size?: 'sm'): string => `/galeri/${id}/image${size ? `?size=${size}` : ''}`;

/** Page numbers to link: the first, the last and one either side of the current page, with '…' for each gap. */
export function pageWindow(page: number, totalPages: number): (number | '…')[] {
  const pages: (number | '…')[] = [];
  for (let i = 1; i <= totalPages; i++) {
    if (i === 1 || i === totalPages || Math.abs(i - page) <= 1) pages.push(i);
    else if (pages[pages.length - 1] !== '…') pages.push('…');
  }
  return pages;
}

async function getJson<T>(path: string, parse: (raw: unknown) => T | null, timeoutMs: number): Promise<Fetched<T>> {
  try {
    const response = await fetch(new URL(path, backendUrl()), {
      headers: { accept: 'application/json' },
      signal: AbortSignal.timeout(timeoutMs),
    });
    if (response.status === 404) return { status: 'missing' };
    if (!response.ok) return { status: 'unavailable' };
    const value = parse(await response.json());
    return value === null ? { status: 'unavailable' } : { status: 'ok', value };
  } catch {
    return { status: 'unavailable' };
  }
}

export interface GalleryQuery {
  /** Only this book's photographs. */
  book?: number;
  /** Leave this photo out (the one the visitor is already looking at). */
  exclude?: number;
}

export const fetchGalleryPage = (page: number, query: GalleryQuery = {}, timeoutMs = 5000): Promise<Fetched<GalleryPage>> => {
  const params = new URLSearchParams({ page: String(page) });
  if (query.book) params.set('book', String(query.book));
  if (query.exclude) params.set('exclude', String(query.exclude));
  return getJson(`/api/gallery?${params}`, parseGalleryPage, timeoutMs);
};

/** `?book=` as a book id, or undefined when it is absent or not a positive integer. */
export function parseBookParam(value: string | null): number | undefined {
  if (!value || !/^[1-9]\d*$/.test(value)) return undefined;
  const id = Number(value);
  return Number.isSafeInteger(id) ? id : undefined;
}

/** The grid's URL for a page of the whole gallery, or of one book's photographs. */
export function galleryHref(page: number, book?: number): string {
  const params = new URLSearchParams();
  if (book) params.set('book', String(book));
  if (page > 1) params.set('page', String(page));
  const query = params.toString();
  return query ? `/galeri/?${query}` : '/galeri/';
}

export const fetchPhoto = (id: number, timeoutMs = 5000): Promise<Fetched<Photo>> =>
  getJson(`/api/gallery/${id}`, parsePhoto, timeoutMs);
