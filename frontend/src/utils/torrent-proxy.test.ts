import { afterEach, describe, expect, test } from "bun:test";

import { proxySnapshot, type SnapshotKind } from "./torrent-proxy";

const originalFetch = globalThis.fetch;

function stubFetch(make: () => Response | Promise<Response>) {
  const urls: string[] = [];
  globalThis.fetch = (async (input: string | URL | Request) => {
    urls.push(String(input));
    return make();
  }) as unknown as typeof fetch;
  return urls;
}

afterEach(() => {
  globalThis.fetch = originalFetch;
});

describe("proxySnapshot", () => {
  test("each kind is fetched from its own backend route and streamed with torrent headers", async () => {
    for (const kind of ["full", "metadata", "ocr"] as SnapshotKind[]) {
      const urls = stubFetch(
        () =>
          new Response("d4:infod4:name1:x", {
            status: 200,
            headers: { "Content-Disposition": `attachment; filename="${kind}.torrent"` },
          }),
      );
      const response = await proxySnapshot(kind);
      expect(urls.map((url) => new URL(url).pathname)).toEqual([`/api/torrent/${kind}.torrent`]);
      expect(response.status).toBe(200);
      expect(response.headers.get("Content-Type")).toBe("application/x-bittorrent");
      expect(response.headers.get("Cache-Control")).toBe("public, max-age=60, s-maxage=60");
      expect(response.headers.get("X-Content-Type-Options")).toBe("nosniff");
      expect(response.headers.get("Content-Disposition")).toBe(
        `attachment; filename="${kind}.torrent"`,
      );
      expect(await response.text()).toBe("d4:infod4:name1:x");
    }
  });

  test("each kind has its own Indonesian not-found message", async () => {
    const messages: Record<SnapshotKind, string> = {
      full: "Belum ada torrent lengkap.",
      metadata: "Belum ada torrent metadata.",
      ocr: "Belum ada torrent teks OCR.",
    };
    for (const kind of ["full", "metadata", "ocr"] as SnapshotKind[]) {
      stubFetch(() => new Response("not found", { status: 404 }));
      const response = await proxySnapshot(kind);
      expect(response.status).toBe(404);
      expect(await response.text()).toBe(messages[kind]);
    }
  });

  test("upstream errors become 502 and an unreachable backend becomes an uncached 503", async () => {
    stubFetch(() => new Response("boom", { status: 500 }));
    expect((await proxySnapshot("metadata")).status).toBe(502);

    stubFetch(() => {
      throw new Error("backend down");
    });
    const down = await proxySnapshot("ocr");
    expect(down.status).toBe(503);
    expect(down.headers.get("Cache-Control")).toBe("no-store");
  });
});
