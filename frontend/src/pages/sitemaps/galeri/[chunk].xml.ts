import type { APIRoute } from 'astro';
import { fetchSitemapPage } from '~/utils/gallery';
import { renderGallerySitemap } from '~/utils/gallery-sitemap';

export const prerender = false;

// `/sitemaps/galeri/<n>.xml`: the n-th page of photos worth indexing. Photos are listed by id, so a full page never changes.
export const GET: APIRoute = async ({ params }) => {
  const chunk = params.chunk ?? '';
  if (!/^(0|[1-9]\d{0,5})$/.test(chunk)) return new Response(null, { status: 404 });
  const page = await fetchSitemapPage(Number(chunk) + 1);
  if (page.status === 'missing') return new Response(null, { status: 404 });
  if (page.status === 'unavailable') {
    return new Response('Galeri tidak tersedia.', { status: 503, headers: { 'Cache-Control': 'no-store', 'Retry-After': '300' } });
  }
  // A page past the end is a file that does not exist; the first one may be empty only before any photo qualifies.
  if (page.value.items.length === 0 && Number(chunk) > 0) return new Response(null, { status: 404 });
  return new Response(renderGallerySitemap(page.value.items), {
    headers: {
      'Content-Type': 'application/xml; charset=utf-8',
      // A page that is still filling grows with the scan; a full one never changes.
      'Cache-Control':
        page.value.items.length >= page.value.pageSize
          ? 'public, max-age=3600, stale-while-revalidate=86400'
          : 'public, max-age=900, stale-while-revalidate=3600',
    },
  });
};
