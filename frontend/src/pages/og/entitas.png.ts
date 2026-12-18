import type { APIRoute } from 'astro';
import { getEntityIndex } from '~/data';
import { renderCardOgImageCached } from '~/utils/og-image';
import { cardFailure, cardResponse } from '~/utils/og-response';

export const prerender = false;

export const GET: APIRoute = async () => {
  try {
    const books = new Intl.NumberFormat('id-ID').format(getEntityIndex().books);
    return cardResponse(
      await renderCardOgImageCached({
        kicker: 'Entitas',
        title: 'Tokoh, organisasi, tempat, peristiwa dan hukum',
        subtitle: 'Nama yang dikenali model dalam teks buku-buku Pustaka Taratsa.',
        detail: `${books} buku diproses`,
        path: '/entitas/',
      }),
    );
  } catch (error) {
    return cardFailure('entity directory', error);
  }
};
