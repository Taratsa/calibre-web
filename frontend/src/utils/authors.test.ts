import { authorLabel, bylineHtml, isUnknownAuthor, isUnknownPublisher } from './authors';

const unknown = { id: 668, name: 'Tidak diketahui' };
const publisher = { id: 1983, name: 'De Tijd' };

describe('bylineHtml', () => {
  test('a placeholder author is replaced by a link to the publisher', () => {
    expect(bylineHtml([unknown], publisher)).toBe('<a href="/publisher/1983/">De Tijd</a>');
    expect(bylineHtml([{ id: 1, name: 'Unknown' }], publisher)).toBe('<a href="/publisher/1983/">De Tijd</a>');
  });

  test('a real author is left alone, even when a publisher exists', () => {
    const html = bylineHtml([{ id: 5, name: 'Pramoedya Ananta Toer' }], publisher);
    expect(html).toContain('Pramoedya Ananta Toer');
    expect(html).not.toContain('/publisher/');
  });

  test('the placeholder stays when there is no usable publisher to show instead', () => {
    for (const none of [null, { id: 9, name: '   ' }, { id: 9, name: '[s.n.]' }, { id: 9, name: 's.n]' }, { id: 9, name: 'Unknown' }]) {
      expect(bylineHtml([unknown], none)).toContain('Tidak diketahui');
    }
  });

  test('a book with no authors at all shows nothing extra', () => {
    expect(bylineHtml([], publisher)).toBe('');
  });

  test('a blank author name gets a visible label instead of an empty link', () => {
    expect(authorLabel('   ')).toBe('Tanpa nama');
    expect(authorLabel('Pramoedya')).toBe('Pramoedya');
    expect(bylineHtml([{ id: 8234, name: '' }], null)).toContain('Tanpa nama');
  });

  test('the publisher name is HTML-decoded once and escaped on output', () => {
    expect(bylineHtml([unknown], { id: 2, name: 'Bebaskan &amp; Merdeka' })).toBe('<a href="/publisher/2/">Bebaskan &amp; Merdeka</a>');
    expect(bylineHtml([unknown], { id: 3, name: '<img src=x onerror=1>' })).toBe('<a href="/publisher/3/">&lt;img src=x onerror=1&gt;</a>');
  });
});

describe('placeholders', () => {
  test('author placeholders ignore case, spacing and a trailing full stop', () => {
    for (const name of ['Tidak diketahui', 'tidak diketahui.', ' UNKNOWN ', 'Unknown', '  ']) expect(isUnknownAuthor(name)).toBe(true);
    for (const name of ['Anonim', 'Komnas HAM', 'Unknown Pleasures']) expect(isUnknownAuthor(name)).toBe(false);
  });

  test('every sine-nomine spelling in the library is an unknown publisher; real ones are not', () => {
    for (const name of ['[s.n.]', '[s.n]', 's.n.', '[sn.]', 's.n]', '[s.n.', 's.n.]']) expect(isUnknownPublisher(name)).toBe(true);
    for (const name of ['Taratsa', 'KONTRAS', 'Landsdrukkerij', 'Sedane (Sedane Foundation)']) expect(isUnknownPublisher(name)).toBe(false);
  });
});
