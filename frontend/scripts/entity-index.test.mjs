import { buildEntityIndex } from './entity-index.mjs';

const book = (person = [], organization = [], location = []) => ({ person, organization, location });

describe('buildEntityIndex', () => {
  test('sums mentions across books and counts each book once per name', () => {
    const index = buildEntityIndex(
      new Map([
        [1, book([['Sukarno', 5]])],
        [2, book([['Sukarno', 3]])],
        [3, book([['Hatta', 9]])],
      ]),
    );
    expect(index.books).toBe(3);
    expect(index.person).toEqual([['Sukarno', 8, 2]]);
  });

  test('a name listed by a single book is left out, however often it is mentioned', () => {
    const index = buildEntityIndex(new Map([[1, book([['Munir', 300]])], [2, book([['Hatta', 2]])], [3, book([['Hatta', 1]])]]));
    expect(index.person).toEqual([['Hatta', 3, 2]]);
  });

  test('case and padding merge, the most mentioned spelling is shown, and variants of a name stay apart', () => {
    const index = buildEntityIndex(
      new Map([
        [1, book([], [['KontraS', 10]])],
        [2, book([], [['KONTRAS', 4], ['  kontraS ', 1]])],
        [3, book([['Sukarno', 2]])],
        [4, book([['Soekarno', 2]])],
      ]),
    );
    expect(index.organization).toEqual([['KontraS', 15, 2]]);
    expect(index.person).toEqual([]);
  });

  test('ranks by mentions, then books, then name, and keeps only the top rows', () => {
    const records = new Map([
      [1, book([], [], [['B', 4], ['A', 4], ['C', 9], ['D', 1]])],
      [2, book([], [], [['B', 0], ['A', 0], ['C', 0], ['D', 1]])],
      [3, book([], [], [['B', 0], ['A', 0], ['C', 0], ['D', 1]])],
    ]);
    // Zero counts are not mentions: only C (1 book) and D (3 books) could qualify, and C is one book.
    expect(buildEntityIndex(records).location).toEqual([['D', 3, 3]]);
    const two = new Map([
      [1, book([], [], [['B', 4], ['A', 4], ['C', 9]])],
      [2, book([], [], [['B', 1], ['A', 1], ['C', 1]])],
    ]);
    expect(buildEntityIndex(two, { top: 2 }).location).toEqual([['C', 10, 2], ['A', 5, 2]]);
  });

  test('malformed rows are ignored and an empty store gives empty lists', () => {
    const index = buildEntityIndex(new Map([[1, { person: [['', 3], [null, 2], ['X', 'many'], ['Y']] }], [2, undefined]]));
    expect(index).toEqual({ books: 2, version: null, built_at: null, person: [], organization: [], location: [] });
    expect(buildEntityIndex(new Map())).toEqual({ books: 0, version: null, built_at: null, person: [], organization: [], location: [] });
  });
});
