import { bookCitations, type CitationBook } from './citation';

const book: CitationBook = {
  id: 42,
  title: 'Bumi Manusia',
  authors: [{ id: 1, name: 'Pramoedya Ananta Toer' }, { id: 2, name: 'Ayu Utami' }],
  publisher: { id: 1, name: 'Hasta Mitra' },
  pubdate: '1980-01-01',
  timestamp: '2020-01-01',
  identifiers: [{ type: 'isbn', value: '9781234567890' }],
};
const url = 'https://pustaka.taratsa.id/book/bumi-manusia/';

describe('bookCitations', () => {
  test('includes real metadata and the canonical URL in each format', () => {
    const citations = bookCitations(book, url);
    for (const citation of Object.values(citations)) expect(citation).toContain(url);
    expect(citations.apa).toContain('(1980)');
    expect(citations.mla).toContain('Hasta Mitra');
    expect(citations.chicago).toContain('Hasta Mitra, 1980');
    expect(citations.harvard).toContain('Tersedia di:');
    expect(citations.bibtex).toContain('author = {{Pramoedya Ananta Toer} and {Ayu Utami}}');
    expect(citations.bibtex).toContain('isbn = {9781234567890}');
    expect(citations.ris).toContain('AU  - Pramoedya Ananta Toer\nAU  - Ayu Utami');
    expect(citations.ris).toContain('SN  - 9781234567890');
  });

  test('omits unknown authors, publisher and import-date placeholders', () => {
    const citations = bookCitations({ ...book, authors: [{ id: 3, name: 'Unknown' }], publisher: { id: 2, name: '[s.n.]' }, pubdate: '2020-01-01', identifiers: [] }, url);
    expect(citations.apa).toContain('(n.d.)');
    expect(citations.bibtex).not.toMatch(/author =|publisher =|year =|isbn =/);
    expect(citations.ris).not.toMatch(/AU  -|PB  -|PY  -|SN  -/);
  });

  test('escapes BibTeX syntax and prevents RIS field injection', () => {
    const citations = bookCitations({ ...book, title: 'A {B} & C%\nAU  - forged', authors: [{ id: 1, name: 'A & B' }] }, url);
    expect(citations.bibtex).toContain('A \\{B\\} \\& C\\% AU - forged');
    expect(citations.ris).toContain('TI  - A {B} & C% AU - forged\n');
    expect(citations.ris).not.toContain('\nAU  - forged');
  });
});
