import type { APIRoute } from 'astro';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { getAllBooks } from '~/data';
import { bookPath } from '~/utils/book-url';
import { FEED_LIMIT, atomDate, plainText, renderAtom, type FeedEntry } from '~/utils/feed';

const SITE = 'https://pustaka.taratsa.id';
const CONTENT_DIR = join(process.cwd(), 'src', 'data', 'books');

/** The description of one book (its detail file), or '' when it has none or the file is missing. */
function description(id: number): string {
  try {
    const detail = JSON.parse(readFileSync(join(CONTENT_DIR, `${id}.json`), 'utf8')) as { comment?: string | null };
    return plainText(detail.comment ?? '');
  } catch {
    return '';
  }
}

/**
 * The newest books, by `timestamp` (when the book was added). `pubdate` is not used: for most books it is Calibre's
 * import-date placeholder, so it says nothing about when a book appeared here.
 */
function newestBooks(): FeedEntry[] {
  return getAllBooks()
    .filter((book) => atomDate(book.timestamp) !== null)
    .sort((a, b) => (atomDate(b.timestamp) as string).localeCompare(atomDate(a.timestamp) as string) || b.id - a.id)
    .slice(0, FEED_LIMIT)
    .map((book) => ({
      id: book.id,
      title: book.title,
      url: `${SITE}${bookPath(book)}/`,
      authors: book.authors.map((author) => author.name),
      tags: book.tags,
      added: book.timestamp,
      modified: book.last_modified,
      summary: description(book.id),
    }));
}

// The catalogue only changes on a reseed + image rebuild, so the feed is built once per process.
let cached: string | null = null;

export const GET: APIRoute = () => {
  cached ??= renderAtom(newestBooks(), {
    site: SITE,
    selfPath: '/feed.atom',
    title: 'Pustaka Taratsa: buku terbaru',
    subtitle: `${FEED_LIMIT} buku yang terakhir ditambahkan ke Pustaka Taratsa`,
    lang: 'id',
    owner: 'Pustaka Taratsa',
  });
  return new Response(cached, {
    headers: {
      'Content-Type': 'application/atom+xml; charset=utf-8',
      'Cache-Control': 'public, max-age=900, s-maxage=900, stale-while-revalidate=86400',
    },
  });
};
