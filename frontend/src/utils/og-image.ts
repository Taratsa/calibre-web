import { createRequire } from 'node:module';
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import satori from 'satori';
import { FilterType, Transformer } from '@napi-rs/image';
import type { BookSummary } from '~/data/types';

const require = createRequire(import.meta.url);
const WIDTH = 1200;
const HEIGHT = 630;
const MAX_COVER_BYTES = 5 * 1024 * 1024;

const fonts = [
  {
    name: 'Noto Sans',
    data: readFileSync(require.resolve('@fontsource/noto-sans/files/noto-sans-latin-400-normal.woff')),
    weight: 400 as const,
    style: 'normal' as const,
  },
  {
    name: 'Noto Sans',
    data: readFileSync(require.resolve('@fontsource/noto-sans/files/noto-sans-latin-700-normal.woff')),
    weight: 700 as const,
    style: 'normal' as const,
  },
];

type SatoriElement = {
  type: string;
  props: Record<string, unknown>;
};

function element(type: string, props: Record<string, unknown>): SatoriElement {
  return { type, props };
}

function text(value: string, style: Record<string, unknown>): SatoriElement {
  return element('div', { style, children: value });
}

function trimText(value: string, maxLength: number): string {
  const normalized = value.trim();
  return normalized.length > maxLength
    ? `${normalized.slice(0, maxLength - 1).trimEnd()}…`
    : normalized;
}

function coverElement(book: BookSummary, coverDataUri: string | null): SatoriElement {
  if (coverDataUri) {
    return element('img', {
      src: coverDataUri,
      width: 340,
      height: 534,
      style: { width: 340, height: 534, objectFit: 'cover' },
    });
  }

  return element('div', {
    style: {
      width: 340,
      height: 534,
      display: 'flex',
      alignItems: 'center',
      justifyContent: 'center',
      backgroundColor: '#e5e7eb',
      color: '#6b7280',
      fontSize: 72,
      fontWeight: 700,
    },
    children: trimText(book.title, 2).toUpperCase(),
  });
}

export function bookOgTemplate(book: BookSummary, coverDataUri: string | null): SatoriElement {
  const authors = book.authors.map((author) => author.name).join(' · ');
  const tags = book.tags.slice(0, 3).join(' · ');

  return element('div', {
    style: {
      width: '100%',
      height: '100%',
      display: 'flex',
      padding: 48,
      backgroundColor: '#fafaf7',
      color: '#1f1f1f',
      fontFamily: 'Noto Sans',
    },
    children: [
      element('div', {
        style: {
          width: 340,
          height: 534,
          display: 'flex',
          flexShrink: 0,
          overflow: 'hidden',
          borderRadius: 8,
          backgroundColor: '#e5e7eb',
        },
        children: coverElement(book, coverDataUri),
      }),
      element('div', {
        style: {
          width: 716,
          height: 534,
          display: 'flex',
          flexDirection: 'column',
          justifyContent: 'space-between',
          marginLeft: 48,
          paddingTop: 8,
          paddingBottom: 8,
        },
        children: [
          text('PUSTAKA TARATSA', {
            color: '#b91c1c',
            fontSize: 24,
            fontWeight: 700,
            letterSpacing: 2,
          }),
          element('div', {
            style: {
              display: 'flex',
              flexDirection: 'column',
              flexGrow: 1,
              justifyContent: 'center',
              paddingTop: 24,
              paddingBottom: 24,
            },
            children: [
              text(trimText(book.title, 115), {
                fontSize: 44,
                lineHeight: 1.12,
                fontWeight: 700,
              }),
              authors
                ? text(trimText(authors, 110), {
                    marginTop: 24,
                    color: '#4b5563',
                    fontSize: 24,
                    lineHeight: 1.2,
                  })
                : null,
            ].filter((child): child is SatoriElement => child !== null),
          }),
          element('div', {
            style: {
              display: 'flex',
              flexDirection: 'column',
              paddingTop: 20,
              borderTopWidth: 2,
              borderTopStyle: 'solid',
              borderTopColor: '#e5e7eb',
            },
            children: [
              text(tags ? trimText(tags, 105) : 'Perpustakaan digital nirlaba dan nonkomersial', {
                color: '#6b7280',
                fontSize: 18,
                lineHeight: 1.2,
              }),
              text('pustaka.taratsa.id', {
                marginTop: 10,
                color: '#b91c1c',
                fontSize: 18,
                fontWeight: 700,
              }),
            ],
          }),
        ],
      }),
    ],
  });
}

/** A card with no cover: the home page, the entity directory and one name's page. */
export interface CardOg {
  /** Small red label above the title, e.g. `TOKOH`. */
  kicker: string;
  title: string;
  subtitle?: string;
  /** Grey line above the address, e.g. `1.234 buku · 5.678 sebutan`. */
  detail?: string;
  /** Path shown under the site name, e.g. `/entitas/tokoh/sukarno/`. */
  path?: string;
}

function cardTitleSize(title: string): number {
  if (title.length <= 24) return 84;
  if (title.length <= 48) return 64;
  return 48;
}

export function cardOgTemplate(card: CardOg): SatoriElement {
  const title = trimText(card.title, 90);
  return element('div', {
    style: {
      width: '100%',
      height: '100%',
      display: 'flex',
      flexDirection: 'column',
      justifyContent: 'space-between',
      padding: 64,
      backgroundColor: '#fafaf7',
      color: '#1f1f1f',
      fontFamily: 'Noto Sans',
    },
    children: [
      text('PUSTAKA TARATSA', { color: '#b91c1c', fontSize: 28, fontWeight: 700, letterSpacing: 3 }),
      element('div', {
        style: { display: 'flex', flexDirection: 'column', flexGrow: 1, justifyContent: 'center' },
        children: [
          text(card.kicker.toUpperCase(), { color: '#6b7280', fontSize: 26, fontWeight: 700, letterSpacing: 2 }),
          text(title, { marginTop: 16, fontSize: cardTitleSize(title), lineHeight: 1.1, fontWeight: 700 }),
          card.subtitle
            ? text(trimText(card.subtitle, 160), { marginTop: 28, color: '#4b5563', fontSize: 30, lineHeight: 1.3 })
            : null,
        ].filter((child): child is SatoriElement => child !== null),
      }),
      element('div', {
        style: {
          display: 'flex',
          flexDirection: 'column',
          paddingTop: 24,
          borderTopWidth: 2,
          borderTopStyle: 'solid',
          borderTopColor: '#e5e7eb',
        },
        children: [
          card.detail ? text(card.detail, { color: '#6b7280', fontSize: 24, lineHeight: 1.2, marginBottom: 10 }) : null,
          text(`pustaka.taratsa.id${card.path ?? ''}`, { color: '#b91c1c', fontSize: 24, fontWeight: 700 }),
        ].filter((child): child is SatoriElement => child !== null),
      }),
    ],
  });
}

async function renderTemplate(template: SatoriElement): Promise<Buffer> {
  const svg = await satori(template as never, { width: WIDTH, height: HEIGHT, fonts });

  // Adaptive row filtering is lossless and cuts the PNG to ~64% of the default encoder's bytes (359 KB -> 229 KB for
  // a book card) for ~60 ms once per cached render.
  return Transformer.fromSvg(svg).png({ filterType: FilterType.Adaptive });
}

export function renderBookOgImage(book: BookSummary, coverDataUri: string | null): Promise<Buffer> {
  return renderTemplate(bookOgTemplate(book, coverDataUri));
}

export async function fetchCoverDataUri(
  coverPath: string,
  backendUrl: string,
  signal: AbortSignal,
): Promise<string | null> {
  const coverUrl = new URL(coverPath, backendUrl);
  const response = await fetch(coverUrl, { signal });
  if (!response.ok) return null;

  const contentLength = Number(response.headers.get('content-length'));
  if (Number.isFinite(contentLength) && contentLength > MAX_COVER_BYTES) return null;

  const bytes = new Uint8Array(await response.arrayBuffer());
  if (bytes.byteLength === 0 || bytes.byteLength > MAX_COVER_BYTES) return null;

  const contentType = response.headers.get('content-type')?.split(';', 1)[0] || 'image/webp';
  if (!contentType.startsWith('image/')) return null;

  // Satori's SVG renderer does not reliably decode WebP data URIs. Normalize
  // the WebP covers served by Flask to PNG before embedding them. Bun.Image gives
  // the same pixels about 3x faster; it cannot read SVG, so the card is still
  // rasterised by @napi-rs/image.
  if (contentType === 'image/webp') {
    try {
      return await new Bun.Image(bytes).png().dataurl();
    } catch {
      return null;
    }
  }

  return `data:${contentType};base64,${Buffer.from(bytes).toString('base64')}`;
}

// A rendered card is deterministic for its inputs, and a CDN miss costs a cover fetch + satori + raster (~100 ms in
// the runtime image). Keep the finished PNGs in process, bounded by OG_CACHE_MB (default 64; 0 disables) and LRU
// order, so a repeat miss is a buffer lookup. The key covers every field the template reads plus the cover version in
// `cover_url`; a reseed recreates the process, so a stale entry cannot outlive the data it was drawn from.
const CACHE_BYTES = Math.max(0, Number(process.env.OG_CACHE_MB ?? 64) || 0) * 1024 * 1024;
const CACHE_ENTRIES = 1024;
const cache = new Map<string, Buffer>();
let cacheBytes = 0;
// Renders still running, so concurrent misses for one key share a single render and are counted once.
const pending = new Map<string, Promise<Buffer>>();

function hashKey(parts: unknown[]): string {
  return createHash('sha1').update(JSON.stringify(parts)).digest('hex');
}

function cacheKey(book: BookSummary): string {
  return hashKey([book.id, book.title, book.authors.map((author) => author.name), book.tags.slice(0, 3), book.cover_url]);
}

function evict() {
  while ((cacheBytes > CACHE_BYTES || cache.size > CACHE_ENTRIES) && cache.size > 0) {
    const [key, buffer] = cache.entries().next().value as [string, Buffer];
    cache.delete(key);
    cacheBytes -= buffer.length;
  }
}

export async function cached(key: string, render: () => Promise<Buffer>): Promise<Buffer> {
  const hit = cache.get(key);
  if (hit) {
    cache.delete(key);
    cache.set(key, hit);
    return hit;
  }
  let running = pending.get(key);
  if (!running) {
    running = render()
      .then((image) => {
        if (image.length <= CACHE_BYTES) {
          cache.set(key, image);
          cacheBytes += image.length;
          evict();
        }
        return image;
      })
      .finally(() => pending.delete(key));
    pending.set(key, running);
  }
  return running;
}

export function renderBookOgImageCached(book: BookSummary, loadCover: () => Promise<string | null>): Promise<Buffer> {
  return cached(cacheKey(book), async () => renderBookOgImage(book, await loadCover()));
}

export function renderCardOgImageCached(card: CardOg): Promise<Buffer> {
  return cached(hashKey(['card', card]), () => renderTemplate(cardOgTemplate(card)));
}
