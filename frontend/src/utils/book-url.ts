import { getBooksById, getBooksBySlug } from '~/data';
import { readDataJson } from '~/data/load';
import type { BookSummary } from '~/data/types';

export interface BookLike {
  id: number;
  title: string;
  slug?: string;
  authors: Array<{ id: number; name: string }>;
}

const legacyBookIds = readDataJson<Record<string, number>>('legacy-book-slugs');

const TRANSLITERATIONS: Record<string, string> = {
  'ı': 'i',
  'ł': 'l',
  'đ': 'd',
  'ð': 'd',
  'þ': 'th',
  'ß': 'ss',
  'æ': 'ae',
  'œ': 'oe',
  'ø': 'o',
  'ħ': 'h',
  'ŋ': 'n',
  'ƒ': 'f',
  'ə': 'e',
};

export function slugify(value: string): string {
  const transliterated = value
    .normalize('NFKD')
    .replace(/[\u0300-\u036f]/g, '')
    .toLowerCase();
  const replaced = transliterated
    .split('')
    .map((char) => TRANSLITERATIONS[char] ?? char)
    .join('');
  const slug = replaced
    .replace(/[^a-z0-9]+/g, '-')
    .replace(/^-+|-+$/g, '');
  return slug || 'book';
}

export function bookBaseSlug(book: BookLike): string {
  if (book.slug) return book.slug;
  const parts = [book.title];
  for (const author of book.authors || []) parts.push(author.name);
  return slugify(parts.join(' '));
}

export function bookSlug(book: BookLike): string {
  const storedSlug = getBooksById().get(book.id)?.slug;
  if (storedSlug) return storedSlug;
  const base = bookBaseSlug(book);
  const maxBaseLength = 120;
  const shortened = base.slice(0, maxBaseLength).replace(/-+$/, '') || 'book';
  if (!/^\d+$/.test(base) && base.length <= maxBaseLength) return shortened;
  const suffix = `-${book.id}`;
  return `${shortened.slice(0, maxBaseLength - suffix.length).replace(/-+$/, '')}${suffix}`;
}

export function bookPath(book: BookLike): string {
  return `/book/${bookSlug(book)}`;
}

/** The book a path segment names: its slug, a legacy slug, or its numeric id. */
export function bookByPathSegment(segment: string): BookSummary | undefined {
  const bySlug = getBooksBySlug().get(segment);
  if (bySlug) return bySlug;
  const byId = getBooksById();
  const legacy = byId.get(legacyBookIds[segment]);
  if (legacy) return legacy;
  const book = byId.get(Number(segment));
  return book && String(book.id) === segment ? book : undefined;
}
