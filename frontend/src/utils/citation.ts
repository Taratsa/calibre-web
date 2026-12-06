import { decodeHTML } from 'entities';
import type { BookSummary } from '~/data/types';
import { isUnknownAuthor, isUnknownPublisher } from './authors';
import { reliablePubdate } from './pubdate';

export type CitationBook = Pick<BookSummary, 'id' | 'title' | 'authors' | 'publisher' | 'pubdate' | 'timestamp' | 'identifiers'>;
export type CitationStyle = 'apa' | 'mla' | 'chicago' | 'harvard' | 'bibtex' | 'ris';

// Metadata is plain text, not HTML; collapse line breaks so it cannot introduce RIS fields.
function text(value: string): string {
  return decodeHTML(value).replace(/[\u0000-\u001f\u007f]+/g, ' ').replace(/\s+/g, ' ').trim();
}

function bib(value: string): string {
  return value.replace(/[\\{}%&#_$^~]/g, (char) => ({
    '\\': '\\textbackslash{}', '{': '\\{', '}': '\\}', '%': '\\%', '&': '\\&',
    '#': '\\#', '_': '\\_', '$': '\\$', '^': '\\textasciicircum{}', '~': '\\textasciitilde{}',
  })[char]!);
}

/** Plain-text citations. Pass the same absolute canonical URL used by the book page. */
export function bookCitations(book: CitationBook, canonicalUrl: string): Record<CitationStyle, string> {
  const title = text(book.title);
  const authors = book.authors.map((author) => text(author.name)).filter((name) => name && !isUnknownAuthor(name));
  const publisherName = text(book.publisher?.name ?? '');
  const publisher = publisherName && !isUnknownPublisher(publisherName) ? publisherName : '';
  const date = reliablePubdate(book);
  const year = date?.slice(0, 4) || '';
  const url = text(canonicalUrl);
  const names = authors.join(', ');
  const isbn = book.identifiers.find((identifier) => identifier.type.toLowerCase() === 'isbn' && text(identifier.value));
  const parts = (...values: string[]) => values.filter(Boolean).join(' ');
  const citationTitle = title || '[Untitled]';

  const bibFields = [
    `  title = {${bib(citationTitle)}}`,
    authors.length ? `  author = {${authors.map((name) => `{${bib(name)}}`).join(' and ')}}` : '',
    year ? `  year = {${year}}` : '',
    publisher ? `  publisher = {${bib(publisher)}}` : '',
    isbn ? `  isbn = {${bib(text(isbn.value))}}` : '',
    `  url = {${bib(url)}}`,
  ].filter(Boolean);
  const risFields = [
    'TY  - BOOK',
    `TI  - ${citationTitle}`,
    ...authors.map((name) => `AU  - ${name}`),
    year ? `PY  - ${year}` : '',
    publisher ? `PB  - ${publisher}` : '',
    isbn ? `SN  - ${text(isbn.value)}` : '',
    `UR  - ${url}`,
    'ER  -',
  ].filter(Boolean);

  return {
    apa: parts(names ? `${names}.` : '', `(${year || 'n.d.'}).`, `${citationTitle}.`, publisher ? `${publisher}.` : '', url),
    mla: parts(names ? `${names}.` : '', `${citationTitle}.`, publisher ? `${publisher}${year ? ',' : '.'}` : '', year ? `${year}.` : '', url),
    chicago: parts(names ? `${names}.` : '', `${citationTitle}.`, publisher && year ? `${publisher}, ${year}.` : publisher ? `${publisher}.` : year ? `${year}.` : '', url),
    harvard: parts(names, `(${year || 'n.d.'}).`, `${citationTitle}.`, publisher ? `${publisher}.` : '', `Tersedia di: ${url}`),
    bibtex: `@book{taratsa${book.id},\n${bibFields.join(',\n')}\n}`,
    ris: risFields.join('\n'),
  };
}
