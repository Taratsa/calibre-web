import { FEED_LIMIT, atomDate, plainText, renderAtom, renderRss, rssDate, xmlText, type FeedEntry } from './feed';

const options = {
  site: 'https://pustaka.example',
  selfPath: '/feed.atom',
  title: 'Buku terbaru',
  subtitle: 'sub',
  lang: 'id',
  owner: 'Pustaka',
};

const entry = (over: Partial<FeedEntry> = {}): FeedEntry => ({
  id: 7,
  title: 'Judul',
  url: 'https://pustaka.example/book/judul-7/',
  authors: ['Penulis Satu'],
  tags: ['sejarah'],
  added: '2026-12-02 18:32:57.744993+00:00',
  modified: '2026-12-02 18:40:00.000000+00:00',
  summary: 'ringkasan',
  ...over,
});

describe('atomDate', () => {
  test('keeps an explicit offset and treats a bare Calibre timestamp as UTC', () => {
    expect(atomDate('2026-12-02 18:32:57.744993+00:00')).toBe('2026-12-02T18:32:57.744Z');
    expect(atomDate('2023-10-27 02:39:50.134437')).toBe('2023-10-27T02:39:50.134Z');
    expect(atomDate('2026-12-02 18:32:57+07:00')).toBe('2026-12-02T11:32:57.000Z');
  });
  test('empty and garbage give null, never an Invalid Date', () => {
    expect(atomDate(null)).toBeNull();
    expect(atomDate('')).toBeNull();
    expect(atomDate('not a date')).toBeNull();
    expect(atomDate('2026-13-45 99:99')).toBeNull();
  });
});

describe('xmlText', () => {
  test('escapes markup and quotes', () => {
    expect(xmlText(`<a href="x">Tom & 'Jerry'</a>`)).toBe('&lt;a href=&quot;x&quot;&gt;Tom &amp; \'Jerry\'&lt;/a&gt;');
  });
  test('drops characters XML 1.0 forbids (41 library titles carry some) and lone surrogates', () => {
    expect(xmlText('a\u0000b\u0008c\u000Bd\u001Fe\uFFFEf')).toBe('abcdef');
    expect(xmlText('ok\uD800end')).toBe('ok\uFFFDend');
    expect(xmlText('tab\tnewline\nstay')).toBe('tab\tnewline\nstay');
  });
});

describe('plainText', () => {
  test('drops tags without gluing words and decodes entities', () => {
    expect(plainText('<p>Satu</p><p>dua &amp; tiga&nbsp;&#169; &#x41;</p>')).toBe('Satu dua & tiga © A');
  });
  test('an angle bracket inside text and an unclosed tag cannot leak markup', () => {
    expect(plainText('a <b onclick="x">bold</b> <script>alert(1)</script> c')).not.toContain('<');
    expect(plainText('before <unclosed attr="x')).toBe('before');
  });
  test('a bad numeric entity is left as text, not thrown', () => {
    expect(plainText('x &#99999999999; y')).toBe('x &#99999999999; y');
  });
  test('cuts at a word boundary with an ellipsis and never exceeds the limit', () => {
    const long = 'kata '.repeat(200);
    const cut = plainText(long, 50);
    expect(cut.endsWith('…')).toBe(true);
    expect(cut.length).toBeLessThanOrEqual(51);
    // Cut between words: every kept word is whole.
    expect(cut.slice(0, -1).split(' ').every((word) => word === 'kata')).toBe(true);
  });
});

describe('renderAtom', () => {
  test('is a well-formed feed with the required Atom elements', () => {
    const xml = renderAtom([entry()], options);
    expect(xml.startsWith('<?xml version="1.0" encoding="UTF-8"?>')).toBe(true);
    expect(xml).toContain('<id>https://pustaka.example/feed.atom</id>');
    expect(xml).toContain('<link rel="self" type="application/atom+xml" href="https://pustaka.example/feed.atom"/>');
    expect(xml).toContain('<id>tag:pustaka.example,2026:book:7</id>');
    expect(xml).toContain('<published>2026-12-02T18:32:57.744Z</published>');
    expect(xml).toContain('<updated>2026-12-02T18:40:00.000Z</updated>');
    expect(xml.match(/<entry>/g)?.length).toBe(1);
  });
  test('feed updated is the newest entry date, so an unchanged catalogue gives identical bytes', () => {
    const older = entry({ id: 1, added: '2026-01-01 00:00:00+00:00', modified: '2026-01-01 00:00:00+00:00' });
    const a = renderAtom([older, entry()], options, new Date('2030-01-01'));
    const b = renderAtom([older, entry()], options, new Date('2031-06-01'));
    expect(a).toBe(b);
    expect(a).toContain('<updated>2026-12-02T18:40:00.000Z</updated>\n  <link rel="self"');
  });
  test('an entry with a hostile title, author, tag and summary is escaped everywhere', () => {
    const xml = renderAtom(
      [entry({ title: '</title><evil/>', authors: ['"><x/>'], tags: ['a"b<'], summary: ']]></summary><evil/>' })],
      options,
    );
    expect(xml).not.toContain('<evil/>');
    expect(xml).not.toContain('<x/>');
    expect(xml).toContain('&lt;/title&gt;&lt;evil/&gt;');
    expect(xml).toContain('term="a&quot;b&lt;"');
  });
  test('a book with no usable date still gets published-less, valid dates', () => {
    const xml = renderAtom([entry({ added: null, modified: null })], options, new Date('2026-12-03T00:00:00Z'));
    expect(xml).not.toContain('<published>');
    expect(xml).toContain('<updated>2026-12-03T00:00:00.000Z</updated>');
  });
  test('an empty feed is still valid and an empty title falls back to the id', () => {
    expect(renderAtom([], options, new Date('2026-12-03T00:00:00Z'))).toContain('<updated>2026-12-03T00:00:00.000Z</updated>');
    expect(renderAtom([entry({ title: '   ' })], options)).toContain('<title>7</title>');
  });
  test('the limit is a public constant the route applies', () => {
    expect(FEED_LIMIT).toBe(50);
  });
});

describe('RSS 2.0', () => {
  test('uses RFC 822 dates, stable guids and escaped descriptions', () => {
    const xml = renderRss(
      [entry({ title: 'Tom & <Jerry>', summary: 'Ringkas & aman' })],
      {
        site: 'https://pustaka.example',
        selfPath: '/rss.xml',
        title: 'Buku terbaru',
        description: 'Deskripsi',
        language: 'id-ID',
      },
      new Date('2026-12-03T00:00:00Z'),
    );
    expect(xml).toContain('<rss version="2.0" xmlns:atom="http://www.w3.org/2005/Atom"');
    expect(xml).toContain('<lastBuildDate>Wed, 02 Dec 2026 18:40:00 GMT</lastBuildDate>');
    expect(xml).toContain('<pubDate>Wed, 02 Dec 2026 18:32:57 GMT</pubDate>');
    expect(xml).toContain('<dc:creator>Penulis Satu</dc:creator>');
    expect(xml).toContain('<description>Ringkas &amp; aman</description>');
    expect(xml).toContain('href="https://pustaka.example/rss.xml" rel="self" type="application/rss+xml"');
    expect(xml).not.toContain('<b>');
  });

  test('falls back to the supplied clock when an item has no date', () => {
    expect(rssDate(null, new Date('2026-12-03T00:00:00Z'))).toBe('Thu, 03 Dec 2026 00:00:00 GMT');
    const xml = renderRss(
      [entry({ added: null, modified: null })],
      { site: 'https://pustaka.example', selfPath: '/rss.xml', title: 't', description: 'd', language: 'id-ID' },
      new Date('2026-12-03T00:00:00Z'),
    );
    expect(xml).toContain('<pubDate>Thu, 03 Dec 2026 00:00:00 GMT</pubDate>');
  });
});
