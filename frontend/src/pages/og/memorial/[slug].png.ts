import type { APIRoute } from 'astro';
import { memorialLists, memorialTotal } from '~/utils/memorial';
import { renderCardOgImageCached } from '~/utils/og-image';
import { cardFailure, cardResponse, notFound } from '~/utils/og-response';

export const prerender = false;

export const GET: APIRoute = async ({ params }) => {
  try {
    const list = (await memorialLists()).find((item) => item.slug === params.slug);
    if (!list) return notFound();
    return cardResponse(
      await renderCardOgImageCached({
        kicker: 'Memorial · Arsip milis',
        title: list.name,
        subtitle: list.note,
        detail: `${new Intl.NumberFormat('id-ID').format(memorialTotal(list))} entri`,
        path: `/memorial/${list.slug}/`,
      }),
    );
  } catch (error) {
    return cardFailure(`memorial list ${params.slug}`, error);
  }
};
