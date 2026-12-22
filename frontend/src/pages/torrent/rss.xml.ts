import type { APIRoute } from "astro";
import { parseTorrent, type TorrentBatch } from "~/utils/torrent";
import { renderTorrentRss } from "~/utils/torrent-feed";

const SITE = "https://pustaka.taratsa.id";

export const prerender = false;

export const GET: APIRoute = async ({ url }) => {
  try {
    const response = await fetch(new URL("/api/torrent", process.env.BACKEND_URL || url.origin), {
      signal: AbortSignal.timeout(4000),
    });
    // No torrent built yet (404) is a valid, empty channel; any other failure must not be cached as an empty feed.
    let batches: TorrentBatch[] = [];
    if (response.status === 200) {
      const torrent = parseTorrent(await response.json());
      if (!torrent) throw new Error("unexpected reply");
      // An older backend sends no `batches`: its one torrent is the only batch.
      batches = torrent.batches.length ? torrent.batches : [torrent];
    } else if (response.status !== 404) throw new Error(`backend ${response.status}`);
    return new Response(renderTorrentRss(batches, { site: SITE, selfPath: "/torrent/rss.xml" }), {
      headers: {
        "Content-Type": "application/rss+xml; charset=utf-8",
        "Cache-Control": "public, max-age=300, s-maxage=300",
      },
    });
  } catch {
    return new Response("Layanan torrent tidak tersedia.", {
      status: 503,
      headers: { "Cache-Control": "no-store" },
    });
  }
};
