// Rendering helpers shared by the two pages that show full-text passages: /search/text/ and the catalog fallback on /search/.

const escapeHtml = (value: string) =>
  value.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;');

/**
 * The snippet is plain text with [ ] around matches. The book text itself may contain brackets, so those that are
 * not ours are rare but possible: the worst case is an extra <mark> around a bracketed word.
 */
export const highlight = (snippet: string) =>
  escapeHtml(snippet).replace(/\[([^\[\]]+)\]/g, '<mark>$1</mark>').replace(/^\s*\.\.\.\s*/, '… ').replace(/\s*\.\.\.\s*$/, ' …');

/** Where in the book a passage sits, in words. `progress` is 0 (start) to 100 (end). */
export const where = (progress: number) =>
  progress <= 2 ? 'awal buku' : progress >= 98 ? 'akhir buku' : `sekitar ${progress}% dari buku`;

/** A hit's highlighted window (matches in `[ ]`), with an ellipsis on each side that the passage goes on. */
export function snippetFrom(row: Record<string, unknown>): string {
  const body = typeof row.body === 'string' ? row.body : '';
  const marks = row._highlight_ as { body?: string[] } | undefined;
  const fragment = marks?.body?.[0] ?? body.slice(0, 360);
  const plain = fragment.replace(/[[\]]/g, '');
  const original = body.replace(/[[\]]/g, '');
  const text = fragment.replace(/\s+/g, ' ').trim();
  return `${original.startsWith(plain) ? '' : '... '}${text}${original.endsWith(plain) ? '' : ' ...'}`;
}
