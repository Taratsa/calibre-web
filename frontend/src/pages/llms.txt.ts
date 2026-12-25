import type { APIRoute } from 'astro';
import { getAllBooks } from '~/data';

const SITE = 'https://pustaka.taratsa.id';

// https://llmstxt.org/ : H1, a blockquote summary, free text, then H2 sections holding link lists. Chrome's Lighthouse
// "agentic browsing" audit only fails on a server error, so this must always answer 200. Every link below is a route the
// site serves; keep it in step with robots.txt.ts (Content-Signal) and the discovery links in BaseLayout.astro.
export const GET: APIRoute = () => {
  const books = getAllBooks().length.toLocaleString('en-US');
  const body = `# Pustaka Taratsa

> Non-commercial digital library of rare books, zines and other literature related to Indonesia. About ${books} titles, free to read and download without an account. Mostly Indonesian-language, with some English, Dutch and Javanese; about 40% of titles have no language recorded. Material is collected from publicly accessible sources and intended to be public domain or freely licensed; errors of licence or copyright are corrected on report (see /about/).

Base URL: ${SITE}/

How to use this site:

- Each book has a page at \`/book/<slug>/\`. A numeric \`/book/<id>/\` redirects to it.
- The files are PDF and EPUB. The stable file URL is \`/files/<id>/pdf\` or \`/files/<id>/epub\`, where \`<id>\` is the book's numeric id.
- Where text has been extracted, \`/read/<id>/ocr/pdf/\` or \`/read/<id>/ocr/epub/\` serves it as plain HTML. PDF text is OCR and can contain errors, especially in old spelling and damaged scans.
- Catalogue search covers titles, authors, categories, series and publishers. Full-text search covers the text inside books and the subtitles of videos.
- Usage: content may be read and cited as reference and used to answer a user's question. It must not be used to train models (\`Content-Signal: ai-train=no, search=yes, ai-input=yes, use=reference\` in /robots.txt).

### Search syntax

In \`/search/?q=\` a quoted phrase matches whole words in order inside one field, \`-word\` and \`-"phrase"\` exclude, and all other words must match. Extra parameters narrow the result: \`title\`, \`author\`, \`publisher\`, \`series\`, \`tag\` (exact prefix), \`lang\` (ISO 639-2, for example \`ind\`, \`eng\`), \`format\` (\`pdf\` or \`epub\`), \`from\` and \`to\` (publication year) and \`sort\` (\`relevance\`, \`newest\`, \`title\`, \`year\`). Only some books have a reliable publication year, so a year filter leaves out the rest.

## Search and browse

- [Catalogue search](${SITE}/search/?q=sukarno): Titles, authors, categories, series and publishers. Replace the \`q\` value.
- [Full-text search](${SITE}/search/text/?q=reformasi): Passages from inside the books and video subtitles, with the position of each hit in the book.
- [Authors](${SITE}/author/): Every author, each with their books.
- [Categories](${SITE}/category/): Subjects and tags.
- [Series](${SITE}/series/)
- [Publishers](${SITE}/publisher/)
- [Languages](${SITE}/language/)
- [Formats](${SITE}/formats/)
- [Most downloaded](${SITE}/page/?urut=unduh-banyak)
- [Named entities](${SITE}/entitas/): People, organisations, places, events, laws and years found in the book text by a model. Rough, and not checked against labelled data.
- [Clippings](${SITE}/kliping/): Transcribed newspaper and newsletter clippings.
- [Gallery](${SITE}/galeri/): Photographs detected automatically on the pages of the PDFs, and images taken from the EPUBs, paginated with \`?page=N\` (24 per page); \`?book=<id>\` limits it to one book. Each page \`/galeri/<id>/\` links to its book and to the PDF reader at that page (or the EPUB reader), and shows the EPUB author's alt text or caption when there is one. PDF detection is automatic and can be wrong.
- [Videos](${SITE}/video/): Archive video catalogue with searchable subtitles where captions exist.
- [Library statistics](${SITE}/data/): Totals and text statistics for the whole collection.

## Machine-readable access

- [OPDS catalogue](${SITE}/opds): OPDS 1.2 (Atom). Send \`Accept: application/opds+json\` for OPDS 2.0. Includes search at \`/opds/search/<query>\`.
- [OAI-PMH](${SITE}/oai?verb=Identify): Dublin Core records (\`oai_dc\`) for harvesters.
- [Atom feed](${SITE}/feed.atom): The 50 most recently added books.
- [RSS feed](${SITE}/rss.xml): The same 50 books.
- [Torrent](${SITE}/torrent/): magnet links and .torrent files of the collection in append-only batches (each later batch holds only files not in an earlier one, plus a metadata.db snapshot); also a torrent of the whole collection, and a stable BEP 46 mutable magnet (\`xs=urn:btpk:\`) that always resolves to the newest whole-collection torrent.
- [Torrent RSS feed](${SITE}/torrent/rss.xml): RSS 2.0 of the batches, newest first, each with its .torrent as enclosure.
- [Sitemap](${SITE}/sitemap.xml)
- [OpenSearch description](${SITE}/opensearch.xml)
- [MCP server](${SITE}/mcp): Streamable HTTP JSON-RPC endpoint (POST). Read-only tools \`search_catalog\` (with \`query\`), \`search_book_text\` (with \`query\`), \`get_book\`, \`get_book_text\` and \`list_sections\`; runs as the anonymous visitor with the public library filters and rate limits.
- [API catalogue](${SITE}/.well-known/api-catalog): OPDS service links.
- [Agent resource directory](${SITE}/.well-known/ard.json): OPDS, API catalogue and MCP server discovery.

## About

- [About](${SITE}/about/): Purpose, sources and how to report a copyright or licence error.
- [Accessibility statement](${SITE}/aksesibilitas/)
- [Preservation policy](${SITE}/kebijakan-preservasi/): what is kept, how file integrity is checked, and what is not yet done.
- [Report a metadata or licence problem](${SITE}/lapor/): public form for wrong book metadata and copyright or licence claims.
- [Privacy policy](${SITE}/kebijakan-privasi/): what is logged on taratsa.id and pustaka.taratsa.id, who processes it, and the visitor's choices.
- [robots.txt](${SITE}/robots.txt)
`;
  return new Response(body, {
    headers: {
      'Content-Type': 'text/plain; charset=utf-8',
      'Cache-Control': 'public, max-age=3600',
    },
  });
};
