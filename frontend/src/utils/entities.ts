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

/** One sentence per kind: what the model counts as one, shown under the page title. */
export const ENTITY_KIND_HINTS: Record<string, string> = {
  tokoh: 'Orang yang disebut dalam teks buku.',
  organisasi: 'Lembaga, partai, perusahaan dan kelompok.',
  tempat: 'Negara, kota, wilayah dan bangunan.',
  peristiwa: 'Peristiwa yang disebut dengan nama. Daftar ini paling kasar.',
  hukum: 'Undang-undang dan peraturan. Daftar ini paling kasar.',
  tahun: 'Tahun yang disebut dalam teks, dari 1500 sampai 2099.',
};

/** The six kinds in display order. */
export const ENTITY_KIND_ORDER = ['tokoh', 'organisasi', 'tempat', 'peristiwa', 'hukum', 'tahun'];

/** How a list of names can be ordered. `tahun` (chronological) is offered for the year kind only. */
export type NameSort = 'sebutan' | 'buku' | 'nama' | 'tahun';

export const NAME_SORT_LABELS: Record<NameSort, string> = {
  sebutan: 'Paling banyak disebut',
  buku: 'Paling banyak buku',
  nama: 'Nama A–Z',
  tahun: 'Urut tahun',
};

/** The sorts a kind offers, default first. */
export function sortsFor(kind: string): NameSort[] {
  return kind === 'tahun' ? ['tahun', 'sebutan', 'buku'] : ['sebutan', 'buku', 'nama'];
}

/** A `?urut=` value the kind offers, else its default. */
export function resolveSort(kind: string, value: string | null): NameSort {
  const offered = sortsFor(kind);
  return offered.find((sort) => sort === value) ?? offered[0];
}

/** Lower-case and accent-free, so `Djakarta`, `djakarta` and `Ðjakarta` compare equal. Trimmed, whitespace kept single. */
export function foldName(value: string): string {
  return value
    .normalize('NFD')
    .replace(/\p{M}+/gu, '')
    .toLowerCase()
    .split(/\s+/u)
    .filter(Boolean)
    .join(' ');
}

interface NameRow {
  name: string;
  mentions: number;
  books: number;
}

const foldedNames = new Map<string, string>();

/** Names containing every word of `query` (any order), accents and case ignored. An empty query keeps everything. */
export function filterNames<T extends NameRow>(rows: T[], query: string): T[] {
  const words = foldName(query).split(' ').filter(Boolean);
  if (words.length === 0) return rows;
  return rows.filter((row) => {
    let folded = foldedNames.get(row.name);
    if (folded === undefined) {
      folded = foldName(row.name);
      foldedNames.set(row.name, folded);
    }
    return words.every((word) => folded.includes(word));
  });
}

/** A sorted copy; ties fall back to mentions, then name, so the order is stable across requests. */
export function sortNames<T extends NameRow>(rows: T[], sort: NameSort): T[] {
  const byName = (a: T, b: T) => a.name.localeCompare(b.name, 'id');
  const compare: Record<NameSort, (a: T, b: T) => number> = {
    sebutan: (a, b) => b.mentions - a.mentions || byName(a, b),
    buku: (a, b) => b.books - a.books || b.mentions - a.mentions || byName(a, b),
    nama: byName,
    tahun: (a, b) => Number(a.name) - Number(b.name) || byName(a, b),
  };
  return [...rows].sort(compare[sort]);
}

/** Page numbers to show: first, last and one either side of the current page, with `…` for the gaps. */
export function pageWindow(page: number, total: number): Array<number | '…'> {
  const shown: Array<number | '…'> = [];
  for (let n = 1; n <= total; n++) {
    if (n === 1 || n === total || Math.abs(n - page) <= 1) shown.push(n);
    else if (shown[shown.length - 1] !== '…') shown.push('…');
  }
  return shown;
}

/** A full-text search link for a name: the exact phrase when it has several words, the bare word otherwise. */
export function textSearchHref(name: string): string {
  const phrase = name.trim().includes(' ') ? `"${name.trim().replaceAll('"', '')}"` : name.trim();
  return `/search/text/?q=${encodeURIComponent(phrase)}`;
}
