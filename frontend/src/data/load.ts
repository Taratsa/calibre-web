import { readFileSync } from 'node:fs';
import { join } from 'node:path';

// The snapshots are read at run time instead of being imported. A JSON import is bundled as one JavaScript module
// (books.json alone makes a 37 MB chunk), and the engine keeps that module's source text and parse state resident next
// to the parsed objects: measured on 2026-12-12, importing the chunk cost +387 MB RSS where reading and parsing the same
// files costs about 100 MB. `src/data` is a read-only bind mount (docker-compose.yml), never part of the image or the
// build, so a reseed needs a container restart, not an image build.
const dir = join(process.cwd(), 'src', 'data');
const loaded = new Map<string, unknown>();

/**
 * Parse `src/data/<name>.json`. With `keep` (the default) the result is memoised, so every module that asks for the
 * same snapshot shares one copy. With `keep: false` the parse is not stored: use it for a file that is only needed to
 * build something smaller (a lookup table, a cached sitemap) so the parsed objects can be collected afterwards. A
 * snapshot that is already kept is reused either way.
 */
export function readDataJson<T>(name: string, keep = true): T {
  if (loaded.has(name)) return loaded.get(name) as T;
  const value = JSON.parse(readFileSync(join(dir, `${name}.json`), 'utf8')) as T;
  if (keep) loaded.set(name, value);
  return value;
}
