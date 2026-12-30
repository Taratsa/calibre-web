import type { APIRoute } from 'astro';
import { memorialLists, memorialTotal } from '~/utils/memorial';
import { renderCardOgImageCached } from '~/utils/og-image';
import { cardFailure, cardResponse, notFound } from '~/utils/og-response';

export const prerender = false;

export const GET: APIRoute = async () => {
  try {
    const lists = await memorialLists();
    if (lists.length === 0) return notFound();
    const count = new Intl.NumberFormat('id-ID').format(lists.reduce((n, list) => n + memorialTotal(list), 0));
    return cardResponse(
      await renderCardOgImageCached({
        kicker: 'Memorial',
        title: 'Arsip Milis Indonesia',
        subtitle: 'Percakapan milis Indonesia yang diselamatkan dan dapat ditelusuri.',
        detail: `${count} entri`,
        path: '/memorial/',
      }),
    );
  } catch (error) {
    return cardFailure('memorial', error);
  }
};
