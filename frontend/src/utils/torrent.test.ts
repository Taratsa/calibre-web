import { formatBytes, formatDate, parseTorrent, torrentHealth, type TorrentInfo } from "./torrent";

const HASH = "580689645ab4eacba3de0a9f01dd7fe27130adf7";
const good = {
  name: "pustaka-20261218",
  created: "2026-12-18T08:17:13Z",
  infohash: HASH,
  magnet: `magnet:?xt=urn:btih:${HASH}&dn=pustaka-20261218&tr=udp%3A%2F%2Fexample.org%3A6969%2Fannounce`,
  bytes: 303_800_000_000,
  files: 33381,
  piece_length: 16_777_216,
  pieces: 18106,
  seeder_status: "seeding",
  seeder_peers: 2,
};

describe("parseTorrent", () => {
  test("accepts the backend reply and renames the snake_case fields", () => {
    const t = parseTorrent(good);
    expect(t?.infohash).toBe(HASH);
    expect(t?.pieceLength).toBe(16_777_216);
    expect(t?.seederPeers).toBe(2);
  });

  test("a seeder that is unknown stays null instead of showing zero peers", () => {
    const t = parseTorrent({ ...good, seeder_status: null, seeder_peers: null });
    expect(t?.seederStatus).toBeNull();
    expect(t?.seederPeers).toBeNull();
  });

  test("refuses anything that would become a bad link or a wrong hash", () => {
    expect(parseTorrent(null)).toBeNull();
    expect(parseTorrent({ ...good, magnet: "javascript:alert(1)" })).toBeNull();
    expect(
      parseTorrent({ ...good, magnet: `https://example.org/?xt=urn:btih:${HASH}` }),
    ).toBeNull();
    expect(parseTorrent({ ...good, infohash: "ABC" })).toBeNull();
    expect(parseTorrent({ ...good, infohash: HASH.replace("5", "6") })).toBeNull();
    expect(parseTorrent({ ...good, bytes: -1 })).toBeNull();
    expect(parseTorrent({ ...good, created: "yesterday" })).toBeNull();
  });
});

const batch = (name: string, hash: string, created: string) => ({
  name,
  created,
  infohash: hash,
  magnet: `magnet:?xt=urn:btih:${hash}&dn=${name}`,
  bytes: 1_000_000,
  files: 10,
  torrent: `/api/torrent/${name}.torrent`,
  seeder_status: "seeding",
  seeder_peers: null,
});
const OLD = "a".repeat(40);
const KEY = "b".repeat(64);
const mutable = {
  magnet: `magnet:?xs=urn:btpk:${KEY}&dn=pustaka`,
  public_key: KEY,
  infohash: HASH,
  seq: 3,
  published_at: "2026-12-18T09:00:00Z",
  fresh: true,
};

describe("parseTorrent batches", () => {
  const batches = [
    batch("pustaka-20261218-2", HASH, "2026-12-18T09:00:00Z"),
    batch("pustaka-20261218", OLD, "2026-12-18T08:17:13Z"),
  ];

  test("a reply from an older backend has no batches and no mutable link", () => {
    const t = parseTorrent(good);
    expect(t?.batches).toEqual([]);
    expect(t?.metadata).toBeNull();
    expect(t?.ocr).toBeNull();
    expect(t?.mutable).toBeNull();
  });

  test("valid batches are kept in the order the backend gave", () => {
    const t = parseTorrent({ ...good, batches });
    expect(t?.batches.map((b) => b.name)).toEqual(["pustaka-20261218-2", "pustaka-20261218"]);
    expect(t?.batches[1].infohash).toBe(OLD);
    expect(t?.batches[1].seederPeers).toBeNull();
  });

  test("an invalid batch is dropped without rejecting the reply", () => {
    const bad = [
      { ...batches[1], magnet: "javascript:alert(1)" },
      { ...batches[1], name: "../etc/passwd", torrent: "/api/torrent/../etc/passwd.torrent" },
      { ...batches[1], torrent: "https://example.org/x.torrent" },
      { ...batches[1], infohash: "ABC" },
      { ...batches[1], bytes: -5 },
      "nonsense",
    ];
    const t = parseTorrent({ ...good, batches: [batches[0], ...bad] });
    expect(t).not.toBeNull();
    expect(t?.batches.map((b) => b.name)).toEqual(["pustaka-20261218-2"]);
    expect(parseTorrent({ ...good, batches: "x" })?.batches).toEqual([]);
  });

  test("the newest fields are still validated strictly", () => {
    expect(parseTorrent({ ...good, batches, magnet: "javascript:alert(1)" })).toBeNull();
  });
});

describe("parseTorrent mutable", () => {
  test("accepts a BEP 46 magnet", () => {
    const t = parseTorrent({ ...good, mutable });
    expect(t?.mutable).toEqual({
      magnet: mutable.magnet,
      publicKey: KEY,
      infohash: HASH,
      publishedAt: "2026-12-18T09:00:00Z",
      fresh: true,
    });
  });

  test("anything wrong makes it null, never an error", () => {
    const wrong = [
      { ...mutable, magnet: `magnet:?xt=urn:btih:${HASH}` },
      { ...mutable, magnet: `https://example.org/?xs=urn:btpk:${KEY}` },
      { ...mutable, magnet: `magnet:?xs=urn:btpk:${"c".repeat(64)}` },
      { ...mutable, public_key: "zz" },
      { ...mutable, infohash: "123" },
      { ...mutable, published_at: "yesterday" },
      { ...mutable, fresh: "yes" },
      "magnet",
    ];
    for (const m of wrong) {
      const t = parseTorrent({ ...good, mutable: m });
      expect(t).not.toBeNull();
      expect(t?.mutable).toBeNull();
    }
    expect(parseTorrent({ ...good, mutable: null })?.mutable).toBeNull();
  });
});

describe("formatting", () => {
  test("sizes use decimal units with an Indonesian decimal comma", () => {
    expect(formatBytes(303_800_000_000)).toBe("303,8 GB");
    expect(formatBytes(2_500_000_000_000)).toBe("2,5 TB");
    expect(formatBytes(42_000_000)).toBe("42,0 MB");
  });

  test("the date is read in UTC", () => {
    expect(formatDate("2026-12-18T23:59:00Z")).toBe("18 Desember 2026");
  });
});

describe("parseTorrent ocr", () => {
  const ocr = {
    ...batch("pustaka-ocr-20261227", OLD, "2026-12-27T12:00:00Z"),
    files: 1,
    torrent: "/api/torrent/ocr.torrent",
  };

  test("keeps the OCR-only snapshot separate from book batches, including same-day rebuilds", () => {
    const latest = batch(good.name, HASH, good.created);
    for (const name of [ocr.name, `${ocr.name}-2`]) {
      const snapshot = { ...ocr, name, magnet: `magnet:?xt=urn:btih:${OLD}&dn=${name}` };
      const t = parseTorrent({ ...good, ocr: snapshot, batches: [latest, snapshot] });
      expect(t?.ocr).toMatchObject({
        name,
        magnet: snapshot.magnet,
        infohash: OLD,
        bytes: ocr.bytes,
        created: ocr.created,
      });
      expect(t?.batches.map((b) => b.name)).toEqual([latest.name]);
      expect(t?.infohash).toBe(HASH);
    }
  });

  test("the old combined metadata and OCR torrent is never shown as OCR only", () => {
    for (const files of [0, 2, 3]) {
      const combined = { ...ocr, files };
      expect(parseTorrent({ ...good, ocr: combined })?.ocr).toBeNull();
      expect(parseTorrent({ ...good, metadata: combined })?.metadata).toBeNull();
    }
  });

  test("ignores missing or invalid snapshots without losing the latest book torrent", () => {
    for (const bad of [
      null,
      { ...ocr, name: good.name },
      { ...ocr, name: "pustaka-lengkap-20261227" },
      { ...ocr, name: "pustaka-metadata-20261227" },
      { ...ocr, torrent: "/api/torrent/full.torrent" },
      { ...ocr, torrent: "/api/torrent/metadata.torrent" },
      { ...ocr, torrent: "https://example.org/ocr.torrent" },
      { ...ocr, magnet: `magnet:?xt=urn:btih:${HASH}&dn=${OLD}` },
    ]) {
      const t = parseTorrent({ ...good, ocr: bad });
      expect(t?.ocr).toBeNull();
      expect(t?.infohash).toBe(HASH);
    }
  });
});

describe("parseTorrent metadata", () => {
  const OCR_HASH = "c".repeat(40);
  const metadata = {
    ...batch("pustaka-metadata-20261227", OLD, "2026-12-27T12:00:00Z"),
    files: 1,
    torrent: "/api/torrent/metadata.torrent",
  };
  const ocr = {
    ...batch("pustaka-ocr-20261227", OCR_HASH, "2026-12-27T12:05:00Z"),
    files: 1,
    torrent: "/api/torrent/ocr.torrent",
  };

  test("keeps metadata and OCR as independent snapshots with distinct magnets", () => {
    const latest = batch(good.name, HASH, good.created);
    for (const name of [metadata.name, `${metadata.name}-2`]) {
      const snapshot = { ...metadata, name, magnet: `magnet:?xt=urn:btih:${OLD}&dn=${name}` };
      const t = parseTorrent({ ...good, metadata: snapshot, ocr, batches: [latest, snapshot] });
      expect(t?.metadata).toMatchObject({
        name,
        magnet: snapshot.magnet,
        infohash: OLD,
        bytes: metadata.bytes,
        created: metadata.created,
      });
      expect(t?.ocr).toMatchObject({
        name: ocr.name,
        magnet: ocr.magnet,
        infohash: OCR_HASH,
      });
      expect(t?.metadata?.magnet).not.toBe(t?.ocr?.magnet);
      expect(t?.metadata?.magnet).not.toBe(latest.magnet);
      expect(t?.batches.map((b) => b.name)).toEqual([latest.name]);
      expect(t?.infohash).toBe(HASH);
    }
  });

  test("only a single-file metadata.db torrent in its own slot is accepted", () => {
    expect(parseTorrent({ ...good, metadata })?.metadata?.files).toBe(1);
    for (const bad of [
      null,
      { ...metadata, files: 2 },
      { ...metadata, name: good.name },
      { ...metadata, name: "pustaka-ocr-20261227" },
      { ...metadata, torrent: "/api/torrent/ocr.torrent" },
      { ...metadata, torrent: "/api/torrent/full.torrent" },
      { ...metadata, torrent: "https://example.org/metadata.torrent" },
      { ...metadata, magnet: `magnet:?xt=urn:btih:${HASH}&dn=${OLD}` },
    ]) {
      const t = parseTorrent({ ...good, metadata: bad });
      expect(t?.metadata).toBeNull();
      expect(t?.infohash).toBe(HASH);
    }
  });
});

describe("parseTorrent full", () => {
  const full = {
    name: "pustaka-lengkap-20261222",
    created: "2026-12-22T12:00:00Z",
    infohash: "a".repeat(40),
    magnet: `magnet:?xt=urn:btih:${"a".repeat(40)}`,
    torrent: "/api/torrent/full.torrent",
    bytes: 10,
    files: 2,
  };

  test("the whole-collection torrent is read, and anything else in its place is ignored", () => {
    expect(parseTorrent({ ...good, full })?.full?.name).toBe(full.name);
    expect(parseTorrent(good)?.full).toBeNull();
    for (const bad of [
      { ...full, name: "pustaka-20261222" },
      { ...full, torrent: "https://example.com/x.torrent" },
      { ...full, magnet: "javascript:alert(1)" },
    ])
      expect(parseTorrent({ ...good, full: bad })?.full).toBeNull();
  });
});

test("health maps the seeder state of every offered torrent and skips missing collections", () => {
  const item = (name: string, seederStatus: string | null) => ({ name, seederStatus, seederPeers: null });
  const health = torrentHealth({
    batches: [item("a", "seeding"), item("b", "downloading"), item("c", "verifying"), item("d", "stopped"), item("e", null)],
    full: item("f", "waiting to seed"),
    metadata: null,
    ocr: null,
  } as unknown as TorrentInfo);
  expect(health.map((row) => [row.label, row.health])).toEqual([
    ["Seluruh koleksi", "sehat"], ["a", "sehat"], ["b", "belum lengkap"], ["c", "diperiksa"], ["d", "berhenti"], ["e", "tidak diketahui"],
  ]);
});
