import { decodeHTML } from 'entities';
import { getAllAuthors, getAllBooks, getAllCategories, getAllPublishers } from '~/data';
import { authorPath } from './author-url';
import { isUnknownAuthor, isUnknownPublisher } from './authors';
import { topFacets, type FacetRow } from './facets';

const SIDEBAR_LIMIT = 12;

export interface BrowseFacets {
  categories: FacetRow[];
  authors: FacetRow[];
  publishers: FacetRow[];
  totals: { categories: number; authors: number; publishers: number };
}

let cached: BrowseFacets | null = null;

const plain = (name: string) => decodeHTML(name).replace(/\|/g, ',').trim();

/**
 * What the "Koleksi" sidebar lists: the categories, authors and publishers carried by the most books, over the whole
 * catalogue. "Unknown" authors and "[s.n.]" publishers are placeholders (12,360 books alone list "Tidak diketahui") and
 * would only crowd out the real names. Built once per process from the same snapshot the pages use.
 */
export function getBrowseFacets(): BrowseFacets {
  if (cached) return cached;
  const books = getAllBooks();
  const categoryIds = new Map(getAllCategories().map((category) => [category.name, category.id]));
  cached = {
    categories: topFacets(
      books,
      (book) =>
        book.tags
          .filter((tag) => categoryIds.has(tag))
          .map((tag) => ({ key: tag, label: plain(tag), href: `/category/${categoryIds.get(tag)}/` })),
      SIDEBAR_LIMIT,
    ),
    authors: topFacets(
      books,
      (book) =>
        book.authors
          .filter((author) => !isUnknownAuthor(author.name))
          .map((author) => ({ key: String(author.id), label: plain(author.name), href: `${authorPath(author)}/` })),
      SIDEBAR_LIMIT,
    ),
    publishers: topFacets(
      books,
      (book) =>
        book.publishers
          .filter((publisher) => !isUnknownPublisher(publisher.name))
          .map((publisher) => ({ key: String(publisher.id), label: plain(publisher.name), href: `/publisher/${publisher.id}/` })),
      SIDEBAR_LIMIT,
    ),
    totals: { categories: getAllCategories().length, authors: getAllAuthors().length, publishers: getAllPublishers().length },
  };
  return cached;
}
