// Pack a reviewed `sources.memorial` export (not raw mailboxes) for Astro.
// Usage: bun scripts/export-memorial.ts <source-dir> [output-dir]
import { mkdir, mkdtemp, readdir, rename, rm } from "node:fs/promises";
import { dirname, join, resolve } from "node:path";

const [source, output] = process.argv.slice(2);
if (!source) throw new Error("usage: bun scripts/export-memorial.ts <source-dir> [output-dir]");
const target = resolve(output ?? join(import.meta.dir, "../frontend/src/data/memorial"));

function require(condition: unknown, context: string): asserts condition {
  if (!condition) throw new Error(`Invalid Memorial snapshot: ${context}`);
}

await mkdir(dirname(target), { recursive: true });
const staging = await mkdtemp(join(dirname(target), ".memorial-"));
const packed: string[] = [];
let rawBytes = 0;
let packedBytes = 0;

async function pack(key: string): Promise<any> {
  const raw = Buffer.from(await Bun.file(join(source, key)).arrayBuffer());
  const data = JSON.parse(raw.toString("utf8"));
  const bytes = await Bun.zstdCompress(raw, { level: 12 });
  require(raw.equals(await Bun.zstdDecompress(bytes)), key);
  await Bun.write(join(staging, `${key}.zst`), bytes);
  packed.push(`${key}.zst`);
  rawBytes += raw.length;
  packedBytes += bytes.length;
  return data;
}

try {
  const lists = await pack("lists.json");
  require(lists.length && new Set(lists.map((x: any) => x.slug)).size === lists.length, "list names");
  for (const item of lists) {
    const slug: string = item.slug;
    require(/^[a-z0-9-]+$/.test(slug), slug);
    const seen = new Set<string>();
    const groups = new Map<string, Set<string>>();
    for (const [key, date, subject, sender] of await pack(`${slug}/headers.json`)) {
      require(/^[0-9-]+$/.test(key) && !seen.has(key), `${slug} ${key}`);
      require(typeof subject === "string" && typeof sender === "string", `${slug} ${key}`);
      seen.add(key);
      const month = date.slice(0, 7);
      groups.set(month, (groups.get(month) ?? new Set()).add(key));
    }
    require(seen.size === item.count && seen.size > 0, slug);
    require(groups.size === Object.keys(item.months).length, slug);
    for (const [month, ids] of groups) {
      require(/^\d{4}-(0[1-9]|1[0-2])$/.test(month) && item.months[month] === ids.size, `${slug} ${month}`);
      const messages = await pack(`${slug}/${month}.json`);
      const keys = Object.keys(messages);
      require(keys.length === ids.size && keys.every((k) => ids.has(k)), `${slug} ${month}`);
      for (const [url, body] of Object.values(messages) as [string, string | null][]) {
        require(url.startsWith("https://") && (body === null || typeof body === "string"), `${slug} ${month}`);
      }
    }
    console.log(slug, seen.size, "entries in", groups.size, "months");
  }

  // Install only after the whole input set validated; the catalogue goes last.
  for (const key of [...packed.slice(1), packed[0]]) {
    await mkdir(dirname(join(target, key)), { recursive: true });
    await rename(join(staging, key), join(target, key));
  }
  console.log(packed.length, "files;", rawBytes, "->", packedBytes, "bytes");
} finally {
  await rm(staging, { recursive: true, force: true });
}
