import type { APIRoute } from 'astro';
import { renderAtom } from '~/utils/feed';
import { newestBooks } from '~/utils/recent-books';

const SITE = 'https://pustaka.taratsa.id';

// The catalogue only changes on a reseed + image rebuild, so the feed is built once per process.
let cached: string | null = null;

export const GET: APIRoute = () => {
  cached ??= renderAtom(newestBooks(), {
    site: SITE,
    selfPath: '/feed.atom',
    title: 'Pustaka Taratsa: buku terbaru',
    subtitle: '50 buku yang terakhir ditambahkan ke Pustaka Taratsa',
    lang: 'id',
    owner: 'Pustaka Taratsa',
  });
  return new Response(cached, {
    headers: {
      'Content-Type': 'application/atom+xml; charset=utf-8',
      'Cache-Control': 'public, max-age=900, s-maxage=900, stale-while-revalidate=86400',
    },
  });
};

