/**
 * The seed writes `cover_url` as `/cover_thumb/<id>?v=<version>`, where the version is `last_modified` in seconds, or the
 * cover file's mtime when the file was rewritten in place long after the row (see `coverVersion` in scripts/seed.ts).
 * Pages keep that query on the image URL so the browser and the CDN fetch a rewritten cover instead of their old copy.
 */
interface CoverVersionSource {
  cover_url: string;
  last_modified: string | null;
  timestamp: string | null;
}

/** The `v` of `cover_url`, or null when it carries none. */
export function coverVersion(book: Pick<CoverVersionSource, 'cover_url'>): string | null {
  return /[?&]v=(\d+)/.exec(book.cover_url)?.[1] ?? null;
}

/**
 * The `?v=` of a book's OG card. It stays the book's `last_modified` text, so the URL of an untouched book does not
 * change, and gains `&c=<cover version>` only when the cover was rewritten after the row (the two versions differ).
 */
export function ogImageVersion(book: CoverVersionSource): string {
  const modified = book.last_modified || book.timestamp;
  const base = encodeURIComponent(modified || 'current');
  const cover = coverVersion(book);
  const modifiedSeconds = modified ? Math.floor(new Date(modified).getTime() / 1000) : NaN;
  if (cover === null || String(modifiedSeconds) === cover) return base;
  return `${base}&c=${cover}`;
}
