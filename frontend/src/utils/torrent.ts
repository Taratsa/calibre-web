/** The newest torrent as the Rust backend describes it (`GET /api/torrent`). Public data only. */
export type TorrentInfo = {
  name: string;
  created: string;
  infohash: string;
  magnet: string;
  bytes: number;
  files: number;
  pieceLength: number;
  pieces: number;
  seederStatus: string | null;
  seederPeers: number | null;
  /** Every batch, newest first (the newest is also described by the fields above). Empty on an older backend. */
  batches: TorrentBatch[];
  /** The stable BEP 46 link, or null when none has been published yet (or the backend's data is unusable). */
  mutable: TorrentMutable | null;
  /** The newest torrent of the whole collection (what the mutable link names), or null before the first one. */
  full: TorrentBatch | null;
  /** Independent catalogue snapshot (only `metadata.db`); never a batch or a mutable link target. */
  metadata: TorrentBatch | null;
  /** Independent OCR text snapshot (only `ocr.zip`); never a batch or a mutable link target. */
  ocr: TorrentBatch | null;
};

/** One append-only batch: its `.torrent` is `/torrent/<name>.torrent` on this site. */
export type TorrentBatch = {
  name: string;
  created: string;
  infohash: string;
  magnet: string;
  bytes: number;
  files: number;
  seederStatus: string | null;
  seederPeers: number | null;
};

/** The BEP 46 pointer: one magnet that never changes, resolved through the DHT to the newest batch. */
export type TorrentMutable = {
  magnet: string;
  publicKey: string;
  /** The info hash the pointer named when it was last published. */
  infohash: string;
  publishedAt: string;
  /** False when the last publish is old enough that the DHT has probably dropped the pointer. */
  fresh: boolean;
};

export type TorrentHealth = 'sehat' | 'belum lengkap' | 'diperiksa' | 'berhenti' | 'tidak diketahui';

export type TorrentHealthRow = { label: string; health: TorrentHealth; peers: number | null };

/**
 * Health of every torrent the page offers, from the seeder's own state. Transmission reports `seeding` only when our
 * copy is complete; `downloading` means some files are missing from it.
 */
export function torrentHealth(torrent: TorrentInfo): TorrentHealthRow[] {
  const listed: [string, TorrentBatch | null][] = [
    ['Seluruh koleksi', torrent.full],
    ...(torrent.batches.length ? torrent.batches : [torrent]).map((batch): [string, TorrentBatch] => [batch.name, batch]),
    ['Metadata katalog', torrent.metadata],
    ['Teks hasil OCR', torrent.ocr],
  ];
  return listed.flatMap(([label, item]) => {
    if (!item) return [];
    const status = item.seederStatus;
    const health: TorrentHealth =
      status === 'seeding' || status === 'waiting to seed' ? 'sehat'
      : status === 'downloading' || status === 'waiting to download' ? 'belum lengkap'
      : status === 'verifying' || status === 'waiting to verify' ? 'diperiksa'
      : status === 'stopped' ? 'berhenti'
      : 'tidak diketahui';
    return [{ label, health, peers: item.seederPeers }];
  });
}

/** A batch name as the backend makes it: `pustaka-20261218`, or `pustaka-20261218-2` for a second build that day. */
export const BATCH_NAME = /^pustaka-\d{8}(-\d+)?$/;
const HASH = /^[0-9a-f]{40}$/;
const KEY = /^[0-9a-f]{64}$/;
const MAGNET = /^magnet:\?xt=urn:btih:([0-9a-f]{40})(?:&|$)/;
const MUTABLE_MAGNET = /^magnet:\?xs=urn:btpk:[0-9a-f]{64}(&|$)/;
const BATCH_TORRENT = /^\/api\/torrent\/pustaka-\d{8}(-\d+)?\.torrent$/;
const FULL_NAME = /^pustaka-lengkap-\d{8}(-\d+)?$/;
const FULL_TORRENT = /^\/api\/torrent\/full\.torrent$/;
const METADATA_NAME = /^pustaka-metadata-\d{8}(-\d+)?$/;
const METADATA_TORRENT = /^\/api\/torrent\/metadata\.torrent$/;
const OCR_NAME = /^pustaka-ocr-\d{8}(-\d+)?$/;
const OCR_TORRENT = /^\/api\/torrent\/ocr\.torrent$/;

function field(v: Record<string, unknown>) {
  return {
    text: (key: string) => (typeof v[key] === "string" ? (v[key] as string) : null),
    count: (key: string) =>
      typeof v[key] === "number" && Number.isFinite(v[key]) && (v[key] as number) >= 0
        ? (v[key] as number)
        : null,
  };
}

function parseBatch(
  value: unknown,
  names = BATCH_NAME,
  torrents = BATCH_TORRENT,
  exactFiles?: number,
): TorrentBatch | null {
  if (!value || typeof value !== "object") return null;
  const v = value as Record<string, unknown>;
  const { text, count } = field(v);
  const name = text("name");
  const created = text("created");
  const infohash = text("infohash");
  const magnet = text("magnet");
  const torrent = text("torrent");
  const bytes = count("bytes");
  const files = count("files");
  if (!name || !created || !infohash || !magnet || !torrent || bytes === null || files === null)
    return null;
  if (!names.test(name) || !torrents.test(torrent)) return null;
  if (exactFiles !== undefined && files !== exactFiles) return null;
  if (MAGNET.exec(magnet)?.[1] !== infohash) return null;
  if (Number.isNaN(Date.parse(created))) return null;
  return {
    name,
    created,
    infohash,
    magnet,
    bytes,
    files,
    seederStatus: text("seeder_status"),
    seederPeers: count("seeder_peers"),
  };
}

function parseMutable(value: unknown): TorrentMutable | null {
  if (!value || typeof value !== "object") return null;
  const v = value as Record<string, unknown>;
  const { text } = field(v);
  const magnet = text("magnet");
  const publicKey = text("public_key");
  const infohash = text("infohash");
  const publishedAt = text("published_at");
  if (!magnet || !publicKey || !infohash || !publishedAt || typeof v.fresh !== "boolean")
    return null;
  if (!KEY.test(publicKey) || !HASH.test(infohash)) return null;
  if (!MUTABLE_MAGNET.test(magnet) || !magnet.includes(publicKey)) return null;
  if (Number.isNaN(Date.parse(publishedAt))) return null;
  return { magnet, publicKey, infohash, publishedAt, fresh: v.fresh };
}

/** Validate the backend's JSON; anything unexpected is rejected, so a bad reply never becomes a link. */
export function parseTorrent(value: unknown): TorrentInfo | null {
  if (!value || typeof value !== "object") return null;
  const v = value as Record<string, unknown>;
  const { text, count } = field(v);
  const name = text("name");
  const created = text("created");
  const infohash = text("infohash");
  const magnet = text("magnet");
  const bytes = count("bytes");
  const files = count("files");
  const pieceLength = count("piece_length");
  const pieces = count("pieces");
  if (!name || !created || !infohash || !magnet || bytes === null || files === null) return null;
  if (MAGNET.exec(magnet)?.[1] !== infohash) return null;
  if (Number.isNaN(Date.parse(created))) return null;
  return {
    name,
    created,
    infohash,
    magnet,
    bytes,
    files,
    pieceLength: pieceLength ?? 0,
    pieces: pieces ?? 0,
    seederStatus: text("seeder_status"),
    seederPeers: count("seeder_peers"),
    // A bad batch is dropped, not fatal: the newest fields above already passed the strict checks.
    batches: Array.isArray(v.batches)
      ? v.batches.flatMap((b) => {
          const batch = parseBatch(b);
          return batch ? [batch] : [];
        })
      : [],
    mutable: parseMutable(v.mutable),
    full: parseBatch(v.full, FULL_NAME, FULL_TORRENT),
    // Metadata and OCR are single-file snapshots; the old combined torrent (files: 2) must not appear as OCR.
    metadata: parseBatch(v.metadata, METADATA_NAME, METADATA_TORRENT, 1),
    ocr: parseBatch(v.ocr, OCR_NAME, OCR_TORRENT, 1),
  };
}

const decimal = new Intl.NumberFormat("id-ID", {
  maximumFractionDigits: 1,
  minimumFractionDigits: 1,
});

/** Decimal units, as the torrent clients print them (303,8 GB). */
export function formatBytes(bytes: number): string {
  if (bytes >= 1e12) return `${decimal.format(bytes / 1e12)} TB`;
  if (bytes >= 1e9) return `${decimal.format(bytes / 1e9)} GB`;
  return `${decimal.format(bytes / 1e6)} MB`;
}

/** `2026-12-18T08:17:13Z` -> `18 Desember 2026` (UTC, so the page does not depend on the server's zone). */
export function formatDate(iso: string): string {
  return new Intl.DateTimeFormat("id-ID", { dateStyle: "long", timeZone: "UTC" }).format(
    new Date(iso),
  );
}
