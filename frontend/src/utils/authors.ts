import { decodeHTML } from 'entities';
import { authorPath } from './author-url';

export interface AuthorRef { id: number; name: string }

interface TruncatedAuthors {
  items: AuthorRef[];
  overflow: number;
}

export function truncateAuthors(
  authors: AuthorRef[],
  max: number = 60,
): TruncatedAuthors {
  if (!authors || authors.length === 0) {
    return { items: [], overflow: 0 };
  }
  const result: AuthorRef[] = [];
  let totalLen = 0;
  let overflow = 0;
  for (let i = 0; i < authors.length; i++) {
    const a = authors[i];
    const addition = a.name.length + (result.length > 0 ? 2 : 0);
    if (result.length > 0 && totalLen + addition > max) {
      overflow = authors.length - i;
      break;
    }
    result.push(a);
    totalLen += addition;
  }
  return { items: result, overflow };
}

export function truncateAuthorsHtml(
  authors: AuthorRef[],
  max: number = 60,
): string {
  const { items, overflow } = truncateAuthors(authors, max);
  const links = items
    .map(a => `<a href="${authorPath(a)}/">${escapeHtml(decodeHTML(authorLabel(a.name)))}</a>`)
    .join(', ');
  const more = overflow > 0 ? ` <span class="more">+${overflow}</span>` : '';
  return links + more;
}

/** Calibre's placeholders for "no author known" (the library holds 'Tidak diketahui' and 'Unknown'). */
const UNKNOWN_AUTHORS: Record<string, true> = { 'tidak diketahui': true, unknown: true };

/** Display name of an author row: blank names (one in the library) read "Tanpa nama" so links keep a label. */
export function authorLabel(name: string): string {
  return name.trim() === '' ? 'Tanpa nama' : name;
}

export function isUnknownAuthor(name: string): boolean {
  const normalized = name.trim().replace(/\.$/, '').toLowerCase();
  return normalized === '' || UNKNOWN_AUTHORS[normalized] === true;
}

/** "[s.n.]", "s.n]", "[sn.]" ...: sine nomine, bibliographic for "publisher unknown" (144 unknown-author books). */
export function isUnknownPublisher(name: string): boolean {
  return /^[[\s]*s\.?\s?n\.?[\]\s]*$/i.test(name.trim()) || isUnknownAuthor(name);
}

/**
 * The byline of a book card: its authors, or the publisher when every author is a placeholder. A book with a real
 * author keeps its authors untouched (no book in the catalogue mixes a placeholder with a real author). With no
 * usable publisher to show instead, the placeholder stays.
 */
export function bylineHtml(
  authors: AuthorRef[],
  publisher: { id: number; name: string } | null,
  max: number = 60,
): string {
  const hasRealAuthor = authors.some((a) => !isUnknownAuthor(a.name));
  const publisherName = publisher?.name.trim();
  if (hasRealAuthor || authors.length === 0 || !publisher || !publisherName || isUnknownPublisher(publisherName)) {
    return truncateAuthorsHtml(authors, max);
  }
  return `<a href="/publisher/${publisher.id}/">${escapeHtml(decodeHTML(publisherName))}</a>`;
}

export function escapeHtml(s: string): string {
  return s
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;');
}
