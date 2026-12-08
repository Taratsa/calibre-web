import { buildEntityIndex, storeIsUsable } from './entity-index.mjs';

const book = (person = [], organization = [], location = [], event = [], law = [], year = []) => ({
  person,
  organization,
  location,
  event,
  law,
  year,
});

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
    for (const category of ['person', 'organization', 'location', 'event', 'law', 'year']) {
      expect(index[category]).toEqual([]);
    }
    expect(index.books).toBe(2);
    expect(buildEntityIndex(new Map()).books).toBe(0);
  });

  test('events, laws and years are ranked like names, and a store written before them still works', () => {
    const index = buildEntityIndex(
      new Map([
        [1, book([], [], [], [['Pemilu 2024', 6]], [['UUD 1945', 2]], [['1965', 4]])],
        [2, book([], [], [], [['Pemilu 2024', 2]], [['UUD 1945', 3]], [['1965', 1]])],
        [3, { person: [['Sukarno', 2]] }],
      ]),
    );
    expect(index.event).toEqual([['Pemilu 2024', 8, 2]]);
    expect(index.law).toEqual([['UUD 1945', 5, 2]]);
    expect(index.year).toEqual([['1965', 5, 2]]);
    expect(index.person).toEqual([]);
  });

  test('the shown spelling is the most mentioned one, and a capitalised one wins a close call', () => {
    const close = buildEntityIndex(
      new Map([
        [1, book([], [], [], [['Revolusi Indonesia', 4]])],
        [2, book([], [], [], [['revolusi Indonesia', 3]])],
      ]),
    );
    expect(close.event).toEqual([['Revolusi Indonesia', 7, 2]]);
    const lowerWins = buildEntityIndex(
      new Map([
        [1, book([], [], [], [['Revolusi Indonesia', 1]])],
        [2, book([], [], [], [['revolusi Indonesia', 9]])],
      ]),
    );
    expect(lowerWins.event).toEqual([['revolusi Indonesia', 10, 2]]);
  });
});

describe('storeIsUsable', () => {
  test('an older store is shown, a newer or malformed one is refused', () => {
    expect(storeIsUsable(5, 5)).toBe(true);
    expect(storeIsUsable(3, 5)).toBe(true);
    expect(storeIsUsable(6, 5)).toBe(false);
    for (const bad of [undefined, null, 0, -1, 2.5, '5', Number.NaN]) {
      expect(storeIsUsable(bad, 5)).toBe(false);
    }
  });
});
