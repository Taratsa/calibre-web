import type { FilmVideo } from '../data/videos';
import { videoDescription, videoMetaDescription, videoUploadDate } from './video-seo';
import { renderVideoSitemap } from './video-sitemap';

const video = (over: Partial<FilmVideo> = {}): FilmVideo => ({
  type: 'youtube',
  id: 'abc_DEF-123',
  title: 'Judul',
  date: '2024-03-13T06:25:55',
  sourceUrl: 'https://example.org/post',
  postId: 1,
  context: '',
  embedUrl: 'https://www.youtube.com/embed/abc_DEF-123',
  watchUrl: 'https://www.youtube.com/watch?v=abc_DEF-123',
  year: '2024',
  thumbnail: 'https://i.ytimg.com/vi/abc_DEF-123/hqdefault.jpg',
  sourceLabel: 'YouTube',
  sourceDomain: 'example.org',
  channel: 'Kanal Satu',
  channelUrl: 'https://www.youtube.com/@satu',
  providerTitle: 'Diskusi <Sejarah> & Arsip',
  providerDescription: '',
  ...over,
});

describe('videoDescription', () => {
  test('uses the generated summary only when the source has no description', () => {
    expect(videoDescription(video({ summary: 'Ringkasan isi.' }))).toBe('Ringkasan isi.');
    expect(videoDescription(video({ summary: 'Ringkasan isi.', providerDescription: 'Asli.' }))).toBe('Asli.');
  });
  test('uses the source description when there is one', () => {
    expect(videoDescription(video({ providerDescription: 'Ringkasan asli.' }))).toBe('Ringkasan asli.');
  });
  test('falls back to a sentence about the video, never the old placeholder', () => {
    const text = videoDescription(video());
    expect(text).toBe('Diskusi <Sejarah> & Arsip. Video YouTube dari Kanal Satu.');
    expect(text).not.toContain('belum tersedia');
  });
  test('leaves the channel out when the crawl found none', () => {
    expect(videoDescription(video({ channel: 'Kanal tidak tersedia' }))).toBe('Diskusi <Sejarah> & Arsip. Video YouTube.');
  });
  test('a title that already ends in punctuation is not doubled', () => {
    expect(videoDescription(video({ providerTitle: 'Kapan Ada Pengadilan?' }))).toBe('Kapan Ada Pengadilan. Video YouTube dari Kanal Satu.');
  });
  test('the meta description is cut at the limit with an ellipsis', () => {
    const cut = videoMetaDescription(video({ providerDescription: 'kata '.repeat(100) }), 50);
    expect(cut.length).toBeLessThanOrEqual(50);
    expect(cut.endsWith('…')).toBe(true);
  });
});

describe('videoUploadDate', () => {
  test('returns an ISO 8601 timestamp', () => {
    expect(videoUploadDate(video({ date: '2024-03-13' }))).toBe('2024-03-13T00:00:00.000Z');
  });
  test('a year-only date (a film release year) becomes January 1', () => {
    expect(videoUploadDate(video({ date: '1955' }))).toBe('1955-01-01T00:00:00.000Z');
  });
  test('omits a malformed date instead of throwing', () => {
    expect(videoUploadDate(video({ date: 'not a date' }))).toBeUndefined();
    expect(videoUploadDate(video({ date: '' }))).toBeUndefined();
  });
});

describe('renderVideoSitemap', () => {
  test('lists the watch page with thumbnail, title, description and player', () => {
    const xml = renderVideoSitemap([video()]);
    expect(xml).toContain('xmlns:video="http://www.google.com/schemas/sitemap-video/1.1"');
    expect(xml).toContain('<loc>https://pustaka.taratsa.id/video/abc_DEF-123/</loc>');
    expect(xml).toContain('<video:thumbnail_loc>https://i.ytimg.com/vi/abc_DEF-123/hqdefault.jpg</video:thumbnail_loc>');
    expect(xml).toContain('<video:player_loc>https://www.youtube.com/embed/abc_DEF-123</video:player_loc>');
    expect(xml).toContain('<video:publication_date>2024-03-13T06:25:55.000Z</video:publication_date>');
  });
  test('escapes markup in titles and descriptions', () => {
    const xml = renderVideoSitemap([video()]);
    expect(xml).toContain('<video:title>Diskusi &lt;Sejarah&gt; &amp; Arsip</video:title>');
    expect(xml).not.toContain('<Sejarah>');
  });
  test('several videos give adjacent <url> entries with nothing between them', () => {
    const xml = renderVideoSitemap([video({ id: 'one' }), video({ id: 'two' })]);
    expect(xml).toContain('</url><url>');
    expect(xml).not.toContain('</url>,');
    expect(xml.match(/<url>/g)?.length).toBe(2);
  });
  test('a video the owner does not let sites embed is left out of the video sitemap', () => {
    const xml = renderVideoSitemap([video({ embeddable: false }), video({ id: 'second' })]);
    expect(xml).not.toContain('/video/abc_DEF-123/</loc>');
    expect(xml).toContain('/video/second/</loc>');
    expect(xml).not.toContain('allow_embed');
  });
  test('an embeddable video has a player_loc without the deprecated allow_embed attribute', () => {
    const xml = renderVideoSitemap([video()]);
    expect(xml).toContain('<video:player_loc>https://www.youtube.com/embed/abc_DEF-123</video:player_loc>');
    expect(xml).not.toContain('allow_embed');
  });
  test('a video without a thumbnail is left out: Google needs one', () => {
    const xml = renderVideoSitemap([video({ thumbnail: null }), video({ id: 'second' })]);
    expect(xml).not.toContain('abc_DEF-123/</loc>');
    expect(xml).toContain('/video/second/</loc>');
  });
  test('a video id is URL-encoded in the page address', () => {
    expect(renderVideoSitemap([video({ id: 'a b' })])).toContain('/video/a%20b/</loc>');
  });
});
