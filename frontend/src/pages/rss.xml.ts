import type { APIRoute } from 'astro';
import { renderRss } from '~/utils/feed';
import { newestBooks } from '~/utils/recent-books';

const SITE = 'https://pustaka.taratsa.id';

// The catalogue only changes on a reseed + image rebuild, so the feed is built once per process.
let cached: string | null = null;

export const GET: APIRoute = () => {
  cached ??= renderRss(
    newestBooks(),
    {
      site: SITE,
      selfPath: '/rss.xml',
      title: 'Pustaka Taratsa: buku terbaru',
      description: 'Buku terbaru yang ditambahkan ke Pustaka Taratsa',
      language: 'id-ID',
    },
  );
  return new Response(cached, {
    headers: {
      'Content-Type': 'application/rss+xml; charset=utf-8',
      'Cache-Control': 'public, max-age=900, s-maxage=900, stale-while-revalidate=86400',
    },
  });
};
