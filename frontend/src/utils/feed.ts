// Atom 1.0 feed of the newest books. Pure on purpose: the route (`pages/feed.atom.ts`) reads the catalogue and the
// per-book descriptions; this module only turns entries into XML, so it can be tested without an Astro build.

/** How many of the newest books the feed lists. */
export const FEED_LIMIT = 50;
/** A description longer than this is cut at a word boundary. */
export const SUMMARY_LIMIT = 400;

export interface FeedEntry {
  id: number;
  title: string;
  /** Absolute URL of the book page. */
  url: string;
  authors: string[];
  tags: string[];
  /** Calibre's `timestamp`: when the book was added. */
  added: string | null;
  /** Calibre's `last_modified`. */
  modified: string | null;
  /** Plain text, already shortened (see `plainText`). */
  summary: string;
}

export interface FeedOptions {
  /** `https://host`, no trailing slash. */
  site: string;
  /** Path of the feed itself, e.g. `/feed.atom`. */
  selfPath: string;
  title: string;
  subtitle: string;
  lang: string;
  /** The feed owner: Atom requires an author on the feed or on every entry. */
  owner: string;
}

/** Characters XML 1.0 forbids (most C0 controls, U+FFFE and U+FFFF). 41 titles and author names in the library have some. */
const XML_ILLEGAL = /[\u0000-\u0008\u000B\u000C\u000E-\u001F\uFFFE\uFFFF]/g;

/** Text for an XML text node or attribute: illegal characters and lone surrogates removed, then escaped. */
export function xmlText(value: string): string {
  return value
    .toWellFormed()
    .replace(XML_ILLEGAL, '')
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;');
}

/**
 * Calibre dates (`2026-12-02 18:32:57.744993+00:00`, or `2023-10-27 02:39:50.134437` with no zone, which Calibre
 * stores in UTC) as RFC 3339 UTC. `null` when the value is empty or not a date.
 */
export function atomDate(value: string | null | undefined): string | null {
  if (!value) return null;
  let text = value.trim().replace(' ', 'T');
  if (!/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}/.test(text)) return null;
  if (!/(Z|[+-]\d{2}:\d{2})$/.test(text)) text += 'Z';
  const at = Date.parse(text);
  return Number.isNaN(at) ? null : new Date(at).toISOString();
}

const NAMED_ENTITIES: Record<string, string> = {
  amp: '&',
  lt: '<',
  gt: '>',
  quot: '"',
  apos: "'",
  nbsp: ' ',
};

function decodeEntity(entity: string): string | null {
  const body = entity.slice(1, -1);
  if (body in NAMED_ENTITIES) return NAMED_ENTITIES[body];
  const numeric = /^#(?:x([0-9a-f]+)|(\d+))$/i.exec(body);
  if (!numeric) return null;
  const code = numeric[1] ? parseInt(numeric[1], 16) : parseInt(numeric[2], 10);
  try {
    return String.fromCodePoint(code);
  } catch {
    return null;
  }
}

/**
 * Feed-specific flattening keeps its existing behavior for malformed/unclosed markup; descriptions use the shared
 * block-preserving converter elsewhere.
 */
export function plainText(html: string, limit = SUMMARY_LIMIT): string {
  let out = '';
  let index = 0;
  while (index < html.length) {
    const char = html[index];
    if (char === '<') {
      const close = html.indexOf('>', index);
      if (close === -1) break;
      out += ' ';
      index = close + 1;
    } else if (char === '&') {
      const semicolon = html.indexOf(';', index);
      const decoded = semicolon !== -1 && semicolon - index <= 10 ? decodeEntity(html.slice(index, semicolon + 1)) : null;
      if (decoded === null) {
        out += char;
        index += 1;
      } else {
        out += decoded;
        index = semicolon + 1;
      }
    } else {
      out += char;
      index += 1;
    }
  }
  const text = out.replace(/\s+/g, ' ').trim();
  if (text.length <= limit) return text;
  const cut = text.slice(0, limit);
  const space = cut.lastIndexOf(' ');
  return `${(space > limit / 2 ? cut.slice(0, space) : cut).replace(/[\s.,;:!?-]+$/, '')}…`;
}
/** RSS 2.0's `pubDate` and `lastBuildDate` use RFC 822 / RFC 1123 dates rather than Atom's ISO form. */
export function rssDate(value: string | null | undefined, fallback = new Date()): string {
  const parsed = atomDate(value);
  return new Date(parsed ?? fallback.toISOString()).toUTCString();
}

 /** Render the feed. `now` is only used when no entry has a usable date. */
export function renderAtom(entries: FeedEntry[], options: FeedOptions, now: Date = new Date()): string {
  const { site } = options;
  const dated = entries.map((entry) => {
    const added = atomDate(entry.added);
    return { entry, added, updated: atomDate(entry.modified) ?? added };
  });
  // The feed's `updated` is the newest entry date (or `now` for an empty feed), so an unchanged feed is byte-stable.
  const newest = dated.reduce<string | null>(
    (best, { updated }) => (updated && (!best || updated > best) ? updated : best),
    null,
  );
  const lines: string[] = [
    '<?xml version="1.0" encoding="UTF-8"?>',
    `<feed xmlns="http://www.w3.org/2005/Atom" xml:lang="${xmlText(options.lang)}">`,
    `  <id>${xmlText(site + options.selfPath)}</id>`,
    `  <title>${xmlText(options.title)}</title>`,
    `  <subtitle>${xmlText(options.subtitle)}</subtitle>`,
    `  <updated>${newest ?? now.toISOString()}</updated>`,
    `  <link rel="self" type="application/atom+xml" href="${xmlText(site + options.selfPath)}"/>`,
    `  <link rel="alternate" type="text/html" href="${xmlText(site + '/')}"/>`,
    `  <author><name>${xmlText(options.owner)}</name></author>`,
  ];
  for (const { entry, added, updated } of dated) {
    lines.push('  <entry>');
    lines.push(`    <id>tag:${xmlText(new URL(site).hostname)},2026:book:${entry.id}</id>`);
    lines.push(`    <title>${xmlText(entry.title.trim() || String(entry.id))}</title>`);
    lines.push(`    <link rel="alternate" type="text/html" href="${xmlText(entry.url)}"/>`);
    if (added) lines.push(`    <published>${added}</published>`);
    lines.push(`    <updated>${updated ?? now.toISOString()}</updated>`);
    for (const name of entry.authors) {
      if (name.trim()) lines.push(`    <author><name>${xmlText(name.trim())}</name></author>`);
    }
    for (const tag of entry.tags.slice(0, 5)) {
      if (tag.trim()) lines.push(`    <category term="${xmlText(tag.trim())}"/>`);
    }
    if (entry.summary) lines.push(`    <summary type="text">${xmlText(entry.summary)}</summary>`);
    lines.push('  </entry>');
  }
  lines.push('</feed>');
  return `${lines.join('\n')}\n`;
}

/** RSS 2.0 channel metadata. Kept separate from `FeedOptions` because RSS has no Atom author/subtitle contract. */
export interface RssOptions {
  /** `https://host`, no trailing slash. */
  site: string;
  /** Path of the feed itself, e.g. `/rss.xml`. */
  selfPath: string;
  title: string;
  description: string;
  language: string;
  ownerEmail?: string;
}

/** Render the same newest-book entries as RSS 2.0 for older feed readers. */
export function renderRss(entries: FeedEntry[], options: RssOptions, now: Date = new Date()): string {
  const dated = entries.map((entry) => ({
    entry,
    added: atomDate(entry.added),
    updated: atomDate(entry.modified) ?? atomDate(entry.added),
  }));
  const newest = dated.reduce<string | null>(
    (best, { updated }) => (updated && (!best || updated > best) ? updated : best),
    null,
  );
  const self = options.site + options.selfPath;
  const lines: string[] = [
    '<?xml version="1.0" encoding="UTF-8"?>',
    '<rss version="2.0" xmlns:atom="http://www.w3.org/2005/Atom" xmlns:dc="http://purl.org/dc/elements/1.1/">',
    '  <channel>',
    `    <title>${xmlText(options.title)}</title>`,
    `    <link>${xmlText(options.site + '/')}</link>`,
    `    <description>${xmlText(options.description)}</description>`,
    `    <language>${xmlText(options.language)}</language>`,
    `    <lastBuildDate>${rssDate(newest, now)}</lastBuildDate>`,
    `    <atom:link href="${xmlText(self)}" rel="self" type="application/rss+xml"/>`,
  ];
  if (options.ownerEmail) lines.push(`    <managingEditor>${xmlText(options.ownerEmail)}</managingEditor>`);
  for (const { entry, added, updated } of dated) {
    lines.push('    <item>');
    lines.push(`      <title>${xmlText(entry.title.trim() || String(entry.id))}</title>`);
    lines.push(`      <link>${xmlText(entry.url)}</link>`);
    lines.push(`      <guid isPermaLink="false">tag:${xmlText(new URL(options.site).hostname)},2026:book:${entry.id}</guid>`);
    lines.push(`      <pubDate>${rssDate(added ?? updated, now)}</pubDate>`);
    if (entry.authors.length) lines.push(`      <dc:creator>${xmlText(entry.authors[0])}</dc:creator>`);
    if (entry.tags.length) lines.push(`      <category>${xmlText(entry.tags[0])}</category>`);
    if (entry.summary) lines.push(`      <description>${xmlText(entry.summary)}</description>`);
    lines.push('    </item>');
  }
  lines.push('  </channel>', '</rss>');
  return `${lines.join('\n')}\n`;
}
