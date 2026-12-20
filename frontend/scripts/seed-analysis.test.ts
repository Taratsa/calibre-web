import { describe, expect, test } from "bun:test";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { loadAnalysis } from "./seed";

const constants = await readFile(
  new URL("../../rust/taratsa_text/src/constants.rs", import.meta.url),
  "utf8",
);
const current = Number(constants.match(/pub const ANALYSIS_VERSION: u32 = (\d+);/)![1]);

type AnalysisProfile = Record<string, unknown>;
type AnalysisKey = "books" | "authors";

async function withSnapshot(
  version: unknown,
  key: AnalysisKey,
  profile: AnalysisProfile,
  run: (loaded: Map<number, AnalysisProfile>) => void | Promise<void>,
): Promise<void> {
  const directory = await mkdtemp(join(tmpdir(), "seed-analysis-"));
  const file = key === "books" ? "book_text.json" : "author_text.json";
  try {
    await writeFile(join(directory, file), JSON.stringify({ version, [key]: { 42: profile } }));
    await run(await loadAnalysis(file, key, "no profiles", directory));
  } finally {
    await rm(directory, { recursive: true, force: true });
  }
}

describe("analysis snapshot compatibility", () => {
  for (const version of [13, current]) {
    test(`retains v${version} book and author profiles without optional additions`, async () => {
      for (const [key, profile] of [
        ["books", { words: 1234, top: [["kata", 5]], similar: [], sentiment: { score: 0.3 } }],
        ["authors", { books: 2, cloud: [["kata", 7]] }],
      ] as const) {
        await withSnapshot(version, key, profile, (loaded) => {
          expect(loaded.get(42)).toEqual(key === "books" ? { words: 1234, top: [["kata", 5]], similar: [] } : profile);
          expect(loaded.get(42)).not.toHaveProperty("sentiment");
          expect(loaded.get(42)).not.toHaveProperty("spelling");
          expect(loaded.get(42)).not.toHaveProperty("word_trends");
        });
      }
    });
  }

  test("preserves optional fields when present", async () => {
    const profile = {
      words: 1234,
      spelling: { label: "modern" },
      word_trends: [{ decade: 1950, words: [] }],
      sentiment: { score: 0.4 },
    };
    await withSnapshot(current, "books", profile, (loaded) => {
      expect(loaded.get(42)).toEqual({
        words: 1234,
        spelling: { label: "modern" },
        word_trends: [{ decade: 1950, words: [] }],
      });
    });
  });

  for (const version of [12, current + 1, 13.5, "13", true, null, undefined]) {
    test(`rejects unsupported version ${JSON.stringify(version)}`, async () => {
      for (const key of ["books", "authors"] as const) {
        await withSnapshot(version, key, { words: 1234 }, (loaded) => {
          expect(loaded.has(42)).toBe(false);
        });
      }
    });
  }
});
