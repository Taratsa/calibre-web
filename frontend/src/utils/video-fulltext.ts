/**
 * Read-only full-text search for video titles and transcripts. Manticore is accessed only by the server;
 * the Rust indexer owns the video_chunks schema and keeps at most one result per video on this API.
 */
import { matchExpression } from './fulltext';

const MANTICORE_URL = (process.env.MANTICORE_URL || '').replace(/\/$/, '');
const TABLE = 'video_chunks';
const TIMEOUT_MS = 6000;

export const PAGE_SIZE = 20;
export const MAX_PAGES = 25;
export { matchExpression };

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

interface SqlAnswer {
  error?: string;
  data?: Array<Record<string, unknown>>;
}

export function videoFulltextConfigured(): boolean {
  return MANTICORE_URL !== '';
}

/** Build a bounded, query-preserving URL for this search mode and its result pager. */
export function videoFulltextHref(query: string, page = 1): string {
  const params = new URLSearchParams();
  if (query) params.set('q', query);
  const currentPage = clampVideoPage(page);
  if (currentPage > 1) params.set('page', String(currentPage));
  const search = params.toString();
  return `/search/video/${search ? `?${search}` : ''}`;
}

/** Keep offset calculations and page parameters within the result window Manticore can return. */
export function clampVideoPage(page: number): number {
  return Number.isFinite(page)
    ? Math.min(MAX_PAGES, Math.max(1, Math.trunc(page)))
    : 1;
}

const literal = (value: string) =>
  value.replace(/\\/g, '\\\\').replace(/'/g, "\\'");

async function sql(query: string): Promise<SqlAnswer> {
  if (!MANTICORE_URL)
    throw new VideoFulltextUnavailable('MANTICORE_URL is not set');
  let answer: SqlAnswer;
  try {
    const response = await fetch(`${MANTICORE_URL}/sql?mode=raw`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/x-www-form-urlencoded' },
      body: new URLSearchParams({ query }),
      signal: AbortSignal.timeout(TIMEOUT_MS),
    });
    const payload = (await response.json()) as SqlAnswer | SqlAnswer[];
    answer = Array.isArray(payload) ? (payload[0] ?? {}) : payload;
  } catch (error) {
    throw new VideoFulltextUnavailable(
      error instanceof Error ? error.message : String(error),
    );
  }
  if (answer.error) throw new VideoFulltextUnavailable(answer.error);
  return answer;
}

/** Return an escaped-for-Manticore excerpt with matching words bracketed for the shared HTML highlighter. */
async function snippet(chunkId: number, expression: string): Promise<string> {
  const stored = await sql(
    `select body from ${TABLE} where id = ${Math.trunc(chunkId)}`,
  );
  const body = stored.data?.[0]?.body;
  if (typeof body !== 'string') return '';
  const shown = await sql(
    `call snippets('${literal(body)}', '${TABLE}', '${literal(expression)}', 180 as around, 1 as limit_passages, ` +
      `'[' as before_match, ']' as after_match)`,
  );
  const text = shown.data?.[0]?.snippet;
  return typeof text === 'string' ? text : '';
}

async function run(
  expression: string,
  page: number,
  fuzzy: boolean,
): Promise<VideoFulltextResult> {
  const currentPage = clampVideoPage(page);
  const offset = (currentPage - 1) * PAGE_SIZE;
  const options = `ranker=proximity_bm25${fuzzy ? ', fuzzy=1, distance=1' : ''}`;
  const [rows, counted] = await Promise.all([
    sql(
      `select id, video_id, kind, ts, weight() as score from ${TABLE} where match('${literal(expression)}') ` +
        `group by video_key within group order by weight() desc, kind asc order by score desc limit ${offset},${PAGE_SIZE} option ${options}`,
    ),
    sql(
      `select count(distinct video_key) as videos from ${TABLE} where match('${literal(expression)}') ` +
        `option ${fuzzy ? 'fuzzy=1, distance=1' : 'ranker=none'}`,
    ),
  ]);
  const found = rows.data ?? [];
  const snippets = await Promise.all(
    found.map((row) => snippet(Number(row.id), expression)),
  );
  const hits = found.flatMap((row, index): VideoFulltextHit[] => {
    const videoId = row.video_id;
    const kind = Number(row.kind);
    if (typeof videoId !== 'string' || (kind !== 0 && kind !== 1)) return [];
    return [
      {
        videoId,
        kind: kind === 0 ? 'title' : 'transcript',
        timestamp: Number(row.ts) || 0,
        snippet: snippets[index] ?? '',
      },
    ];
  });
  return {
    hits,
    total: Number(counted.data?.[0]?.videos ?? 0),
    expression,
    fuzzy,
  };
}

/** Search the best-matching chunk per video, retrying with one-character typo tolerance when exact search finds none. */
export async function searchVideoFulltext(
  raw: string,
  page: number,
): Promise<VideoFulltextResult | null> {
  const expression = matchExpression(raw);
  if (expression === null) return null;
  const exact = await run(expression, page, false);
  if (exact.total > 0 || clampVideoPage(page) > 1) return exact;
  return run(expression, page, true);
}
