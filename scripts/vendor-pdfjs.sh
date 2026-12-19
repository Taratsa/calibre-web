#!/usr/bin/env bash
# Vendors the stock pdf.js release into frontend/public/pdfjs (served by Astro, not by the Rust backend).
# Usage: scripts/vendor-pdfjs.sh [version]   (default below)
#
# One change to upstream's worker: a flat page tree fast path in Catalog.getPageDict. Stock pdf.js prefetches EVERY
# kid of a flat root /Pages node when the first page is asked for; in a 462-page, 34 MB scan whose page dicts sit
# between the images that is ~460 range requests and nearly the whole file before page 1 shows. The fast path fetches
# only kids[pageIndex] when the root's /Count equals its /Kids length (every kid is a leaf). Anything else, or a kid
# that is not a leaf, falls through to the upstream walk unchanged. The script fails if upstream's code moved.
set -euo pipefail
VERSION="${1:-6.5.438}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="$ROOT/frontend/public/pdfjs"
TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT
curl -fsSL -o "$TMP/dist.zip" "https://github.com/mozilla/pdf.js/releases/download/v${VERSION}/pdfjs-${VERSION}-dist.zip"
unzip -q "$TMP/dist.zip" -d "$TMP/dist"
rm -rf "$OUT"; mkdir -p "$OUT/build" "$OUT/web"
cp "$TMP/dist/LICENSE" "$OUT/LICENSE"
cp "$TMP"/dist/build/pdf.mjs "$TMP"/dist/build/pdf.worker.mjs "$TMP"/dist/build/pdf.sandbox.mjs "$OUT/build/"
cp -r "$TMP"/dist/web/{viewer.mjs,viewer.css,cmaps,standard_fonts,wasm,iccs,images,locale} "$OUT/web/"
python3 - "$OUT/build/pdf.worker.mjs" <<'PY'
import sys
p = sys.argv[1]
s = open(p, encoding="utf-8").read()
needle = """      pageDictCache = this.pageDictCache;
    let currentPageIndex = 0;
    while (nodesToVisit.length) {"""
assert s.count(needle) == 1, "pdf.js getPageDict changed: update the fast path"
fast = """      pageDictCache = this.pageDictCache;
    {
      const top = this.toplevelPagesDict;
      let flatKids = top.getRaw("Kids");
      if (flatKids instanceof Ref) flatKids = await xref.fetchAsync(flatKids);
      let flatCount = top.getRaw("Count");
      if (flatCount instanceof Ref) flatCount = await xref.fetchAsync(flatCount);
      if (Array.isArray(flatKids) && flatCount === flatKids.length && pageIndex < flatKids.length) {
        const kidRef = flatKids[pageIndex];
        if (kidRef instanceof Ref) {
          const kid = await (pageDictCache.get(kidRef) || xref.fetchAsync(kidRef));
          if (kid instanceof Dict && !kid.has("Kids")) {
            if (!pageKidsCountCache.has(kidRef)) pageKidsCountCache.put(kidRef, 1);
            if (!pageIndexCache.has(kidRef)) pageIndexCache.put(kidRef, pageIndex);
            return [kid, kidRef];
          }
        }
      }
    }
    let currentPageIndex = 0;
    while (nodesToVisit.length) {"""
open(p, "w", encoding="utf-8").write(s.replace(needle, fast))
PY
echo "pdf.js $VERSION -> $OUT"
