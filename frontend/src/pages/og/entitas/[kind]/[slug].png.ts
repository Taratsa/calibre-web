import type { APIRoute } from 'astro';
import { getEntityPage } from '~/data';
import { ENTITY_KIND_LABELS, kindCategory } from '~/utils/entities';
import { renderCardOgImageCached } from '~/utils/og-image';
import { cardFailure, cardResponse, notFound } from '~/utils/og-response';

export const prerender = false;

export const GET: APIRoute = async ({ params }) => {
  const { kind, slug } = params;
  const category = kind ? kindCategory(kind) : null;
  const entry = category && slug ? getEntityPage(category, slug) : null;
  if (!kind || !category || !entry) return notFound();
  const number = new Intl.NumberFormat('id-ID');
  try {
    return cardResponse(
      await renderCardOgImageCached({
        kicker: ENTITY_KIND_LABELS[kind] ?? 'Entitas',
        title: entry.name,
        subtitle: `Disebut dalam ${number.format(entry.books.length)} buku di Pustaka Taratsa.`,
        // Years print as raw numbers elsewhere; mention counts keep ordinary formatting.
        detail: `${number.format(entry.books.length)} buku · ${number.format(entry.mentions)} sebutan`,
        path: `/entitas/${kind}/${slug}/`,
      }),
    );
  } catch (error) {
    return cardFailure(`entity ${kind}/${slug}`, error);
  }
};
