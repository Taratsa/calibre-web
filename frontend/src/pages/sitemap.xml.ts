import type { APIRoute } from 'astro';
import { getCachedSitemapXml, renderSitemapIndex } from '~/utils/sitemap';

export const GET: APIRoute = () => {
  const xml = getCachedSitemapXml();
  const body = xml.length === 1 ? xml[0] : renderSitemapIndex(xml.length);

  return new Response(body, {
    headers: {
      'Content-Type': 'application/xml; charset=utf-8',
      'Cache-Control': 'public, max-age=3600, stale-while-revalidate=86400',
    },
  });
};
