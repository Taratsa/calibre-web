/** Entity categories as stored, and their public URL segment under `/entitas/`. */
export const ENTITY_KINDS: Record<string, string> = {
  person: 'tokoh',
  organization: 'organisasi',
  location: 'tempat',
  event: 'peristiwa',
  law: 'hukum',
  year: 'tahun',
};

/** `person` -> `tokoh`; an unknown category returns itself, so a bad link fails at the page lookup, not at render. */
export function kindPath(category: string): string {
  return ENTITY_KINDS[category] ?? category;
}

/** `/entitas/<kind>/<slug>/`, or null for an unknown kind (a malformed link is not worth building). */
export function entityHref(category: string, slug: string): string | null {
  const kind = ENTITY_KINDS[category];
  return kind && slug ? `/entitas/${kind}/${slug}/` : null;
}

/** `tokoh` -> `person`; null for an unknown segment. */
export function kindCategory(kind: string): string | null {
  return Object.entries(ENTITY_KINDS).find(([, path]) => path === kind)?.[0] ?? null;
}

