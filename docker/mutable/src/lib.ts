// BEP 46 publisher pieces: key handling, "which batch is newest", BEP 44 signing, and the put itself.
import {
  createPrivateKey,
  createPublicKey,
  randomBytes,
  sign as edSign,
  verify as edVerify,
  type KeyObject,
} from "node:crypto";
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import type DHT from "bittorrent-dht";

const PKCS8_PREFIX = Buffer.from("302e020100300506032b657004220420", "hex");
const SPKI_PREFIX = Buffer.from("302a300506032b6570032100", "hex");

export interface Keypair {
  /** 32-byte ed25519 public key (the `btpk` of the magnet). */
  pub: Buffer;
  priv: KeyObject;
}

export interface IndexEntry {
  name: string;
  created: string;
  infohash: string;
}

const HASH40 = /^[0-9a-f]{40}$/;
const SEED64 = /^[0-9a-f]{64}$/;

function keypairFromSeed(seed: Buffer): Keypair {
  const priv = createPrivateKey({ key: Buffer.concat([PKCS8_PREFIX, seed]), format: "der", type: "pkcs8" });
  const spki = createPublicKey(priv).export({ format: "der", type: "spki" });
  return { pub: Buffer.from(spki.subarray(spki.length - 32)), priv };
}

/** Reads the 64-hex seed at `path`, or creates it (mode 0600, never overwriting) on first start. */
export function loadOrCreateKey(path: string): Keypair {
  if (!existsSync(path)) {
    writeFileSync(path, randomBytes(32).toString("hex") + "\n", { mode: 0o600, flag: "wx" });
  }
  const hex = readFileSync(path, "utf8").trim();
  if (!SEED64.test(hex)) throw new Error(`${path} must hold a 32-byte seed as 64 lowercase hex characters`);
  return keypairFromSeed(Buffer.from(hex, "hex"));
}

/** The newest entry: latest `created`, ties broken by the larger `name`. Entries without a valid hash are ignored. */
export function newestEntry(index: unknown): IndexEntry | null {
  if (!Array.isArray(index)) return null;
  let best: IndexEntry | null = null;
  let bestTime = 0;
  for (const e of index) {
    if (!e || typeof e !== "object") continue;
    const { name, created, infohash } = e as Record<string, unknown>;
    if (typeof name !== "string" || typeof created !== "string" || typeof infohash !== "string") continue;
    if (!HASH40.test(infohash)) continue;
    const time = Date.parse(created);
    if (Number.isNaN(time)) continue;
    if (!best || time > bestTime || (time === bestTime && name > best.name)) {
      best = { name, created, infohash };
      bestTime = time;
    }
  }
  return best;
}

export interface Published {
  infohash: string;
  seq: number;
  /** Epoch milliseconds of the last accepted put. */
  at: number;
}

export type Plan = { action: "none" } | { action: "put"; infohash: string; seq: number };

/**
 * A new info hash gets a fresh `seq` (wall clock seconds, always above the previous one, so it survives restarts
 * without a counter file); the same info hash is re-put with the same `seq` and value once `republishMs` passed.
 */
export function plan(last: Published | null, newest: IndexEntry | null, now: number, republishMs: number): Plan {
  if (!newest) return { action: "none" };
  if (!last || last.infohash !== newest.infohash) {
    const seq = Math.max(Math.floor(now / 1000), last ? last.seq + 1 : 0);
    return { action: "put", infohash: newest.infohash, seq };
  }
  if (now - last.at >= republishMs) return { action: "put", infohash: last.infohash, seq: last.seq };
  return { action: "none" };
}

/** `opts.sign` for `dht.put`: the BEP 44 signature over the bencoded `seq`/`v` bytes. */
export function signer(priv: KeyObject): (buf: Buffer) => Buffer {
  return (buf) => edSign(null, buf, priv);
}

/** `opts.verify` for the DHT: true only for a valid ed25519 signature; never throws. */
export function verifier(sig: Buffer, buf: Buffer, k: Buffer): boolean {
  try {
    const key = createPublicKey({ key: Buffer.concat([SPKI_PREFIX, k]), format: "der", type: "spki" });
    return edVerify(null, buf, key, sig);
  } catch {
    return false;
  }
}

/** Puts `{ih}` (a BEP 46 dict, not a bencoded string) under `pub`. Rejects when no node stored it. */
export function publish(
  dht: DHT,
  { pub, priv }: Pick<Keypair, "pub" | "priv">,
  infohashHex: string,
  seq: number,
  timeoutMs = 60_000,
): Promise<{ stored_on: number }> {
  if (!HASH40.test(infohashHex)) return Promise.reject(new Error("infohash must be 40 lowercase hex characters"));
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error(`put timed out after ${timeoutMs} ms`)), timeoutMs);
    try {
      dht.put({ k: pub, seq, v: { ih: Buffer.from(infohashHex, "hex") }, sign: signer(priv) }, (err, _hash, stored) => {
        clearTimeout(timer);
        if (err) return reject(err);
        if (!stored) return reject(new Error("no DHT node stored the value"));
        resolve({ stored_on: stored });
      });
    } catch (e) {
      clearTimeout(timer);
      reject(e);
    }
  });
}
