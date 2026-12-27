/** Bounded process-local cache for rendered gallery sitemap XML.
 *
 * Full pages contain the oldest photos and never change when later scans append photos; partial pages grow with the
 * scan, so they expire quickly (matching the backend's 60 s response cache). The default keeps up to 64 pages, enough
 * for hundreds of thousands of photos, and is cleared when the Astro process restarts.
 */
export interface SitemapPageEntry {
  xml: string;
  complete: boolean;
  storedAt: number;
}

export class SitemapPageCache {
  private readonly pages = new Map<number, SitemapPageEntry>();

  constructor(
    private readonly maxEntries = 64,
    private readonly completeTtlMs = 3_600_000,
    private readonly partialTtlMs = 60_000,
  ) {}

  get(page: number, now = Date.now()): SitemapPageEntry | undefined {
    const entry = this.pages.get(page);
    if (!entry) return undefined;
    const ttl = entry.complete ? this.completeTtlMs : this.partialTtlMs;
    if (now - entry.storedAt >= ttl) {
      this.pages.delete(page);
      return undefined;
    }
    return entry;
  }

  set(page: number, xml: string, complete: boolean, now = Date.now()): void {
    if (!this.pages.has(page) && this.pages.size >= this.maxEntries) {
      let oldestPage: number | undefined;
      let oldestAt = Infinity;
      for (const [key, entry] of this.pages) {
        if (entry.storedAt < oldestAt) {
          oldestAt = entry.storedAt;
          oldestPage = key;
        }
      }
      if (oldestPage !== undefined) this.pages.delete(oldestPage);
    }
    this.pages.set(page, { xml, complete, storedAt: now });
  }

  clear(): void {
    this.pages.clear();
  }
}
