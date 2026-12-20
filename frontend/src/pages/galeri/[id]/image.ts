import type { APIRoute } from 'astro';
import { backendUrl } from '~/utils/gallery';

// The photo crop, proxied from the Rust backend so the public URL stays on this host. The query (`?size=sm`) is
// forwarded as is, the upstream Content-Type (WebP) and ETag are passed through, a conditional request is forwarded so
// the backend can answer 304 (it still checks that the photo is visible), and the body is streamed, not buffered.
export const prerender = false;

const IMMUTABLE = 'public, max-age=86400, s-maxage=86400';

const plain = (status: number, text: string) =>
  new Response(text, {
    status,
    headers: { 'Content-Type': 'text/plain; charset=utf-8', 'Cache-Control': 'no-store' },
  });

export const GET: APIRoute = async ({ params, url, request }) => {
  const id = params.id ?? '';
  if (!/^[1-9]\d{0,15}$/.test(id)) return plain(404, 'Foto tidak ditemukan.');
  try {
    const conditional = request.headers.get('If-None-Match');
    const upstream = await fetch(new URL(`/api/gallery/${id}/image${url.search}`, backendUrl()), {
      headers: conditional ? { 'If-None-Match': conditional } : {},
      signal: AbortSignal.any([AbortSignal.timeout(15000), request.signal]),
    });
    if (upstream.status === 404) return plain(404, 'Foto tidak ditemukan.');
    const etag = upstream.headers.get('ETag');
    const cacheControl = upstream.headers.get('Cache-Control') || IMMUTABLE;
    if (upstream.status === 304) {
      return new Response(null, {
        status: 304,
        headers: { ...(etag ? { ETag: etag } : {}), 'Cache-Control': cacheControl },
      });
    }
    if (!upstream.ok || !upstream.body) return plain(502, 'Galeri tidak tersedia.');
    const type = upstream.headers.get('Content-Type');
    return new Response(upstream.body, {
      headers: {
        'Content-Type': type?.startsWith('image/') ? type : 'image/webp',
        'Cache-Control': cacheControl,
        ...(etag ? { ETag: etag } : {}),
        'X-Content-Type-Options': 'nosniff',
      },
    });
  } catch {
    return plain(503, 'Galeri tidak tersedia.');
  }
};
