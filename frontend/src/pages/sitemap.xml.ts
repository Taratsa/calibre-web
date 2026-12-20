import type { APIRoute } from 'astro';
import { fetchBookCounts } from '~/utils/gallery';
import { galleryChunkCount, galleryChunkPath } from '~/utils/gallery-sitemap';
import { getCachedSitemapXml, renderSitemapIndex } from '~/utils/sitemap';

export const GET: APIRoute = async () => {
  const xml = getCachedSitemapXml();
  // The gallery grows with every scan, so its files are listed from the live backend. When the backend or the gallery is
  // unavailable the sitemap is the catalogue alone, never an error: the next fetch picks the gallery up.
  const counts = await fetchBookCounts(4000);
  const gallery =
    counts.status === 'ok'
      ? Array.from(
          { length: galleryChunkCount(counts.value.indexable, counts.value.sitemapPageSize) },
          (_, index) => galleryChunkPath(index),
        )
      : [];
  const body = xml.length === 1 && gallery.length === 0 ? xml[0] : renderSitemapIndex(xml.length, gallery);

  return new Response(body, {
    headers: {
      'Content-Type': 'application/xml; charset=utf-8',
      'Cache-Control': 'public, max-age=3600, stale-while-revalidate=86400',
    },
  });
};
