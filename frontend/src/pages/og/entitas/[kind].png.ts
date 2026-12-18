import type { APIRoute } from 'astro';
import { getEntityNames } from '~/data';
import { ENTITY_KIND_HINTS, ENTITY_KIND_LABELS, kindCategory } from '~/utils/entities';
import { renderCardOgImageCached } from '~/utils/og-image';
import { cardFailure, cardResponse, notFound } from '~/utils/og-response';

export const prerender = false;

export const GET: APIRoute = async ({ params }) => {
  const kind = params.kind;
  const category = kind ? kindCategory(kind) : null;
  if (!kind || !category || !ENTITY_KIND_LABELS[kind]) return notFound();
  const names = getEntityNames(category);
  if (names.length === 0) return notFound();
  try {
    return cardResponse(
      await renderCardOgImageCached({
        kicker: 'Entitas',
        title: ENTITY_KIND_LABELS[kind],
        subtitle: ENTITY_KIND_HINTS[kind],
        detail: `${new Intl.NumberFormat('id-ID').format(names.length)} nama`,
        path: `/entitas/${kind}/`,
      }),
    );
  } catch (error) {
    return cardFailure(`entity kind ${kind}`, error);
  }
};
