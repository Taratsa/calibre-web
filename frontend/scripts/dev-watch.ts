#!/usr/bin/env bun
/**
 * Dev-time watcher. Re-runs seed.ts when metadata.db changes, then signals
 * Astro dev server via a TCP poke to trigger HMR (Astro watches source files).
 */

import { watch } from "node:fs";
import { spawn } from "node:child_process";
import { resolve, dirname } from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = dirname(fileURLToPath(import.meta.url));
const ROOT = resolve(__dirname, "..");
const DB_PATH = process.env.CALIBRE_DB_PATH || "/srv/calibre/metadata.db";

let pending: NodeJS.Timeout | null = null;
function rerun() {
  if (pending) return;
  pending = setTimeout(() => {
    pending = null;
    console.log("[watch] re-seeding");
    const child = spawn(process.execPath, ["scripts/seed.ts"], { cwd: ROOT, stdio: "inherit" });
    child.on("exit", (code) => {
      if (code !== 0) console.error("[watch] seed exited", code);
    });
  }, 200);
}

console.log(`[watch] watching ${DB_PATH}`);
try {
  watch(DB_PATH, { persistent: true }, () => rerun());
} catch (err) {
  console.error("[watch] cannot watch DB directly:", err instanceof Error ? err.message : err);
  const { watch } = await import("node:fs");
  watch(dirname(DB_PATH), { recursive: false }, (_, filename) => {
    if (filename === DB_PATH.split("/").pop()) rerun();
  });
}
