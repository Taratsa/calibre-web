import booksData from '~/data/books.json';
import readyData from '~/data/ocr-ready.json';
import type { BookSummary } from '~/data/types';
import type { TextFormat } from '~/utils/fulltext';

const MANTICORE_URL = (process.env.MANTICORE_URL || '').replace(/\/$/, '');
const TIMEOUT_MS = 1500;
const CANDIDATES = 12;
const BOOK_STRIDE = 1_000_000;
const FORMAT_STRIDE = 500_000;
const formats: TextFormat[] = ['epub', 'pdf'];

export interface DailyPassage {
  text: string;
  book: BookSummary;
  format: TextFormat;
}

/** Calendar date in Jakarta, independent of the server's local timezone. */
export function jakartaDate(now: Date = new Date()): string {
  return new Intl.DateTimeFormat('en-CA', {
    timeZone: 'Asia/Jakarta', year: 'numeric', month: '2-digit', day: '2-digit',
  }).format(now);
}

function hash(value: string): number {
  let result = 2166136261;
  for (const char of value) result = Math.imul(result ^ char.charCodeAt(0), 16777619);
  return result >>> 0;
}

/** Extract complete sentences, avoiding short fragments, markup and obvious OCR noise. */
export function readablePassage(body: string): string | null {
  const text = body.replace(/\s+/gu, ' ').trim();
  const sentences = Array.from(new Intl.Segmenter('id', { granularity: 'sentence' }).segment(text), (part) => part.segment.trim());
  for (let i = 0; i < sentences.length; i++) {
    let passage = '';
    for (let j = i; j < sentences.length; j++) {
      const sentence = sentences[j];
      if (!/[.!?][”’"')\]]*$/u.test(sentence)) break;
      const next = passage ? `${passage} ${sentence}` : sentence;
      if (next.length > 350) break;
      passage = next;
      if (passage.length >= 100) {
        const letters = passage.match(/\p{L}/gu)?.length ?? 0;
        const words = passage.match(/\p{L}{2,}/gu)?.length ?? 0;
        if (letters / passage.length >= 0.6 && words >= 12 && !/[<>�]/u.test(passage)) return passage;
        break;
      }
    }
  }
  return null;
}

interface Candidate { book: BookSummary; format: TextFormat; index: number }
const ready = readyData as Record<TextFormat, Record<string, string>>;
const candidates: Candidate[] = [];
for (const book of booksData as BookSummary[]) {
  if (!Number.isSafeInteger(book.id) || book.id <= 0 || !Array.isArray(book.formats)) continue;
  for (const [index, format] of formats.entries()) {
    if (ready[format]?.[book.id] && book.formats.some((item) => typeof item === 'string' && item.toLowerCase() === format)) {
      candidates.push({ book, format, index });
    }
  }
}

async function chunks(candidate: Candidate, day: string, signal: AbortSignal): Promise<string[]> {
  // Read a bounded ID range for this book/format, then rotate its small result set by date.
  const start = candidate.book.id * BOOK_STRIDE + candidate.index * FORMAT_STRIDE;
  if (!Number.isSafeInteger(start + FORMAT_STRIDE)) return [];
  const query = `select body from text_chunks where id >= ${start} and id < ${start + FORMAT_STRIDE} order by id asc limit 24`;
  try {
    const response = await fetch(`${MANTICORE_URL}/sql?mode=raw`, {
      method: 'POST', headers: { 'Content-Type': 'application/x-www-form-urlencoded' },
      body: new URLSearchParams({ query }), signal,
    });
    if (!response.ok) return [];
    const payload: unknown = await response.json();
    const answer = Array.isArray(payload) ? payload[0] : payload;
    if (!answer || typeof answer !== 'object' || answer.error || !Array.isArray(answer.data)) return [];
    const bodies: string[] = answer.data.flatMap((row: unknown) =>
      row && typeof row === 'object' && 'body' in row && typeof row.body === 'string' ? [row.body] : [],
    );
    if (bodies.length === 0) return [];
    const offset = hash(`${day}:${candidate.book.id}:${candidate.format}`) % bodies.length;
    return [...bodies.slice(offset), ...bodies.slice(0, offset)];
  } catch {
    return [];
  }
}

/** Up to three deterministic Jakarta-day passages from distinct books. */
export async function dailyPassage(now: Date = new Date()): Promise<DailyPassage[]> {
  if (!MANTICORE_URL || candidates.length === 0) return [];
  const day = jakartaDate(now);
  // A partial Fisher–Yates shuffle samples candidates without replacement, in stable order.
  const pool = candidates.slice();
  let state = hash(day);
  const selected: Candidate[] = [];
  for (let i = 0; i < Math.min(CANDIDATES, pool.length); i++) {
    state = (Math.imul(state, 1664525) + 1013904223) >>> 0;
    const j = i + (state % (pool.length - i));
    [pool[i], pool[j]] = [pool[j], pool[i]];
    selected.push(pool[i]);
  }
  const signal = AbortSignal.timeout(TIMEOUT_MS);
  const results = await Promise.all(selected.map((candidate) => chunks(candidate, day, signal)));
  const passages: DailyPassage[] = [];
  const seen = new Set<number>();
  for (let i = 0; i < selected.length && passages.length < 3; i++) {
    const candidate = selected[i];
    if (seen.has(candidate.book.id)) continue;
    for (const body of results[i]) {
      const text = readablePassage(body);
      if (text) {
        passages.push({ text, book: candidate.book, format: candidate.format });
        seen.add(candidate.book.id);
        break;
      }
    }
  }
  return passages;
}
