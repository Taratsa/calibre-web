import { existsSync } from 'node:fs';
import { readFile } from 'node:fs/promises';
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

export async function loadMemorial<T>(file: string): Promise<T> {
  const bytes = await Bun.zstdDecompress(await readFile(file));
  return JSON.parse(bytes.toString('utf8'));
}

/** Every mailing list in the snapshot; empty when the snapshot is missing. */
export async function memorialLists(): Promise<MemorialList[]> {
  const file = `${memorialRoot}/lists.json.zst`;
  return existsSync(file) ? loadMemorial<MemorialList[]>(file) : [];
}

/** Entries across the months that have messages. */
export const memorialTotal = (list: MemorialList): number => Object.values(list.months).reduce((n, count) => n + count, 0);
