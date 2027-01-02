import { existsSync, readFileSync } from 'node:fs';
import { readFile, stat } from 'node:fs/promises';
import { resolve } from 'node:path';

export interface MemorialList {
  slug: string;
  name: string;
  note: string;
  count: number;
  months: Record<string, number>;
  books: Record<string, number>;
}

export const memorialRoot = resolve('src/data/memorial');

/** Keeps parsed files shared between requests, evicting the least recently used beyond `budget` bytes of JSON. */
export function jsonCache(budget: number) {
  const entries = new Map<string, { version: string; bytes: number; value: Promise<unknown> }>();
  let total = 0;
  const drop = (file: string) => {
    total -= entries.get(file)?.bytes ?? 0;
    entries.delete(file);
  };
  return async <T>(file: string): Promise<T> => {
    const { mtimeMs, size } = await stat(file);
    const version = `${mtimeMs}:${size}`;
    let entry = entries.get(file);
    if (entry?.version === version) {
      // Reinsert: a Map iterates oldest first, which makes it the eviction order.
      entries.delete(file);
      entries.set(file, entry);
      return entry.value as Promise<T>;
    }
    drop(file);
    const created = { version, bytes: 0, value: Promise.resolve() as Promise<unknown> };
    entries.set(file, created);
    created.value = (async () => {
      const raw = await Bun.zstdDecompress(await readFile(file));
      const value = JSON.parse(raw.toString('utf8'));
      if (entries.get(file) === created) {
        created.bytes = raw.length;
        total += raw.length;
        for (const [key, other] of entries) {
          if (total <= budget) break;
          if (key !== file && other.bytes) drop(key);
        }
      }
      return value;
    })();
    created.value.catch(() => {
      if (entries.get(file) === created) drop(file);
    });
    return created.value as Promise<T>;
  };
}

// A parsed archive takes several times its JSON size in memory. The largest single file is about 25 MB.
/** Callers share the returned object and MUST NOT modify it. */
export const loadMemorial = jsonCache(48 * 1024 * 1024);

/** Every mailing list in the snapshot; empty when the snapshot is missing. */
export async function memorialLists(): Promise<MemorialList[]> {
  const file = `${memorialRoot}/lists.json.zst`;
  return existsSync(file) ? loadMemorial<MemorialList[]>(file) : [];
}

/** List slugs, read synchronously for the sitemap builder. */
export function memorialSlugs(): string[] {
  const file = `${memorialRoot}/lists.json.zst`;
  if (!existsSync(file)) return [];
  const lists = JSON.parse(Bun.zstdDecompressSync(readFileSync(file)).toString('utf8')) as MemorialList[];
  return lists.map((list) => list.slug);
}

/** Entries across the months that have messages. */
export const memorialTotal = (list: MemorialList): number => Object.values(list.months).reduce((n, count) => n + count, 0);

const plain = (value: string) => value.toLowerCase().replace(/[^a-z0-9]/g, '');

/** The subject without the list's own `[tag]`, which every message of a list repeats. Other tags stay. */
export function mailSubject(subject: string, list: Pick<MemorialList, 'slug' | 'name'>): string {
  const own = new Set([plain(list.slug), plain(list.name)]);
  const cleaned = subject.replace(/\[([^\]]{1,60})\]\s*/g, (tag, name: string) => (own.has(plain(name)) ? '' : tag)).trim();
  return cleaned || subject.trim() || '(tanpa subjek)';
}

const MONTH_NAMES = ['Jan', 'Feb', 'Mar', 'Apr', 'Mei', 'Jun', 'Jul', 'Agu', 'Sep', 'Okt', 'Nov', 'Des'];

/** `2012-11-02 22:30`, `2012-11-02` or `2012-11` for reading; any other text comes back unchanged. */
export function mailDate(value: string): string {
  const parts = /^(\d{4})-(\d{2})(?:-(\d{2}))?(?: (\d{2}):(\d{2}))?$/.exec(value);
  const month = parts && MONTH_NAMES[Number(parts[2]) - 1];
  if (!parts || !month) return value;
  const [, year, , day, hour, minute] = parts;
  return `${day ? `${Number(day)} ` : ''}${month} ${year}${hour ? `, ${hour}.${minute}` : ''}`;
}

/** Consecutive lines of a message body, split into the author's own text and `>` quotations. */
export function quoteBlocks(body: string): { quoted: boolean; text: string }[] {
  const blocks: { quoted: boolean; text: string }[] = [];
  for (const line of body.split('\n')) {
    const quoted = line.startsWith('>');
    const last = blocks.at(-1);
    if (last && last.quoted === quoted) last.text += `\n${line}`;
    else blocks.push({ quoted, text: line });
  }
  return blocks;
}

export interface Timeline {
  /** Every year from the first to the last, with twelve monthly counts each; years without messages are kept. */
  years: { year: number; total: number; months: number[] }[];
  /** The month with the most messages (the earliest on a tie), as `YYYY-MM`. */
  busiest: { month: string; count: number } | undefined;
}

/** Counts messages per month from their dates (`YYYY-MM...`); other values are left out. */
export function timeline(dates: Iterable<string>): Timeline {
  const counts = new Map<string, number>();
  for (const date of dates) {
    const month = /^\d{4}-(0[1-9]|1[0-2])/.exec(date)?.[0];
    if (month) counts.set(month, (counts.get(month) ?? 0) + 1);
  }
  const keys = [...counts.keys()].sort();
  let busiest: Timeline['busiest'];
  for (const month of keys) {
    if (!busiest || counts.get(month)! > busiest.count) busiest = { month, count: counts.get(month)! };
  }
  const years: Timeline['years'] = [];
  for (let year = Number(keys[0]?.slice(0, 4)); year <= Number(keys.at(-1)?.slice(0, 4)); year++) {
    const months = Array.from({ length: 12 }, (_, i) => counts.get(`${year}-${String(i + 1).padStart(2, '0')}`) ?? 0);
    years.push({ year, months, total: months.reduce((a, b) => a + b, 0) });
  }
  return { years, busiest };
}
