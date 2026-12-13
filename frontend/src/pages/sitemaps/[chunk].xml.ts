import type { APIRoute } from 'astro';
import { getCachedSitemapXml } from '~/utils/sitemap';

export const GET: APIRoute = ({ params }) => {
  const chunkNumber = Number(params.chunk);
  if (!Number.isSafeInteger(chunkNumber) || chunkNumber < 0) {
    return new Response(null, { status: 404 });
  }

  const xml = getCachedSitemapXml()[chunkNumber];
  if (xml === undefined) return new Response(null, { status: 404 });

  return new Response(xml, {
    headers: {
      'Content-Type': 'application/xml; charset=utf-8',
      'Cache-Control': 'public, max-age=3600, stale-while-revalidate=86400',
    },
  });
};
