import type { APIRoute } from 'astro';
import { getAllBooks } from '~/data';
import { renderCardOgImageCached } from '~/utils/og-image';
import { cardResponse, cardFailure } from '~/utils/og-response';

export const prerender = false;

export const GET: APIRoute = async () => {
  try {
    const count = new Intl.NumberFormat('id-ID').format(getAllBooks().length);
    const image = await renderCardOgImageCached({
      kicker: 'Perpustakaan digital nirlaba dan nonkomersial',
      title: 'Pustaka Taratsa',
      subtitle: 'Buku langka, zine, dan literatur terkait Indonesia, terbuka untuk dibaca dan diunduh.',
      detail: `${count} buku`,
    });
    return cardResponse(image);
  } catch (error) {
    return cardFailure('homepage', error);
  }
};
