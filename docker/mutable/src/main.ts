// Publishes the BEP 46 pointer `magnet:?xs=urn:btpk:<pubkey>` -> {ih: newest batch} on the mainline DHT.
// Reads <torrents>/full.json (written by the backend), writes <state>/feed.json (read by the backend).
import DHT from "bittorrent-dht";
import { existsSync, readFileSync, renameSync, writeFileSync } from "node:fs";
import { loadOrCreateKey, newestEntry, plan, publish, verifier, type Published } from "./lib";

const torrentsDir = process.env.MUTABLE_TORRENTS_DIR ?? "/torrents";
const stateDir = process.env.MUTABLE_STATE_DIR ?? "/state";
const pollMs = Number(process.env.MUTABLE_POLL_SECONDS ?? 30) * 1000;
const republishMs = Number(process.env.MUTABLE_REPUBLISH_SECONDS ?? 3600) * 1000;
if (!(pollMs > 0) || !(republishMs > 0)) throw new Error("MUTABLE_POLL_SECONDS and MUTABLE_REPUBLISH_SECONDS must be positive");

const indexPath = `${torrentsDir}/full.json`;
const feedPath = `${stateDir}/feed.json`;
const key = loadOrCreateKey(`${stateDir}/mutable.key`);
const publicKey = key.pub.toString("hex");

const rfc3339 = (ms: number) => new Date(ms).toISOString().replace(/\.\d+Z$/, "Z");
const log = (msg: string) => console.log(`${rfc3339(Date.now())} ${msg}`);

let last: Published | null = null;
let storedOn: number | null = null;
let feedWrittenAt = 0;

function writeFeed() {
  const feed = {
    public_key: publicKey,
    infohash: last?.infohash ?? null,
    seq: last?.seq ?? null,
    published_at: last ? rfc3339(last.at) : null,
    stored_on: last ? storedOn : null,
  };
  const tmp = `${feedPath}.tmp`;
  writeFileSync(tmp, JSON.stringify(feed) + "\n");
  renameSync(tmp, feedPath);
  feedWrittenAt = Date.now();
}

function readIndex(): unknown {
  if (!existsSync(indexPath)) return null;
  const text = readFileSync(indexPath, "utf8");
  return text.trim() ? JSON.parse(text) : null;
}

const dht = new DHT({ verify: verifier });
dht.on("error", (e: Error) => log(`dht error: ${e.message}`));
dht.on("warning", () => {});

let busy = false;
async function tick() {
  if (busy) return;
  busy = true;
  try {
    const now = Date.now();
    const next = plan(last, newestEntry(readIndex()), now, republishMs);
    if (next.action === "put") {
      const { stored_on } = await publish(dht, key, next.infohash, next.seq);
      last = { infohash: next.infohash, seq: next.seq, at: Date.now() };
      storedOn = stored_on;
      writeFeed();
      log(`published ih=${next.infohash} seq=${next.seq} stored_on=${stored_on}`);
    } else if (!last && Date.now() - feedWrittenAt >= republishMs) {
      writeFeed(); // nothing to publish yet: keep feed.json (and the healthcheck) alive
    }
  } catch (e) {
    log(`publish failed, retrying in ${pollMs / 1000} s: ${(e as Error).message}`);
  } finally {
    busy = false;
  }
}

function shutdown() {
  log("stopping");
  dht.destroy(() => process.exit(0));
  setTimeout(() => process.exit(0), 2000).unref();
}
process.on("SIGTERM", shutdown);
process.on("SIGINT", shutdown);

writeFeed();
log(`public key ${publicKey}; magnet:?xs=urn:btpk:${publicKey}`);
dht.listen(() => {});
if (dht.ready) void start();
else dht.once("ready", () => void start());

function start() {
  log("DHT ready");
  void tick();
  setInterval(() => void tick(), pollMs);
}
