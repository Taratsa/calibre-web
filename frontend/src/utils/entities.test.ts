import {
  filterNames,
  foldName,
  pageWindow,
  resolveSort,
  sortNames,
  sortsFor,
  textSearchHref,
} from "./entities";

const rows = [
  { name: "Sukarno", mentions: 900, books: 40, slug: "sukarno" },
  { name: "Mohammad Hatta", mentions: 500, books: 60, slug: "mohammad-hatta" },
  { name: "Ki Hadjar Dewantara", mentions: 500, books: 20, slug: "ki-hadjar-dewantara" },
  { name: "Djakarta", mentions: 100, books: 80, slug: "djakarta" },
];

describe("entity name search", () => {
  test("ignores case, accents and word order", () => {
    expect(foldName("  Péter   RAYA ")).toBe("peter raya");
    expect(filterNames([{ name: "René Descartes", mentions: 1, books: 1 }], "rene")).toHaveLength(1);
    expect(filterNames(rows, "HATTA mohammad").map((row) => row.slug)).toEqual(["mohammad-hatta"]);
    expect(filterNames(rows, "dewan").map((row) => row.slug)).toEqual(["ki-hadjar-dewantara"]);
  });

  test("keeps every name for an empty query and none for a miss", () => {
    expect(filterNames(rows, "   ")).toHaveLength(4);
    expect(filterNames(rows, "zzzz")).toEqual([]);
  });
});

describe("entity name sorting", () => {
  test("orders by mentions, books or name, with stable ties", () => {
    expect(sortNames(rows, "sebutan").map((row) => row.slug)).toEqual([
      "sukarno",
      "ki-hadjar-dewantara",
      "mohammad-hatta",
      "djakarta",
    ]);
    expect(sortNames(rows, "buku")[0].slug).toBe("djakarta");
    expect(sortNames(rows, "nama")[0].slug).toBe("djakarta");
  });

  test("sorts years numerically, not as text", () => {
    const years = ["1965", "945", "2000"].map((name) => ({ name, mentions: 1, books: 1 }));
    expect(sortNames(years, "tahun").map((row) => row.name)).toEqual(["945", "1965", "2000"]);
  });

  test("offers the chronological sort to years only and falls back to a default", () => {
    expect(sortsFor("tahun")[0]).toBe("tahun");
    expect(sortsFor("tokoh")).not.toContain("tahun");
    expect(resolveSort("tokoh", "tahun")).toBe("sebutan");
    expect(resolveSort("tokoh", "nama")).toBe("nama");
    expect(resolveSort("tahun", null)).toBe("tahun");
  });
});

describe("page window", () => {
  test("keeps the ends and the neighbours, with gaps marked", () => {
    expect(pageWindow(1, 3)).toEqual([1, 2, 3]);
    expect(pageWindow(10, 20)).toEqual([1, "…", 9, 10, 11, "…", 20]);
    expect(pageWindow(2, 20)).toEqual([1, 2, 3, "…", 20]);
  });
});

describe("text search link", () => {
  test("quotes a multi-word name as an exact phrase and encodes it", () => {
    expect(textSearchHref("Mohammad Hatta")).toBe("/search/text/?q=%22Mohammad%20Hatta%22");
    expect(textSearchHref("Sukarno")).toBe("/search/text/?q=Sukarno");
    expect(textSearchHref('A "B" C')).toBe("/search/text/?q=%22A%20B%20C%22");
  });
});
