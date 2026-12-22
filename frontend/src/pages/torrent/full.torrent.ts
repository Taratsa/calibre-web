import type { APIRoute } from "astro";

// The metainfo of the newest torrent of the whole collection, proxied from the Rust backend so the public URL stays
// on this host. This static route wins over `[name].torrent.ts`.
const BACKEND_URL = process.env.BACKEND_URL || "http://calibre-web-automated:8084";

export const prerender = false;

export const GET: APIRoute = async () => {
  try {
    const upstream = await fetch(new URL("/api/torrent/full.torrent", BACKEND_URL), {
      signal: AbortSignal.timeout(8000),
    });
    if (!upstream.ok)
      return new Response("Belum ada torrent lengkap.", { status: upstream.status === 404 ? 404 : 502 });
    const headers = new Headers({
      "Content-Type": "application/x-bittorrent",
      "Cache-Control": "public, max-age=60, s-maxage=60",
      "X-Content-Type-Options": "nosniff",
    });
    const disposition = upstream.headers.get("Content-Disposition");
    if (disposition) headers.set("Content-Disposition", disposition);
    return new Response(await upstream.arrayBuffer(), { headers });
  } catch {
    return new Response("Layanan torrent tidak tersedia.", {
      status: 503,
      headers: { "Cache-Control": "no-store" },
    });
  }
};
