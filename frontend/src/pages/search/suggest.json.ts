import type { APIRoute } from 'astro';
import { getBooksById } from '~/data';
import { bookPath } from '~/utils/book-url';
import { FulltextUnavailable, suggestTitles } from '~/utils/fulltext';

/** Books for the search box while someone types: `[{title, authors, url}]`, empty when the index is unavailable. */
export const GET: APIRoute = async ({ url, request }) => {
  let found: Awaited<ReturnType<typeof suggestTitles>> = [];
  let cache = 'public, max-age=60, s-maxage=300';
  try {
    found = await suggestTitles(url.searchParams.get('q') ?? '', request.signal);
  } catch (error) {
    if (!(error instanceof FulltextUnavailable)) throw error;
    if (!request.signal.aborted) console.error(`[suggest] ${error.message}`);
    cache = 'no-store';
  }
  const books = getBooksById();
  // A book removed since the last index rebuild would be a dead link.
  const body = found.flatMap((hit) => {
    const book = books.get(hit.bookId);
    return book ? [{ title: hit.title, authors: hit.authors, url: bookPath(book) }] : [];
  });
  return Response.json(body, { headers: { 'Cache-Control': cache } });
};
