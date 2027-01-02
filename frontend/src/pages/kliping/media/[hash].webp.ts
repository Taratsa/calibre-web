import type { APIRoute } from 'astro';
import { backendUrl } from '~/utils/gallery';

// A clipping image, proxied from the Rust backend so its URL stays on this host. The name is the hash of the bytes.
export const prerender = false;

const plain = (status: number, text: string) =>
  new Response(text, { status, headers: { 'Content-Type': 'text/plain; charset=utf-8', 'Cache-Control': 'no-store' } });

export const GET: APIRoute = async ({ params, request }) => {
  const hash = params.hash ?? '';
  if (!/^[0-9a-f]{64}$/.test(hash)) return plain(404, 'Gambar tidak ditemukan.');
  try {
    const upstream = await fetch(new URL(`/api/clippings/media/${hash}.webp`, backendUrl()), {
      signal: AbortSignal.any([AbortSignal.timeout(15000), request.signal]),
    });
    if (upstream.status === 404) return plain(404, 'Gambar tidak ditemukan.');
    if (!upstream.ok) return plain(502, 'Gambar tidak tersedia.');
    return new Response(upstream.body, {
      headers: {
        'Content-Type': 'image/webp',
        'Cache-Control': upstream.headers.get('Cache-Control') ?? 'public, max-age=86400',
        'X-Content-Type-Options': 'nosniff',
      },
    });
  } catch {
    return plain(503, 'Gambar tidak tersedia.');
  }
};
