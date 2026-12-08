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

/** Display titles per URL segment, in the order the pages list them. */
export const ENTITY_KIND_LABELS: Record<string, string> = {
  tokoh: 'Tokoh',
  organisasi: 'Organisasi',
  tempat: 'Tempat',
  peristiwa: 'Peristiwa',
  hukum: 'Hukum dan peraturan',
  tahun: 'Tahun',
};

/** The six kinds in display order. */
export const ENTITY_KIND_ORDER = ['tokoh', 'organisasi', 'tempat', 'peristiwa', 'hukum', 'tahun'];

