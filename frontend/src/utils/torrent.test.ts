import { formatBytes, formatDate, parseTorrent } from "./torrent";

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
