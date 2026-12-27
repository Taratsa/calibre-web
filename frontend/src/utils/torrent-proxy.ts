const BACKEND_URL = process.env.BACKEND_URL || "http://calibre-web-automated:8084";

export async function proxySnapshot(kind: "full" | "ocr"): Promise<Response> {
  try {
    const upstream = await fetch(new URL(`/api/torrent/${kind}.torrent`, BACKEND_URL), {
      signal: AbortSignal.timeout(8000),
    });
    if (!upstream.ok) {
      const message = kind === "full" ? "Belum ada torrent lengkap." : "Belum ada torrent metadata dan OCR.";
      return new Response(message, { status: upstream.status === 404 ? 404 : 502 });
    }
    const headers = new Headers({
      "Content-Type": "application/x-bittorrent",
      "Cache-Control": "public, max-age=60, s-maxage=60",
      "X-Content-Type-Options": "nosniff",
    });
    const disposition = upstream.headers.get("Content-Disposition");
    if (disposition) headers.set("Content-Disposition", disposition);
    return new Response(upstream.body, { headers });
  } catch {
    return new Response("Layanan torrent tidak tersedia.", {
      status: 503,
      headers: { "Cache-Control": "no-store" },
    });
  }
}
