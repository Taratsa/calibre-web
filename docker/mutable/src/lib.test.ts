import { afterAll, describe, expect, test } from "bun:test";
import { mkdtempSync, rmSync, statSync, readFileSync, writeFileSync } from "node:fs";
import { createHash } from "node:crypto";
import { tmpdir } from "node:os";
import { join } from "node:path";
import DHT from "bittorrent-dht";
import { loadOrCreateKey, newestEntry, plan, publish, verifier } from "./lib";

const tmp = mkdtempSync(join(tmpdir(), "mutable-test-"));
afterAll(() => rmSync(tmp, { recursive: true, force: true }));

const X = "11".repeat(20);
const Y = "22".repeat(20);

describe("newestEntry", () => {
  const e = (name: string, created: string, infohash = X) => ({ name, created, infohash });
  test("latest created wins, whatever the order", () => {
    const a = e("pustaka-20261218", "2026-12-18T08:17:13Z");
    const b = e("pustaka-20261220", "2026-12-20T01:00:00Z", Y);
    expect(newestEntry([b, a])?.name).toBe("pustaka-20261220");
    expect(newestEntry([a, b])?.infohash).toBe(Y);
  });
  test("equal created: the larger name wins", () => {
    const t = "2026-12-18T08:17:13Z";
    const one = e("pustaka-20261218", t);
    const two = e("pustaka-20261218-2", t, Y);
    expect(newestEntry([two, one])?.name).toBe("pustaka-20261218-2");
    expect(newestEntry([one, two])?.name).toBe("pustaka-20261218-2");
  });
  test("empty, non-array and malformed entries give nothing to publish", () => {
    expect(newestEntry([])).toBeNull();
    expect(newestEntry(null)).toBeNull();
    expect(newestEntry({})).toBeNull();
    expect(newestEntry([{ name: "x", created: "not a date", infohash: X }, { name: "y", created: "2026-12-18T08:17:13Z", infohash: "zz" }])).toBeNull();
  });
});

describe("loadOrCreateKey", () => {
  test("creates a 0600 key file and reloads the same public key", () => {
    const path = join(tmp, "mutable.key");
    const first = loadOrCreateKey(path);
    expect(statSync(path).mode & 0o777).toBe(0o600);
    expect(readFileSync(path, "utf8").trim()).toMatch(/^[0-9a-f]{64}$/);
    expect(first.pub.length).toBe(32);
    expect(loadOrCreateKey(path).pub.equals(first.pub)).toBe(true);
  });
  test("a malformed key file is refused, not replaced", () => {
    const path = join(tmp, "bad.key");
    writeFileSync(path, "nope\n");
    expect(() => loadOrCreateKey(path)).toThrow();
    expect(readFileSync(path, "utf8")).toBe("nope\n");
  });
});

describe("plan", () => {
  const n = { name: "pustaka-20261218", created: "2026-12-18T08:17:13Z", infohash: X };
  test("first publish uses the clock; same hash waits, then re-puts the same seq", () => {
    const now = 1_800_000_000_000;
    expect(plan(null, null, now, 3600_000)).toEqual({ action: "none" });
    expect(plan(null, n, now, 3600_000)).toEqual({ action: "put", infohash: X, seq: 1_800_000_000 });
    const last = { infohash: X, seq: 1_800_000_000, at: now };
    expect(plan(last, n, now + 3599_000, 3600_000)).toEqual({ action: "none" });
    expect(plan(last, n, now + 3600_000, 3600_000)).toEqual({ action: "put", infohash: X, seq: 1_800_000_000 });
  });
  test("a new hash always gets a higher seq, even if the clock went back", () => {
    const last = { infohash: X, seq: 1_800_000_500, at: 0 };
    expect(plan(last, { ...n, infohash: Y }, 1_800_000_000_000, 3600_000)).toEqual({ action: "put", infohash: Y, seq: 1_800_000_501 });
  });
});

function listening(d: DHT): Promise<number> {
  return new Promise((res) => d.listen(0, "127.0.0.1", () => res(d.address().port)));
}
const ready = (d: DHT) => new Promise<void>((res) => (d.ready ? res() : d.once("ready", () => res())));
const destroy = (d: DHT) => new Promise<void>((res) => d.destroy(() => res()));
const get = (d: DHT, k: Buffer) =>
  new Promise<any>((res, rej) => d.get(k, { cache: false } as any, (e, r) => (e ? rej(e) : res(r))));
describe("BEP 46 put/get over a local DHT", () => {
  test("highest seq wins, ih is a dict value, a stale seq is refused", async () => {
    const a = new DHT({ bootstrap: false, verify: verifier });
    const portA = await listening(a);
    const boot = [`127.0.0.1:${portA}`];
    const b = new DHT({ bootstrap: boot, verify: verifier });
    const c = new DHT({ bootstrap: boot, verify: verifier });
    try {
      await Promise.all([listening(b), listening(c)]);
      await Promise.all([ready(b), ready(c)]);
      const key = loadOrCreateKey(join(tmp, "pub.key"));

      expect((await publish(b, key, X, 1, 10_000)).stored_on).toBeGreaterThan(0);
      expect((await publish(b, key, Y, 2, 10_000)).stored_on).toBeGreaterThan(0);

      const target = createHash("sha1").update(key.pub).digest();
      const got = await get(c, target);
      expect(got.seq).toBe(2);
      expect(Buffer.isBuffer(got.v.ih)).toBe(true);
      expect(got.v.ih.toString("hex")).toBe(Y);
      expect(got.k.equals(key.pub)).toBe(true);
      expect(verifier(got.sig, Buffer.from("tampered"), got.k)).toBe(false);

      // seq 1 again: every node answers 302, so the put fails and seq 2 stays.
      await expect(publish(b, key, X, 1, 10_000)).rejects.toThrow();
      const again = await get(c, target);
      expect(again.seq).toBe(2);
      expect(again.v.ih.toString("hex")).toBe(Y);
    } finally {
      await Promise.all([destroy(a), destroy(b), destroy(c)]);
    }
  }, 30_000);
});
