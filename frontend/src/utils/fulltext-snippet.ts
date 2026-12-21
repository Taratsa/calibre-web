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

export interface SnippetQuery {
  /** Plain query words (each may analyze into more than one token). */
  plain: string[];
  /** Exact phrases, each a whitespace-separated sequence of words. */
  phrases: string[];
}

const WORD = /[\p{L}\p{N}_]+/gu;
const SNIPPET_CHARS = 360;

const normalize = (text: string) => text.normalize('NFKC').toLowerCase();
const tokenize = (text: string) => (text.match(WORD) ?? []).map(normalize);

/** Damerau optimal-string-alignment distance <= 1, used to mark fuzzy matches. */
function withinOneEdit(a: string, b: string): boolean {
  if (a === b) return true;
  const left = Array.from(a);
  const right = Array.from(b);
  if (Math.abs(left.length - right.length) > 1) return false;
  if (left.length === right.length) {
    const differences: number[] = [];
    for (let i = 0; i < left.length; i += 1) {
      if (left[i] !== right[i]) differences.push(i);
      if (differences.length > 2) return false;
    }
    if (differences.length === 1) return true;
    if (differences.length === 2) {
      const [i, j] = differences;
      return j === i + 1 && left[i] === right[j] && left[j] === right[i];
    }
    return false;
  }
  const [shorter, longer] = left.length < right.length ? [left, right] : [right, left];
  let i = 0;
  let j = 0;
  let skipped = false;
  while (i < shorter.length && j < longer.length) {
    if (shorter[i] === longer[j]) {
      i += 1;
      j += 1;
      continue;
    }
    if (skipped) return false;
    skipped = true;
    j += 1;
  }
  return true;
}

/** Normalized body, word spans and the [start, end) ranges that match the query. */
function matchedRanges(body: string, query: SnippetQuery, fuzzy: boolean): Array<[number, number]> {
  const spans: Array<{ start: number; end: number; text: string }> = [];
  for (const match of body.matchAll(WORD)) {
    const start = match.index ?? 0;
    spans.push({ start, end: start + match[0].length, text: normalize(match[0]) });
  }
  const plainTokens = [...new Set(query.plain.flatMap(tokenize))];
  const phrases = query.phrases.map(tokenize).filter((tokens) => tokens.length > 0);
  const ranges: Array<[number, number]> = [];
  for (let i = 0; i < spans.length; i += 1) {
    const token = spans[i];
    const plainHit = plainTokens.some(
      (word) =>
        token.text === word ||
        (fuzzy &&
          word.length >= 3 &&
          token.text.length >= 3 &&
          withinOneEdit(token.text, word)),
    );
    if (plainHit) ranges.push([token.start, token.end]);
    for (const phrase of phrases) {
      if (i + phrase.length > spans.length) continue;
      if (!phrase.every((word, offset) => spans[i + offset].text === word)) continue;
      for (let offset = 0; offset < phrase.length; offset += 1) {
        ranges.push([spans[i + offset].start, spans[i + offset].end]);
      }
    }
  }
  ranges.sort((a, b) => a[0] - b[0]);
  const merged: Array<[number, number]> = [];
  for (const range of ranges) {
    const last = merged[merged.length - 1];
    if (last && range[0] <= last[1]) last[1] = Math.max(last[1], range[1]);
    else merged.push([range[0], range[1]]);
  }
  return merged;
}

/**
 * A ~360-character window around the first match of `query`, with matched tokens wrapped in [ ]. Replaces Luxir's
 * engine-side highlighter (the search returns the whole chunk body). `fuzzy` also marks one-edit variants, matching
 * the typo-retry pass.
 */
export function buildSnippet(body: string, query: SnippetQuery, fuzzy = false): string {
  const text = body.replace(/\s+/g, ' ').trim();
  if (!text) return '';
  const ranges = matchedRanges(text, query, fuzzy);
  let start: number;
  let end: number;
  if (ranges.length === 0) {
    start = 0;
    end = Math.min(text.length, SNIPPET_CHARS);
  } else {
    const first = ranges[0];
    start = Math.max(0, first[0] - 150);
    end = Math.min(text.length, start + SNIPPET_CHARS);
    if (end - start < SNIPPET_CHARS && start > 0) start = Math.max(0, end - SNIPPET_CHARS);
    for (const [rangeStart, rangeEnd] of ranges) {
      if (rangeStart < end && rangeEnd > start) {
        start = Math.min(start, rangeStart);
        end = Math.max(end, rangeEnd);
      }
    }
  }
  if (start > 0) {
    const space = text.indexOf(' ', start);
    if (space !== -1 && space - start < 24) start = space + 1;
  }
  if (end < text.length) {
    const space = text.lastIndexOf(' ', end);
    if (space > start && end - space < 24) end = space;
  }
  let out = '';
  let cursor = start;
  for (const [rangeStart, rangeEnd] of ranges) {
    const from = Math.max(start, rangeStart);
    const to = Math.min(end, rangeEnd);
    if (to <= from) continue;
    out += text.slice(cursor, from);
    out += `[${text.slice(from, to)}]`;
    cursor = to;
  }
  out += text.slice(cursor, end);
  return `${start > 0 ? '... ' : ''}${out}${end < text.length ? ' ...' : ''}`;
}
