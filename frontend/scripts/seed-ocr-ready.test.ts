import { describe, expect, test } from "bun:test";
import { Database } from "bun:sqlite";
import { zstdCompressSync, zstdDecompressSync } from "node:zlib";
import { mkdtemp, rm, stat, utimes, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { loadReadyOcr } from "./seed";

const VERSION = Number(
  (await Bun.file(new URL("../../rust/backend/src/ocr_status.rs", import.meta.url)).text()).match(
    /const CACHE_VERSION: u32 = (\d+);/,
  )![1],
);

type CacheFile = [name: string, body: string | Buffer, mtime: Date | null | undefined];

function entry(
  book: number,
  format: "PDF" | "EPUB",
  name: string,
  size: number,
  status = "ready",
): string {
  return JSON.stringify({
    request: { version: VERSION, book_id: book, format, name, size, mtime_ns: 1 },
    result: {
      status,
      markdown_html: "<p>x</p>",
      page_count: 1,
      pages_routed_to_ocr: 0,
      processing_time_ms: 1,
    },
  })
    .replace('"request":', '"request": ')
    .replace(',"result":', ', "result": ')
    .replace('"status":', '"status": ');
}

function library(): Database {
  const db = new Database(":memory:");
  db.run("CREATE TABLE data (book INTEGER, format TEXT, name TEXT, uncompressed_size INTEGER)");
  for (const [book, format, size] of [
    [1, "PDF", 10],
    [2, "EPUB", 20],
    [3, "PDF", 30],
    [4, "PDF", 40],
  ] as const) {
    db.run("INSERT INTO data VALUES (?, ?, ?, ?)", [book, format, `b${book}`, size]);
  }
  return db;
}

async function withCache<T>(
  files: CacheFile[],
  run: (directory: string) => Promise<T>,
): Promise<T> {
  const directory = await mkdtemp(join(tmpdir(), "seed-ocr-"));
  try {
    for (const [name, body, mtime] of files) {
      await writeFile(join(directory, name), body);
      if (mtime) await utimes(directory + "/" + name, mtime, mtime);
    }
    return await run(directory);
  } finally {
    await rm(directory, { recursive: true, force: true });
  }
}

const day = new Date("2026-11-02T10:00:00Z");

describe("loadReadyOcr", () => {
  test("a zstd file and a plain file give the same manifest, dated by the file's modification time", async () => {
    const plain = await withCache(
      [
        ["1-a.json", entry(1, "PDF", "b1", 10), day],
        ["2-b.json", entry(2, "EPUB", "b2", 20), day],
      ],
      (dir) => loadReadyOcr(library(), dir, join(dir, ".headers.json")),
    );
    const packed = await withCache(
      [
        ["1-a.json.zst", zstdCompressSync(Buffer.from(entry(1, "PDF", "b1", 10))), day],
        ["2-b.json.zst", zstdCompressSync(Buffer.from(entry(2, "EPUB", "b2", 20))), day],
      ],
      (dir) => loadReadyOcr(library(), dir, join(dir, ".headers.json")),
    );
    expect(packed).toEqual(plain);
    expect(packed).toEqual({ pdf: { 1: "2026-11-02" }, epub: { 2: "2026-11-02" } });
  });

  test("a name in both forms counts once and the compressed file decides", async () => {
    const result = (await withCache(
      [
        ["1-a.json", entry(1, "PDF", "b1", 999), day],
        ["1-a.json.zst", zstdCompressSync(Buffer.from(entry(1, "PDF", "b1", 10))), day],
      ],
      (dir) => loadReadyOcr(library(), dir, join(dir, ".headers.json")),
    ))!;
    expect(result.pdf).toEqual({ 1: "2026-11-02" });
  });

  test("damaged, temporary, stale and not-ready files are skipped without failing the scan", async () => {
    const result = await withCache(
      [
        ["1-a.json.zst", Buffer.from("not zstd"), day],
        [".3-c.json.zst.99.tmp", zstdCompressSync(Buffer.from(entry(3, "PDF", "b3", 30))), day],
        ["3-c.json.zst", zstdCompressSync(Buffer.from(entry(3, "PDF", "b3", 31))), day],
        ["4-d.json.zst", zstdCompressSync(Buffer.from(entry(4, "PDF", "b4", 40, "scanned"))), day],
        ["notes.txt", "x", day],
      ],
      (dir) => loadReadyOcr(library(), dir, join(dir, ".headers.json")),
    );
    expect(result).toEqual({ pdf: {}, epub: {} });
  });

  test("warm scans recheck the library, decompress only changes and prune removed headers", async () => {
    await withCache([
      ["a.json.zst", zstdCompressSync(Buffer.from(entry(1, "PDF", "b1", 10))), day],
      ["b.json.zst", zstdCompressSync(Buffer.from(entry(1, "PDF", "b1", 10, "scanned"))), day],
    ], async (dir) => {
      const db = library();
      const manifest = join(dir, ".headers.json");
      let calls = 0;
      const scan = () => loadReadyOcr(db, dir, manifest, (data) => {
        calls++;
        return zstdDecompressSync(data);
      });
      const first = await scan();
      expect(first).toEqual({ pdf: { 1: "2026-11-02" }, epub: {} });
      expect((await stat(manifest)).mode & 0o777).toBe(0o644);
      expect(calls).toBe(2);
      expect(JSON.stringify(await scan())).toBe(JSON.stringify(first));
      db.run("UPDATE data SET uncompressed_size = 11 WHERE book = 1");
      expect(await scan()).toEqual({ pdf: {}, epub: {} });
      expect(calls).toBe(2);
      db.run("UPDATE data SET uncompressed_size = 10 WHERE book = 1");
      const later = new Date("2026-11-03T10:00:00Z");
      await utimes(join(dir, "a.json.zst"), later, later);
      expect(await scan()).toEqual({ pdf: { 1: "2026-11-03" }, epub: {} });
      expect(calls).toBe(3);
      await rm(join(dir, "a.json.zst"));
      expect(await scan()).toEqual({ pdf: {}, epub: {} });
      expect(Object.keys(await Bun.file(manifest).json())).toEqual(["b.json.zst"]);
      expect(calls).toBe(3);
      db.close();
    });
  });

  test("a missing directory keeps the previous manifest", async () => {
    expect(await loadReadyOcr(library(), "/nonexistent/ocr-cache")).toBeNull();
  });
});
