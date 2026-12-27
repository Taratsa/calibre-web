import type { APIRoute } from 'astro';
import { fetchSitemapPage } from '~/utils/gallery';
import { renderGallerySitemap } from '~/utils/gallery-sitemap';
import { SitemapPageCache } from '~/utils/gallery-sitemap-cache';

export const prerender = false;

const cache = new SitemapPageCache();

function sitemapResponse(xml: string, complete: boolean): Response {
  return new Response(xml, {
    headers: {
      'Content-Type': 'application/xml; charset=utf-8',
      // A page that is still filling grows with the scan; a full one never changes.
      'Cache-Control': complete
        ? 'public, max-age=3600, stale-while-revalidate=86400'
        : 'public, max-age=900, stale-while-revalidate=3600',
    },
  });
}

// `/sitemaps/galeri/<n>.xml`: the n-th page of public photos, ordered by id.
export const GET: APIRoute = async ({ params }) => {
  const chunk = params.chunk ?? '';
  if (!/^(0|[1-9]\d{0,5})$/.test(chunk)) return new Response(null, { status: 404 });
  const pageNumber = Number(chunk);
  const cached = cache.get(pageNumber);
  if (cached) return sitemapResponse(cached.xml, cached.complete);

  const page = await fetchSitemapPage(pageNumber + 1);
  if (page.status === 'missing') return new Response(null, { status: 404 });
  if (page.status === 'unavailable') {
    return new Response('Galeri tidak tersedia.', { status: 503, headers: { 'Cache-Control': 'no-store', 'Retry-After': '300' } });
  }
  // A page past the end is a file that does not exist; the first one may be empty only before any photo qualifies.
  if (page.value.items.length === 0 && pageNumber > 0) return new Response(null, { status: 404 });
  const complete = page.value.items.length >= page.value.pageSize;
  const xml = renderGallerySitemap(page.value.items);
  cache.set(pageNumber, xml, complete);
  return sitemapResponse(xml, complete);
};
