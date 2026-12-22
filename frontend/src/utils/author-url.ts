import { slugify as transliterateSlug } from './book-url';
import { readDataJson } from '~/data/load';

export interface AuthorLike {
  id: number;
  name: string;
}

const authors = readDataJson<AuthorLike[]>('authors');
const authorSlugs = new Map<number, string>();
const authorBySlug = new Map<string, AuthorLike>();
const MAX_AUTHOR_SLUG = 96;
const authorBases = authors.map((author) => {
  const base = slugify(author.name);
  const shortened = base.slice(0, MAX_AUTHOR_SLUG).replace(/-+$/, '') || 'author';
  return { author, base, shortened };
});
// Count each base and its shortened form once. The old `.some` scan was O(authors^2)
// (~6 s for 9,611 authors on every cold SSR process); counts preserve the same collision rule in O(n).
const baseCounts = new Map<string, number>();
const shortenedCounts = new Map<string, number>();
for (const { base, shortened } of authorBases) {
  baseCounts.set(base, (baseCounts.get(base) ?? 0) + 1);
  shortenedCounts.set(shortened, (shortenedCounts.get(shortened) ?? 0) + 1);
}
for (const { author, base, shortened } of authorBases) {
  const collision = (baseCounts.get(base) ?? 0) > 1 || (shortenedCounts.get(shortened) ?? 0) > 1;
  const slug = !/^\d+$/.test(base) && !collision && base.length <= MAX_AUTHOR_SLUG
    ? shortened
    : `${shortened.slice(0, MAX_AUTHOR_SLUG - String(author.id).length - 1).replace(/-+$/, '')}-${author.id}`;
  authorSlugs.set(author.id, slug);
  authorBySlug.set(slug, author);
}

export function slugify(value: string): string {
  return transliterateSlug(value) || 'author';
}

export function authorSlug(author: AuthorLike): string {
  return authorSlugs.get(author.id) || slugify(author.name);
}

export function authorPath(author: AuthorLike): string {
  return `/author/${authorSlug(author)}`;
}

export function authorByPathSegment(segment: string): AuthorLike | undefined {
  return authorBySlug.get(segment);
}
