import { rssDate, xmlText } from './feed';
import { formatBytes, formatDate, type TorrentBatch } from './torrent';

export interface TorrentFeedOptions {
  /** `https://host`, no trailing slash. */
  site: string;
  /** Path of the feed itself, e.g. `/torrent/rss.xml`. */
  selfPath: string;
}

/** RSS 2.0 of the torrent batches, newest first, for clients (qBittorrent, Transmission) that auto-download from a feed. */
export function renderTorrentRss(batches: TorrentBatch[], options: TorrentFeedOptions): string {
  const sorted = [...batches].sort(
    (a, b) => Date.parse(b.created) - Date.parse(a.created) || (a.name < b.name ? 1 : a.name > b.name ? -1 : 0),
  );
  const page = `${options.site}/torrent/`;
  const lines: string[] = [
    '<?xml version="1.0" encoding="UTF-8"?>',
    '<rss version="2.0" xmlns:atom="http://www.w3.org/2005/Atom">',
    '  <channel>',
    '    <title>Pustaka Taratsa: batch torrent</title>',
    `    <link>${xmlText(page)}</link>`,
    '    <description>Setiap batch torrent koleksi Pustaka Taratsa, yang terbaru di atas.</description>',
    '    <language>id-ID</language>',
  ];
  if (sorted.length) lines.push(`    <lastBuildDate>${rssDate(sorted[0].created)}</lastBuildDate>`);
  lines.push(`    <atom:link href="${xmlText(options.site + options.selfPath)}" rel="self" type="application/rss+xml"/>`);
  for (const batch of sorted) {
    lines.push('    <item>');
    lines.push(`      <title>${xmlText(`${batch.name} (${formatDate(batch.created)})`)}</title>`);
    lines.push(`      <link>${xmlText(page)}</link>`);
    lines.push(`      <guid isPermaLink="false">${xmlText(batch.infohash)}</guid>`);
    lines.push(`      <pubDate>${rssDate(batch.created)}</pubDate>`);
    lines.push(
      `      <description>${xmlText(`${batch.files.toLocaleString('id-ID')} berkas, ${formatBytes(batch.bytes)}.`)}</description>`,
    );
    // RSS wants the enclosure length of the .torrent file itself. The backend does not report that size, and `0`
    // upsets some readers, so the batch's content size stands in for it; clients download the enclosure by URL.
    lines.push(
      `      <enclosure url="${xmlText(`${options.site}/torrent/${batch.name}.torrent`)}" length="${Math.round(batch.bytes)}" type="application/x-bittorrent"/>`,
    );
    lines.push('    </item>');
  }
  lines.push('  </channel>', '</rss>');
  return `${lines.join('\n')}\n`;
}
