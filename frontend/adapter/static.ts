// Static files from `dist/client`, with the headers, validators and range handling of the npm `send` package.
// The directory is listed once at start-up and requests only look up that list, so no request path reaches the
// filesystem. Works unchanged on the files `bun compile --asset dist/client` embeds.
import { readdirSync, statSync } from "node:fs";
import { extname, join, posix } from "node:path";

const TYPES: Record<string, string> = {
  ".avif": "image/avif",
  ".css": "text/css; charset=utf-8",
  ".eot": "application/vnd.ms-fontobject",
  ".gif": "image/gif",
  ".html": "text/html; charset=utf-8",
  ".icc": "application/vnd.iccprofile",
  ".ico": "image/vnd.microsoft.icon",
  ".jpeg": "image/jpeg",
  ".jpg": "image/jpeg",
  ".js": "text/javascript; charset=utf-8",
  ".json": "application/json; charset=utf-8",
  ".map": "application/json; charset=utf-8",
  ".md": "text/markdown; charset=utf-8",
  ".mjs": "text/javascript; charset=utf-8",
  ".mp3": "audio/mpeg",
  ".mp4": "video/mp4",
  ".otf": "font/otf",
  ".pdf": "application/pdf",
  ".pfb": "application/x-font-type1",
  ".png": "image/png",
  ".svg": "image/svg+xml",
  ".ttf": "font/ttf",
  ".txt": "text/plain; charset=utf-8",
  ".wasm": "application/wasm",
  ".webm": "video/webm",
  ".webmanifest": "application/manifest+json; charset=utf-8",
  ".webp": "image/webp",
  ".woff": "font/woff",
  ".woff2": "font/woff2",
  ".xml": "application/xml",
  ".zip": "application/zip",
};

interface Asset {
  path: string;
  size: number;
  type: string;
  etag: string;
  mtime: string;
  /** Read on first use. An in-memory Blob, because Bun adds its own headers and Range handling to a `Bun.file` body. */
  body?: Blob;
}

export function createStaticHandler(root: string, assetsDir: string) {
  const assets = new Map<string, Asset>();
  for (const name of readdirSync(root, { recursive: true }) as string[]) {
    const path = join(root, name);
    const stat = statSync(path);
    if (!stat.isFile()) continue;
    assets.set(name, {
      path,
      size: stat.size,
      type: TYPES[extname(name).toLowerCase()] ?? "application/octet-stream",
      etag: `W/"${stat.size.toString(16)}-${stat.mtime.getTime().toString(16)}"`,
      mtime: stat.mtime.toUTCString(),
    });
  }
  const immutablePrefix = `/${assetsDir}/`;

  /** The response for the file `pathname` (percent-encoded, no query) names, or `undefined` to render it instead. */
  return function serveStatic(
    request: Request,
    pathname: string,
  ): Response | Promise<Response> | undefined {
    const normalized = posix.normalize(pathname);
    let key: string;
    try {
      // Relative to the root; an encoded `..` that climbs out of it keeps its leading `../`, which no key has.
      key = posix.normalize(`.${decodeURIComponent(normalized)}`);
    } catch {
      return;
    }
    // Dotfiles stay private, except under `/.well-known/`.
    if (
      !normalized.startsWith("/.well-known/") &&
      key.split("/").some((part) => part.length > 1 && part[0] === ".")
    ) {
      return;
    }
    if (key === "./") key = "";
    const asset =
      key === "" || key.endsWith("/")
        ? assets.get(`${key}index.html`)
        : (assets.get(key) ?? assets.get(`${key}/index.html`));
    return asset && respond(request, asset, normalized.startsWith(immutablePrefix));
  };
}

async function respond(request: Request, asset: Asset, immutable: boolean): Promise<Response> {
  const asked = request.headers;
  const headers: Record<string, string> = {
    "Accept-Ranges": "bytes",
    "Cache-Control": "public, max-age=0",
    "Last-Modified": asset.mtime,
    ETag: asset.etag,
    "Content-Type": asset.type,
  };

  const ifMatch = asked.get("if-match");
  const failed =
    ifMatch !== null
      ? ifMatch !== "*" && !listsTag(ifMatch, asset.etag)
      : Date.parse(asset.mtime) > Date.parse(asked.get("if-unmodified-since") ?? "");
  if (failed) return new Response(null, { status: 412, headers });
  if (isFresh(asked, asset)) {
    delete headers["Content-Type"];
    return new Response(null, { status: 304, headers });
  }

  let status = 200;
  let start = 0;
  let end = asset.size - 1;
  const range = asked.get("range");
  if (range !== null && /^ *bytes=/.test(range) && isRangeFresh(asked.get("if-range"), asset)) {
    const ranges = parseRange(asset.size, range);
    if (ranges === -1) {
      headers["Content-Range"] = `bytes */${asset.size}`;
      return new Response(null, { status: 416, headers });
    }
    if (ranges !== -2 && ranges.length === 1) {
      status = 206;
      [start, end] = ranges[0];
      headers["Content-Range"] = `bytes ${start}-${end}/${asset.size}`;
    }
  }

  // Only a response that sends the file is marked immutable; 304, 412, 416 and HEAD keep `max-age=0`.
  if (immutable && request.method !== "HEAD")
    headers["Cache-Control"] = "public, max-age=31536000, immutable";
  asset.body ??= new Blob([await Bun.file(asset.path).bytes()]);
  return new Response(status === 206 ? asset.body.slice(start, end + 1) : asset.body, {
    status,
    headers,
  });
}

function listsTag(header: string, etag: string): boolean {
  return header.split(",").some((part) => {
    const tag = part.trim();
    return tag === etag || tag === `W/${etag}` || `W/${tag}` === etag;
  });
}

function isFresh(asked: Headers, asset: Asset): boolean {
  const noneMatch = asked.get("if-none-match");
  const modifiedSince = asked.get("if-modified-since");
  if (!noneMatch && !modifiedSince) return false;
  if (/(?:^|,)\s*?no-cache\s*?(?:,|$)/.test(asked.get("cache-control") ?? "")) return false;
  if (noneMatch) return noneMatch === "*" || listsTag(noneMatch, asset.etag);
  return Date.parse(asset.mtime) <= Date.parse(modifiedSince!);
}

function isRangeFresh(ifRange: string | null, asset: Asset): boolean {
  if (!ifRange) return true;
  if (ifRange.includes('"')) return ifRange.includes(asset.etag);
  return Date.parse(asset.mtime) <= Date.parse(ifRange);
}

/** `range-parser` with `combine`: -2 for a malformed header, -1 when no range is satisfiable. */
function parseRange(size: number, header: string): [number, number][] | -1 | -2 {
  const ranges: [number, number][] = [];
  for (const spec of header.slice(header.indexOf("=") + 1).split(",")) {
    const dash = spec.indexOf("-");
    if (dash === -1) return -2;
    const first = spec.slice(0, dash).trim();
    const last = spec.slice(dash + 1).trim();
    let start = /^\d+$/.test(first) ? Number(first) : NaN;
    let end = /^\d+$/.test(last) ? Number(last) : NaN;
    if (!first) {
      start = size - end;
      end = size - 1;
    } else if (!last) {
      end = size - 1;
    }
    if (end > size - 1) end = size - 1;
    if (Number.isNaN(start) || Number.isNaN(end)) return -2;
    if (start <= end && start >= 0) ranges.push([start, end]);
  }
  if (ranges.length === 0) return -1;
  ranges.sort((a, b) => a[0] - b[0]);
  const merged = [ranges[0]];
  for (const [start, end] of ranges.slice(1)) {
    const current = merged[merged.length - 1];
    if (start > current[1] + 1) merged.push([start, end]);
    else if (end > current[1]) current[1] = end;
  }
  return merged;
}
