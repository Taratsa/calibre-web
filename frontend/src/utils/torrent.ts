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
};

const HASH = /^[0-9a-f]{40}$/;
const MAGNET = /^magnet:\?xt=urn:btih:[0-9a-f]{40}(&|$)/;

/** Validate the backend's JSON; anything unexpected is rejected, so a bad reply never becomes a link. */
export function parseTorrent(value: unknown): TorrentInfo | null {
  if (!value || typeof value !== "object") return null;
  const v = value as Record<string, unknown>;
  const text = (key: string) => (typeof v[key] === "string" ? (v[key] as string) : null);
  const count = (key: string) =>
    typeof v[key] === "number" && Number.isFinite(v[key]) && (v[key] as number) >= 0
      ? (v[key] as number)
      : null;
  const name = text("name");
  const created = text("created");
  const infohash = text("infohash");
  const magnet = text("magnet");
  const bytes = count("bytes");
  const files = count("files");
  const pieceLength = count("piece_length");
  const pieces = count("pieces");
  if (!name || !created || !infohash || !magnet || bytes === null || files === null) return null;
  if (!HASH.test(infohash) || !MAGNET.test(magnet) || !magnet.includes(infohash)) return null;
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
