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
