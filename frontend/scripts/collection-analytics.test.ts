import { describe, expect, test } from "bun:test";
import { buildCollectionAnalytics } from "./collection-analytics";

const book = (
  id: number,
  overrides: Partial<{
    formats: string[];
    languages: string[];
    pubdate: string | null;
    timestamp: string | null;
  }> = {},
) => ({
  id,
  formats: ["PDF"],
  languages: [],
  pubdate: "1955-01-01",
  timestamp: "2026-01-01",
  ...overrides,
});
const build = (input: Partial<Parameters<typeof buildCollectionAnalytics>[0]> = {}) =>
  buildCollectionAnalytics(
    {
      books: [],
      bookText: new Map(),
      sentenceTone: new Map(),
      entities: new Map(),
      entityStore: { version: 5, builtAt: "2026-12-01" },
      attempts: null,
      ...input,
    },
    { now: "2026-12-18" },
  );

describe("collection analytics", () => {
  test("excludes import placeholders and future dates, bounds decades and uses profiled catalogue cohorts", () => {
    const books = [
      book(1, {
        pubdate: "1899-12-31",
        formats: ["PDF", "ePuB"],
        languages: ["eng", "msa", "ind"],
      }),
      book(2, { pubdate: "2020-01-01", languages: ["eng", "msa"] }),
      book(3, { pubdate: "2026-01-01" }),
      book(4, { pubdate: "2027-01-01" }),
      book(5, { pubdate: "0101-01-01" }),
      book(6, { pubdate: null }),
      book(7, { pubdate: "1799-01-01", languages: ["eng"] }),
      book(8, { pubdate: "2030-01-01", timestamp: null, languages: ["fra"] }),
      book(9, { pubdate: "2025-12-01" }),
      book(10, { pubdate: "2025-11-30" }),
      book(11),
    ];
    const bookText = new Map<
      number,
      { words: number | string; sentiment?: { score: number }; spelling?: string }
    >(books.slice(0, 10).map((b) => [b.id, { words: b.id === 2 ? "20" : 10 }]));
    bookText.set(99, { words: 999, sentiment: { score: 1 }, spelling: "modern" });
    const result = build({ books, bookText });
    expect(result.generated_at).toBe("2026-12-18");
    expect(result.coverage).toEqual({
      total: 11,
      text: 10,
      entities: 0,
      sentenceTone: 0,
      sentiment: 1,
      reliableDate: 6,
      languageKnown: 4,
    });
    expect(result.cohorts.formats).toEqual([
      { key: "pdf", label: "PDF", books: 9, tokens: 100 },
      { key: "epub", label: "EPUB", books: 1, tokens: 10 },
    ]);
    expect(result.cohorts.languages.map((row) => [row.key, row.books, row.tokens])).toEqual([
      ["ind", 1, 10],
      ["msa", 1, 20],
      ["eng", 1, 10],
      ["other", 1, 10],
      ["unset", 6, 60],
    ]);
    expect(result.cohorts.decades).toEqual([
      { key: "pre1900", label: "Sebelum 1900", books: 1, tokens: 10 },
      { key: "2020", label: "2020–2029", books: 2, tokens: 30 },
    ]);
    expect(result.pulse[0].toneMedian).toBeNull();
    expect(result.pulse[0].sentimentMean).toBeNull();
  });

  test("aggregates medians, emotion shares and ten-book sentiment arcs without mutating inputs", () => {
    const books = Array.from({ length: 10 }, (_, i) => book(i));
    const bookText = new Map(
      books.map(({ id }) => [
        id,
        {
          words: 100,
          spelling: id < 3 ? "van_ophuijsen" : id < 7 ? "soewandi" : "modern",
          sentiment: { score: id, trend: [id, id === 9 ? null : id] },
        },
      ]),
    );
    const sentenceTone = new Map<
      number,
      {
        score: number;
        positive_share?: number | null;
        emotions?: [string, number][];
      }
    >([
      [
        0,
        {
          score: 0.2,
          positive_share: null,
          emotions: [["joy", 0.8] as [string, number], ["sad", 0.2] as [string, number]],
        },
      ],
      [1, { score: 0.8, positive_share: 0.9, emotions: [["sad", 1] as [string, number]] }],
      [2, { score: 0.6, positive_share: 0.3, emotions: [] }],
      [3, { score: 0.4, positive_share: 0.6 }],
    ]);
    const before = JSON.stringify([...bookText]);
    const result = build({ books, bookText, sentenceTone });
    expect(result.pulse[0]).toEqual({
      key: "1950",
      label: "1950–1959",
      books: 10,
      toneBooks: 4,
      toneMedian: 0.5,
      positiveShareMedian: 0.6,
      sentimentBooks: 10,
      sentimentMean: 4.5,
      emotions: [
        ["sad", 0.6],
        ["joy", 0.4],
      ],
      arc: [4.5, ...Array(15).fill(null)],
    });
    expect(result.spelling.totals.map((row) => [row.key, row.books])).toEqual([
      ["van_ophuijsen", 3],
      ["soewandi", 4],
      ["modern", 3],
    ]);
    expect(result.spelling.decades).toEqual([
      { key: "1950", label: "1950–1959", van_ophuijsen: 3, soewandi: 4, modern: 3, books: 10 },
    ]);
    expect(JSON.stringify([...bookText])).toBe(before);
  });

  test("counts entity categories and normalized names, summarizes only latest attempts", () => {
    const entities = new Map([
      [
        1,
        {
          person: [[" Ali ", 3] as [string, number], ["ALI", 2] as [string, number]],
          law: [["Act", 1] as [string, number]],
        },
      ],
      [
        2,
        {
          person: [["Ali", 4] as [string, number], ["Budi", 1] as [string, number]],
          location: [["Solo", 2] as [string, number]],
        },
      ],
      [3, {}],
    ]);
    const attempts = [
      { book: 1, outcome: "failed", sentences: 100, at: "2026-12-01" },
      { book: 2, outcome: "failed", sentences: 4, at: "2026-12-03" },
      { book: 1, outcome: "ok", sentences: 10, at: "2026-12-02" },
    ];
    const result = build({ entities, attempts });
    expect(result.entities.books).toBe(3);
    expect(result.coverage.entities).toBe(3);
    expect(result.entities.version).toBe(5);
    expect(result.entities.built_at).toBe("2026-12-01");
    expect(result.entities.kinds.person).toEqual({ books: 2, mentions: 10 });
    expect(result.entities.kinds.organization).toEqual({ books: 0, mentions: 0 });
    expect(result.entities.names).toEqual({
      person: 2,
      organization: 0,
      location: 1,
      event: 0,
      law: 1,
      year: 0,
    });
    expect(result.entities.attempts).toEqual({
      books: 2,
      failed: 1,
      sentences: 14,
      last_at: "2026-12-03",
    });
    expect(build().entities.attempts).toBeNull();
    expect(build({ attempts: [] }).entities.attempts).toBeNull();
  });
});
