import { renderTorrentRss } from "./torrent-feed";
import type { TorrentBatch } from "./torrent";

const batch = (name: string, hash: string, created: string, over: Partial<TorrentBatch> = {}): TorrentBatch => ({
  name,
  created,
  infohash: hash,
  magnet: `magnet:?xt=urn:btih:${hash}`,
  bytes: 2_500_000_000,
  files: 1234,
  seederStatus: null,
  seederPeers: null,
  ...over,
});
const options = { site: "https://pustaka.example", selfPath: "/torrent/rss.xml" };
const A = "a".repeat(40);
const B = "b".repeat(40);
const C = "c".repeat(40);

/** A small well-formedness check: balanced tags, no raw `&` or `<` in text, no illegal characters. */
function assertWellFormed(xml: string) {
  expect(xml).not.toMatch(/[\u0000-\u0008\u000B\u000C\u000E-\u001F\uFFFE\uFFFF]/);
  expect(xml).not.toMatch(/&(?!(amp|lt|gt|quot|apos|#\d+);)/);
  const body = xml.replace(/^<\?xml[^>]*\?>\s*/, "");
  const stack: string[] = [];
  for (const m of body.matchAll(/<(\/?)([A-Za-z][\w:.-]*)((?:\s+[\w:.-]+="[^"<]*")*)\s*(\/?)>/g)) {
    if (m[4]) continue;
    if (m[1]) expect(stack.pop()).toBe(m[2]);
    else stack.push(m[2]);
  }
  expect(stack).toEqual([]);
  // Every `<` starts a tag matched above.
  expect((body.match(/</g) ?? []).length).toBe((body.match(/<\/?[A-Za-z][^>]*>/g) ?? []).length);
}

describe("renderTorrentRss", () => {
  const batches = [
    batch("pustaka-20261218", A, "2026-12-18T08:17:13Z"),
    batch("pustaka-20261220", C, "2026-12-20T10:00:00Z"),
    batch("pustaka-20261218-2", B, "2026-12-18T20:00:00Z"),
  ];

  test("is well formed and lists the newest batch first", () => {
    const xml = renderTorrentRss(batches, options);
    assertWellFormed(xml);
    const order = [...xml.matchAll(/<guid isPermaLink="false">([0-9a-f]{40})<\/guid>/g)].map((m) => m[1]);
    expect(order).toEqual([C, B, A]);
  });

  test("each item links the page and carries the .torrent as enclosure", () => {
    const xml = renderTorrentRss(batches, options);
    expect(xml).toContain("<link>https://pustaka.example/torrent/</link>");
    expect(xml).toContain(
      '<enclosure url="https://pustaka.example/torrent/pustaka-20261220.torrent" length="2500000000" type="application/x-bittorrent"/>',
    );
    expect(xml).toContain("<pubDate>Sun, 20 Dec 2026 10:00:00 GMT</pubDate>");
    expect(xml).toContain("<title>pustaka-20261220 (20 Desember 2026)</title>");
    expect(xml).toContain('<atom:link href="https://pustaka.example/torrent/rss.xml" rel="self"');
  });

  test("an empty list is still a valid channel", () => {
    const xml = renderTorrentRss([], options);
    assertWellFormed(xml);
    expect(xml).not.toContain("<item>");
    expect(xml).toContain("</channel>");
  });

  test("illegal XML characters and markup in values cannot break the document", () => {
    const xml = renderTorrentRss(
      [batch("pustaka-20261218", A, "2026-12-18T08:17:13Z", { infohash: `${A}\u0001&<x>` })],
      { site: "https://pustaka.example/?a=1&b=2", selfPath: "/torrent/rss.xml" },
    );
    assertWellFormed(xml);
    expect(xml).toContain("&amp;");
    expect(xml).not.toContain("\u0001");
  });
});
