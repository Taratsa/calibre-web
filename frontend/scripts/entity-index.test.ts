import { buildEntityIndex, buildEntityRelated, storeIsUsable } from "./entity-index";
import type {
  EntityCategory,
  EntityIndexRow,
  EntityRecord,
  EntityRows,
  EntityStore,
} from "./entity-index";

const book = (
  person: EntityRows = [],
  organization: EntityRows = [],
  location: EntityRows = [],
  event: EntityRows = [],
  law: EntityRows = [],
  year: EntityRows = [],
): EntityRecord => ({
  person,
  organization,
  location,
  event,
  law,
  year,
});

describe("buildEntityRelated", () => {
  test("counts shared books once, filters names without pages and requires two shared books", () => {
    const entities = new Map([
      [
        1,
        book(
          [
            ["Ali", 5],
            [" ALI ", 2],
            ["Budi", 1],
            ["Rare", 1],
          ],
          [["Union", 1]],
        ),
      ],
      [
        2,
        book(
          [
            ["ali", 3],
            ["Budi", 1],
          ],
          [["Union", 1]],
        ),
      ],
      [
        3,
        book([
          ["Ali", 2],
          ["Citra", 1],
        ]),
      ],
      [4, book([["Citra", 1]])],
    ]);
    const { pages } = buildEntityIndex(entities);
    const related = buildEntityRelated(entities, pages);
    expect(related["person/ali"]).toEqual([
      ["person", "budi", "Budi", 2],
      ["organization", "union", "Union", 2],
    ]);
    expect(related["person/budi"]).toEqual([
      ["person", "ali", "Ali", 2],
      ["organization", "union", "Union", 2],
    ]);
    expect(related["person/citra"]).toBeUndefined();
    expect(related["person/rare"]).toBeUndefined();
    expect(buildEntityRelated(new Map([...entities].reverse()), pages)).toEqual(related);
  });

  test("bounds candidates per category and keeps only edges pointing to candidates", () => {
    const entities = new Map([
      [
        1,
        book(
          [
            ["Ali", 5],
            ["Budi", 2],
          ],
          [["Union", 1]],
        ),
      ],
      [
        2,
        book(
          [
            ["Ali", 5],
            ["Budi", 2],
          ],
          [["Union", 1]],
        ),
      ],
    ]);
    const { pages } = buildEntityIndex(entities);
    const related = buildEntityRelated(entities, pages, { topPerCategory: 1 });
    expect(related["person/ali"]).toEqual([["organization", "union", "Union", 2]]);
    expect(related["organization/union"]).toEqual([["person", "ali", "Ali", 2]]);
    expect(related["person/budi"]).toEqual([
      ["person", "ali", "Ali", 2],
      ["organization", "union", "Union", 2],
    ]);
    expect(buildEntityRelated(entities, pages, { minBooks: 3 })).toEqual({});
  });

  test("limits to eight, ordering by shared books, category and Indonesian display name", () => {
    const people = ["Zaki", "Budi", "Citra", "Dewi", "Eka", "Fajar", "Gita", "Hadi", "Intan"].map(
      (name) => [name, 1],
    );
    const entities = new Map([
      [1, book([["Root", 2], ...people], [["Union", 1]])],
      [2, book([["Root", 2], ...people], [["Union", 1]])],
      [
        3,
        book(
          [
            ["Root", 2],
            ["Zaki", 1],
          ],
          [["Union", 1]],
        ),
      ],
    ]);
    const { pages } = buildEntityIndex(entities);
    expect(
      buildEntityRelated(entities, pages)["person/root"].map((row) => [row[2], row[3]]),
    ).toEqual([
      ["Zaki", 3],
      ["Union", 3],
      ["Budi", 2],
      ["Citra", 2],
      ["Dewi", 2],
      ["Eka", 2],
      ["Fajar", 2],
      ["Gita", 2],
    ]);
    delete pages["person/zaki"];
    expect(buildEntityRelated(entities, pages)["person/root"][0]).toEqual([
      "organization",
      "union",
      "Union",
      3,
    ]);
  });
});

/** The ranking half of the build, which most tests care about. */
const indexOf = (
  entities: EntityStore,
  options?: { top?: number; minBooks?: number; version?: number | null; builtAt?: string | null },
) => buildEntityIndex(entities, options).index;

describe("buildEntityIndex ranking", () => {
  test("sums mentions across books and counts each book once per name", () => {
    const index = indexOf(
      new Map([
        [1, book([["Sukarno", 5]])],
        [2, book([["Sukarno", 3]])],
        [3, book([["Hatta", 9]])],
      ]),
    );
    expect(index.books).toBe(3);
    expect(index.person).toEqual([["Sukarno", 8, 2, "sukarno"]]);
  });

  test("a name listed by a single book is left out, however often it is mentioned", () => {
    const index = indexOf(
      new Map([
        [1, book([["Munir", 300]])],
        [2, book([["Hatta", 2]])],
        [3, book([["Hatta", 1]])],
      ]),
    );
    expect(index.person).toEqual([["Hatta", 3, 2, "hatta"]]);
  });

  test("case and padding merge, the most mentioned spelling is shown, and variants of a name stay apart", () => {
    const index = indexOf(
      new Map([
        [1, book([], [["KontraS", 10]])],
        [
          2,
          book(
            [],
            [
              ["KONTRAS", 4],
              ["  kontraS ", 1],
            ],
          ),
        ],
        [3, book([["Sukarno", 2]])],
        [4, book([["Soekarno", 2]])],
      ]),
    );
    expect(index.organization).toEqual([["KontraS", 15, 2, "kontras"]]);
    // "Sukarno" and "Soekarno" are different names (the Rust job already applies the reference spelling), and each
    // appears in one book here, so neither clears the two-book threshold.
    expect(index.person).toEqual([]);
  });

  test("ranks by mentions, then books, then name, and keeps only the top rows", () => {
    const records = new Map([
      [
        1,
        book(
          [],
          [],
          [
            ["B", 4],
            ["A", 4],
            ["C", 9],
            ["D", 1],
          ],
        ),
      ],
      [
        2,
        book(
          [],
          [],
          [
            ["B", 0],
            ["A", 0],
            ["C", 0],
            ["D", 1],
          ],
        ),
      ],
      [
        3,
        book(
          [],
          [],
          [
            ["B", 0],
            ["A", 0],
            ["C", 0],
            ["D", 1],
          ],
        ),
      ],
    ]);
    // Zero counts are not mentions: only C (1 book) and D (3 books) could qualify, and C is one book.
    expect(indexOf(records).location.map((row: EntityIndexRow) => row[0])).toEqual(["D"]);
    const two = new Map([
      [
        1,
        book(
          [],
          [],
          [
            ["B", 4],
            ["A", 4],
            ["C", 9],
          ],
        ),
      ],
      [
        2,
        book(
          [],
          [],
          [
            ["B", 1],
            ["A", 1],
            ["C", 1],
          ],
        ),
      ],
    ]);
    expect(indexOf(two, { top: 2 }).location.map((row: EntityIndexRow) => row[0])).toEqual([
      "C",
      "A",
    ]);
  });

  test("malformed rows are ignored and an empty store gives empty lists", () => {
    const index = indexOf(
      new Map([
        [1, { person: [["", 3], [null, 2], ["X", "many"], ["Y"]] }],
        [2, undefined],
      ]),
    );
    const categories: EntityCategory[] = [
      "person",
      "organization",
      "location",
      "event",
      "law",
      "year",
    ];
    for (const category of categories) {
      expect(index[category]).toEqual([]);
    }
    expect(index.books).toBe(2);
    expect(indexOf(new Map()).books).toBe(0);
  });

  test("events, laws and years are ranked like names, and a store written before them still works", () => {
    const index = indexOf(
      new Map([
        [1, book([], [], [], [["Pemilu 2024", 6]], [["UUD 1945", 2]], [["1965", 4]])],
        [2, book([], [], [], [["Pemilu 2024", 2]], [["UUD 1945", 3]], [["1965", 1]])],
        [3, { person: [["Sukarno", 2]] }],
      ]),
    );
    expect(index.event).toEqual([["Pemilu 2024", 8, 2, "pemilu-2024"]]);
    expect(index.law).toEqual([["UUD 1945", 5, 2, "uud-1945"]]);
    expect(index.year).toEqual([["1965", 5, 2, "1965"]]);
    expect(index.person).toEqual([]);
  });

  test("the shown spelling is the most mentioned one, and a capitalised one wins a close call", () => {
    const close = indexOf(
      new Map([
        [1, book([], [], [], [["Revolusi Indonesia", 4]])],
        [2, book([], [], [], [["revolusi Indonesia", 3]])],
      ]),
    );
    expect(close.event[0]![0]).toBe("Revolusi Indonesia");
    const lowerWins = indexOf(
      new Map([
        [1, book([], [], [], [["Revolusi Indonesia", 1]])],
        [2, book([], [], [], [["revolusi Indonesia", 9]])],
      ]),
    );
    expect(lowerWins.event[0]![0]).toBe("revolusi Indonesia");
  });
});

describe("buildEntityIndex name pages", () => {
  test("a page holds every book of the name, most mentioned first, keyed by category and slug", () => {
    const { pages } = buildEntityIndex(
      new Map([
        [10, book([["Sukarno", 2]])],
        [11, book([["Sukarno", 5]])],
        [12, book([["Sukarno", 1]])],
      ]),
      { version: 5, builtAt: "2026-12-08T00:00:00Z" },
    );
    expect(pages["person/sukarno"]).toEqual({
      name: "Sukarno",
      mentions: 8,
      books: [
        [11, 5],
        [10, 2],
        [12, 1],
      ],
    });
  });

  test("names below the two-book threshold get no page, matching the ranking", () => {
    const { pages } = buildEntityIndex(new Map([[1, book([["Munir", 300]])]]));
    expect(Object.keys(pages)).toEqual([]);
    const withTwo = buildEntityIndex(
      new Map([
        [1, book([["Munir", 3]])],
        [2, book([["Munir", 1]])],
      ]),
    );
    expect(Object.keys(withTwo.pages)).toEqual(["person/munir"]);
  });

  test("slug collisions get a numeric suffix in rank order", () => {
    const { pages } = buildEntityIndex(
      new Map([
        [
          1,
          book([
            ["A.B", 2],
            ["A-B", 2],
          ]),
        ],
        [
          2,
          book([
            ["A.B", 1],
            ["A-B", 1],
          ]),
        ],
      ]),
    );
    // Both slugs are "a-b" after slugification, so the second name (in rank order) gets -2.
    expect(Object.keys(pages).sort()).toEqual(["person/a-b", "person/a-b-2"]);
  });
});

describe("storeIsUsable", () => {
  test("an older store is shown, a newer or malformed one is refused", () => {
    expect(storeIsUsable(5, 5)).toBe(true);
    expect(storeIsUsable(3, 5)).toBe(true);
    expect(storeIsUsable(6, 5)).toBe(false);
    for (const bad of [undefined, null, 0, -1, 2.5, "5", Number.NaN]) {
      expect(storeIsUsable(bad, 5)).toBe(false);
    }
  });
});
