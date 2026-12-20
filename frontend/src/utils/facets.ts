import type { BookSummary } from '~/data/types';

export interface FacetValue {
  /** Identity of the value; a book listing the same key twice counts once. */
  key: string;
  label: string;
  href: string;
}

export interface FacetRow extends FacetValue {
  /** Books that carry the value. */
  count: number;
}

/**
 * The `limit` values carried by the most books, most first (ties by label). `values` names what one book carries; a
 * value repeated inside one book is counted once.
 */
export function topFacets(books: BookSummary[], values: (book: BookSummary) => FacetValue[], limit: number): FacetRow[] {
  const rows = new Map<string, FacetRow>();
  for (const book of books) {
    const seen = new Set<string>();
    for (const value of values(book)) {
      if (seen.has(value.key)) continue;
      seen.add(value.key);
      const row = rows.get(value.key);
      if (row) row.count += 1;
      else rows.set(value.key, { ...value, count: 1 });
    }
  }
  return [...rows.values()]
    .sort((a, b) => b.count - a.count || a.label.localeCompare(b.label, 'id'))
    .slice(0, limit);
}
