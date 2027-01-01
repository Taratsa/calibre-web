import { getAllBooks } from '~/data';
import { bookPath } from './book-url';

// Sample of recent books with a real cover; the wall shows only these, so the page stays small.
const WALL_SIZE = 120;

function tile(b: ReturnType<typeof getAllBooks>[number]) {
  return {
    id: b.id,
    t: b.title,
    a: b.authors.map((x) => x.name).join(', '),
    y: b.pubdate ? b.pubdate.slice(0, 4) : '',
    p: b.publisher?.name ?? '',
    tags: b.tags.slice(0, 4),
    f: b.formats,
    u: bookPath(b),
    c: b.cover_url.replace(/\?.*$/, ''),
  };
}

let tiles: ReturnType<typeof tile>[] | undefined;

/** The newest covered books of the Jelajah wall. `books.json` is already newest-added first, so no sort is needed. */
export function wallTiles() {
  if (!tiles) {
    tiles = [];
    for (const book of getAllBooks()) {
      if (book.has_cover && tiles.push(tile(book)) === WALL_SIZE) break;
    }
  }
  return tiles;
}
