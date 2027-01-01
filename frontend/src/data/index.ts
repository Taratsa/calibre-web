import type { BookSummary, BookDetail, Author, AuthorText, EntityIndex, EntityPage, SeriesEntry, Publisher, Category, Language, RatingBucket } from './types';
import { kindPath } from '~/utils/entities';
import { sortBooks, type KoleksiSort } from '~/utils/koleksi';
import { reliablePubdate } from '~/utils/pubdate';
import { readDataJson } from './load';
import type { CollectionAnalytics, EntityRelated } from './types';

export function getCollectionAnalytics(): CollectionAnalytics {
  return readDataJson<CollectionAnalytics>('collection-analytics');
}

export function getEntityRelated(category: string, slug: string): EntityRelated[] {
  return readDataJson<Record<string, EntityRelated[]>>('entity-related')[`${category}/${slug}`] ?? [];
}

const booksIndex = readDataJson<BookSummary[]>('books');
const authorsIndex = readDataJson<Author[]>('authors');
const seriesIndex = readDataJson<SeriesEntry[]>('series');
const publishersIndex = readDataJson<Publisher[]>('publishers');
const categoriesIndex = readDataJson<Category[]>('categories');
const languagesIndex = readDataJson<Language[]>('languages');
const ratingsIndex = readDataJson<RatingBucket[]>('ratings');
const shelvesIndex = readDataJson<ShelfSummary[]>('shelves');
const popularIndex = readDataJson<PopularEntry[]>('popular');
const entityIndex = readDataJson<EntityIndex>('entity-index');

// entity-pages.json (4 MB, 22 MB parsed) is kept only for the name pages that read one entry from it; the two lookups
// built from it below parse it without keeping it.
const entityPagesData = (keep = true) => readDataJson<Record<string, EntityPage>>('entity-pages', keep);

export function getAllBooks(): BookSummary[] {
  return booksIndex as BookSummary[];
}
// Newest added first (`books.json` order); every index below keeps that order.
const books = booksIndex as BookSummary[];

let booksById: ReadonlyMap<number, BookSummary> | undefined;
let booksBySlug: ReadonlyMap<string, BookSummary> | undefined;

/** Every book by id. Built once per process and shared by all requests. */
export function getBooksById(): ReadonlyMap<number, BookSummary> {
  return (booksById ??= new Map(books.map((book) => [book.id, book])));
}

/** Every book that has a slug, by slug. Built once per process and shared by all requests. */
export function getBooksBySlug(): ReadonlyMap<string, BookSummary> {
  if (!booksBySlug) {
    const map = new Map<string, BookSummary>();
    for (const book of books) if (book.slug) map.set(book.slug, book);
    booksBySlug = map;
  }
  return booksBySlug;
}

const booksByAuthorIndex = new Map<number, BookSummary[]>();
const booksBySeriesIndex = new Map<number, BookSummary[]>();
const booksByPublisherIndex = new Map<number, BookSummary[]>();
const booksByCategoryIndex = new Map<string, BookSummary[]>();
const booksByLanguageIndex = new Map<string, BookSummary[]>();
for (const book of books) {
  for (const author of book.authors) (booksByAuthorIndex.get(author.id) ?? (booksByAuthorIndex.set(author.id, []), booksByAuthorIndex.get(author.id)!)).push(book);
  if (book.series) (booksBySeriesIndex.get(book.series.id) ?? (booksBySeriesIndex.set(book.series.id, []), booksBySeriesIndex.get(book.series.id)!)).push(book);
  for (const publisher of book.publishers) (booksByPublisherIndex.get(publisher.id) ?? (booksByPublisherIndex.set(publisher.id, []), booksByPublisherIndex.get(publisher.id)!)).push(book);
  for (const category of book.tags) (booksByCategoryIndex.get(category) ?? (booksByCategoryIndex.set(category, []), booksByCategoryIndex.get(category)!)).push(book);
  for (const language of book.languages) (booksByLanguageIndex.get(language) ?? (booksByLanguageIndex.set(language, []), booksByLanguageIndex.get(language)!)).push(book);
}

export function getAllAuthors(): Author[] {
  return authorsIndex as Author[];
}

/** The word cloud of an author's books, or null when the author has none (too few books with text). */
export function authorText(authorId: number): AuthorText | null {
  return readDataJson<Record<string, AuthorText>>('author-text')[authorId] ?? null;
}

export function getAllSeries(): SeriesEntry[] {
  return seriesIndex as SeriesEntry[];
}

/** Most mentioned people, organisations and places of the books the entity job has processed. */
export function getEntityIndex(): EntityIndex {
  return entityIndex as EntityIndex;
}

/** One name's page entry, or null when no such page exists (a name below the two-book threshold has none). */
export function getEntityPage(category: string, slug: string): EntityPage | null {
  return entityPagesData()[`${category}/${slug}`] ?? null;
}

/** One row of a browse list: enough to render a link and its counts. */
export interface EntityNameEntry {
  name: string;
  mentions: number;
  books: number;
  slug: string;
}

let entityByName: Map<string, string> | null = null;
let entityNamesByCategory: Map<string, EntityNameEntry[]> | null = null;

/** Both lookups over `entity-pages.json`, from one parse that is not kept. */
function entityLookups() {
  if (!entityByName || !entityNamesByCategory) {
    entityByName = new Map();
    entityNamesByCategory = new Map();
    for (const [key, page] of Object.entries(entityPagesData(false))) {
      const [categoryKey, slug] = key.split('/');
      entityByName.set(`${categoryKey}:${page.name.toLowerCase()}`, key);
      const list = entityNamesByCategory.get(categoryKey) ?? [];
      list.push({ name: page.name, mentions: page.mentions, books: page.books.length, slug });
      entityNamesByCategory.set(categoryKey, list);
    }
    for (const list of entityNamesByCategory.values()) {
      list.sort((a, b) => b.mentions - a.mentions || a.name.localeCompare(b.name, 'id'));
    }
  }
  return { byName: entityByName, byCategory: entityNamesByCategory };
}

/**
 * The path of a name's page, e.g. `/entitas/tokoh/sukarno/`, or null when the name has no page. Looked up by
 * `<category>:<lower-case name>`, the same merge the seed applies, so a book page can link the names it lists.
 */
export function entityPath(category: string, name: string): string | null {
  const key = entityLookups().byName.get(`${category}:${name.trim().toLowerCase()}`);
  if (!key) return null;
  const [categoryKey, slug] = key.split('/');
  return `/entitas/${kindPath(categoryKey)}/${slug}/`;
}

/**
 * Every name with a page in `category`, most mentioned first. Built once from `entity-pages.json`, which already holds
 * every name (the ten-per-category cut applies to the homepage index only).
 */
export function getEntityNames(category: string): EntityNameEntry[] {
  return entityLookups().byCategory.get(category) ?? [];
}

export function getAllPublishers(): Publisher[] {
  return publishersIndex as Publisher[];
}

export function getAllCategories(): Category[] {
  return categoriesIndex as Category[];
}

export function getAllLanguages(): Language[] {
  return languagesIndex as Language[];
}

export function getAllRatings(): RatingBucket[] {
  return ratingsIndex as RatingBucket[];
}

export interface ShelfSummary { id: number; name: string; book_ids: number[] }

export function getShelves(): ShelfSummary[] {
  return shelvesIndex as ShelfSummary[];
}

let shelvesByBook: Map<number, ShelfSummary[]> | undefined;

/** The public shelves holding a book, in shelf order. */
export function getShelvesForBook(bookId: number): ShelfSummary[] {
  if (!shelvesByBook) {
    shelvesByBook = new Map();
    for (const shelf of getShelves()) {
      for (const id of new Set(shelf.book_ids)) {
        const list = shelvesByBook.get(id);
        if (list) list.push(shelf);
        else shelvesByBook.set(id, [shelf]);
      }
    }
  }
  return shelvesByBook.get(bookId) ?? [];
}

interface PopularEntry { book_id: number; total_downloads: number }

export function getPopularBooks(): BookSummary[] {
  const bookMap = getBooksById();
  const popular = popularIndex as PopularEntry[];
  return popular
    .map(p => bookMap.get(p.book_id))
    .filter((b): b is BookSummary => b !== undefined);
}

const downloadCounts = new Map<number, number>((popularIndex as PopularEntry[]).map((entry) => [entry.book_id, entry.total_downloads]));
const koleksiLists = new Map<KoleksiSort, BookSummary[]>();

/** Every book in a Koleksi order, computed once per process: the reseed recreates the container, so it cannot go stale. */
export function getKoleksiBooks(sort: KoleksiSort): BookSummary[] {
  let list = koleksiLists.get(sort);
  if (!list) {
    list = sortBooks(books, sort, downloadCounts);
    koleksiLists.set(sort, list);
  }
  return list;
}

let datedBookCount: number | undefined;

/** How many books have a publication date we trust (the rest go last when sorting by year). */
export function getDatedBookCount(): number {
  datedBookCount ??= books.filter((book) => reliablePubdate(book) !== null).length;
  return datedBookCount;
}

export function booksByAuthor(authorId: number): BookSummary[] {
  return booksByAuthorIndex.get(authorId) || [];
}
export function booksBySeries(seriesId: number): BookSummary[] {
  return booksBySeriesIndex.get(seriesId) || [];
}
export function booksByPublisher(publisherId: number): BookSummary[] {
  return booksByPublisherIndex.get(publisherId) || [];
}
export function booksByCategory(categoryName: string): BookSummary[] {
  return booksByCategoryIndex.get(categoryName) || [];
}
export function booksByCategoryId(categoryId: number): BookSummary[] {
  const cat = getCategoryById(categoryId);
  return cat ? booksByCategory(cat.name) : [];
}
export function getCategoryById(id: number): Category | undefined {
  return getAllCategories().find(c => c.id === id);
}
let categoryIdsByName: Map<string, number> | undefined;

/** The id of the category with this name, or undefined. */
export function getCategoryId(name: string): number | undefined {
  categoryIdsByName ??= new Map(getAllCategories().map((category) => [category.name, category.id]));
  return categoryIdsByName.get(name);
}
export function booksByLanguage(langCode: string): BookSummary[] {
  return booksByLanguageIndex.get(langCode) || [];
}
export function booksByFormat(format: string): BookSummary[] {
  const normalized = format.toLowerCase();
  return books.filter(book => book.formats.includes(normalized));
}
export function booksByRating(ratingId: number): BookSummary[] {
  const r = getAllRatings().find(x => x.id === ratingId);
  if (!r) return [];
  return getAllBooks().filter(b => b.rating && Math.round(b.rating.avg) === r.rating);
}

export const PAGE_SIZE = 30;

export function paginate<T>(items: T[], page: number, size: number = PAGE_SIZE) {
  const total = items.length;
  const totalPages = Math.max(1, Math.ceil(total / size));
  const safePage = Math.min(Math.max(1, page), totalPages);
  const start = (safePage - 1) * size;
  return {
    items: items.slice(start, start + size),
    page: safePage,
    totalPages,
    total,
  };
}

// Calibre stores ISO 639-2 codes ("ind"); og:locale, JSON-LD inLanguage and display names use ISO 639-1.
const ISO_639_1: Record<string, string> = {
  ind: 'id',
  eng: 'en',
  msa: 'ms',
  jav: 'jv',
  sun: 'su',
  nld: 'nl',
};

export function languageTag(code: string): string {
  return ISO_639_1[code] ?? code;
}

export function ogLocale(code: string): string {
  const map: Record<string, string> = {
    id: 'id_ID',
    en: 'en_US',
    jv: 'jv_ID',
    su: 'su_ID',
    ms: 'ms_MY',
    nl: 'nl_NL',
  };
  const tag = languageTag(code);
  return map[tag] || tag;
}

export function localeLanguageName(code: string): string {
  const map: Record<string, string> = {
    id: 'Bahasa Indonesia',
    en: 'English',
    jv: 'Basa Jawa',
    su: 'Basa Sunda',
    nl: 'Nederlands',
    ms: 'Bahasa Melayu',
  };
  return map[languageTag(code)] || code;
}

export function formatBytes(n: number | null | undefined): string {
  if (!n || n <= 0) return '';
  const units = ['B', 'KB', 'MB', 'GB'];
  let v = n;
  let i = 0;
  while (v >= 1024 && i < units.length - 1) { v /= 1024; i++; }
  return `${v.toFixed(v >= 10 ? 0 : 1)} ${units[i]}`;
}

export function readableFormats(formats: string[]): string[] {
  return Array.from(new Set(formats.map(f => f.toLowerCase()))).sort();
}
