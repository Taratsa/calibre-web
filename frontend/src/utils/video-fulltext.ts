/**
 * Read-only full-text search for video titles and transcripts. Luxir is accessed only by the server; the Rust indexer
 * owns the video_chunks schema and keeps at most one result per video on this API.
 */
import {
  MAX_PAGES,
  PAGE_SIZE,
  buildLuxirQuery,
  fuzzyEligible,
  highlightTerms,
  parseQuery,
  queryExpression,
  type ParsedQuery,
} from './fulltext';
import { buildSnippet } from './fulltext-snippet';

const LUXIR_URL = (process.env.LUXIR_URL || '').replace(/\/$/, '');
const TABLE = 'video_chunks';
const TIMEOUT_MS = 6000;

// Both indexes use the same 20-per-page, 25-page window; the page parameter is shared by the one search form.
export { MAX_PAGES, PAGE_SIZE, parseQuery };

export class VideoFulltextUnavailable extends Error {}

export interface VideoFulltextHit {
  videoId: string;
  kind: 'title' | 'transcript';
  timestamp: number;
  /** Chunk text with matches wrapped in [ and ]; escape it before rendering as HTML. */
  snippet: string;
}

export interface VideoFulltextResult {
  hits: VideoFulltextHit[];
  /** Exact number of unique videos with a matching title or transcript. */
  total: number;
  expression: string;
  fuzzy: boolean;
}

interface LuxirError {
  message?: string;
  code?: string;
}

interface LuxirAnswer {
  error?: LuxirError | string;
  found?: unknown;
  docs?: Array<Record<string, unknown>>;
}

export function videoFulltextConfigured(): boolean {
  return LUXIR_URL !== '';
}

/** Keep offset calculations and page parameters within the result window Luxir can return. */
export function clampVideoPage(page: number): number {
  return Number.isFinite(page)
    ? Math.min(MAX_PAGES, Math.max(1, Math.trunc(page)))
    : 1;
}

async function luxirSearch(signal: AbortSignal | undefined, body: Record<string, unknown>): Promise<LuxirAnswer> {
  if (!LUXIR_URL) throw new VideoFulltextUnavailable('LUXIR_URL is not set');
  let answer: LuxirAnswer;
  try {
    signal?.throwIfAborted();
    const timeout = AbortSignal.timeout(TIMEOUT_MS);
    const response = await fetch(`${LUXIR_URL}/collections/${TABLE}/_search`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(body),
      signal: signal ? AbortSignal.any([signal, timeout]) : timeout,
    });
    if (!response.ok) {
      const text = await response.text();
      let message = `HTTP ${response.status}: ${text.slice(0, 200)}`;
      try {
        const parsed = JSON.parse(text) as LuxirAnswer;
        if (parsed.error && typeof parsed.error === 'object' && parsed.error.message) {
          message = parsed.error.message;
        } else if (typeof parsed.error === 'string' && parsed.error) {
          message = parsed.error;
        }
      } catch {
        // The text is already in `message`.
      }
      throw new VideoFulltextUnavailable(message);
    }
    answer = (await response.json()) as LuxirAnswer;
  } catch (error) {
    if (error instanceof VideoFulltextUnavailable) throw error;
    throw new VideoFulltextUnavailable(error instanceof Error ? error.message : String(error));
  }
  if (answer.error) {
    const message =
      typeof answer.error === 'string'
        ? answer.error
        : (answer.error.message ?? answer.error.code ?? JSON.stringify(answer.error));
    throw new VideoFulltextUnavailable(message);
  }
  return answer;
}

async function run(
  parsed: ParsedQuery,
  page: number,
  fuzzy: boolean,
  signal?: AbortSignal,
): Promise<VideoFulltextResult> {
  const currentPage = clampVideoPage(page);
  const offset = (currentPage - 1) * PAGE_SIZE;
  const answer = await luxirSearch(signal, {
    query: buildLuxirQuery(parsed, fuzzy),
    collapse: { field: 'video_key', head_sort: ['score desc', 'kind asc'] },
    limit: PAGE_SIZE,
    offset,
    count_limit: -1,
    get_scores: true,
    fields: ['video_id', 'kind', 'ts', 'body'],
  });
  const hits = (answer.docs ?? []).flatMap((row): VideoFulltextHit[] => {
    const videoId = row.video_id;
    const kind = Number(row.kind);
    if (typeof videoId !== 'string' || (kind !== 0 && kind !== 1)) return [];
    const body = typeof row.body === 'string' ? row.body : '';
    return [
      {
        videoId,
        kind: kind === 0 ? 'title' : 'transcript',
        timestamp: Number(row.ts) || 0,
        snippet: buildSnippet(body, highlightTerms(parsed), fuzzy),
      },
    ];
  });
  return {
    hits,
    total: Number(answer.found ?? 0),
    expression: queryExpression(parsed),
    fuzzy,
  };
}

/** Search the best-matching chunk per video, retrying with one-character typo tolerance when exact search finds none. */
export async function searchVideoFulltext(
  raw: string,
  page: number,
  signal?: AbortSignal,
): Promise<VideoFulltextResult | null> {
  const parsed = parseQuery(raw);
  if (parsed === null) return null;
  const exact = await run(parsed, page, false, signal);
  if (exact.total > 0 || clampVideoPage(page) > 1 || !fuzzyEligible(parsed))
    return exact;
  return run(parsed, page, true, signal);
}
