// Copies the runtime assets of the `pdfjs-dist` npm package into public/pdfjs (generated, git-ignored), so Astro serves
// them as /pdfjs/*. Run by `prebuild` and `predev`.
//
// The worker gets one change: a flat page tree fast path in Catalog.getPageDict. Stock pdf.js prefetches EVERY kid of a
// flat root /Pages node when the first page is asked for; in a 462-page, 34 MB scan whose page dictionaries sit between
// the images that is ~460 range requests and nearly the whole file before page 1 shows. The fast path fetches only
// kids[pageIndex] when the root's /Count equals its /Kids length (every kid is a leaf). Anything else, or a kid that is
// not a leaf, falls through to upstream's walk unchanged. The script fails when upstream's code moved.
import { cpSync, existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = join(dirname(fileURLToPath(import.meta.url)), '..');
const pkg = join(root, 'node_modules', 'pdfjs-dist');
const out = join(root, 'public', 'pdfjs');

const NEEDLE = `      pageDictCache = this.pageDictCache;
    let currentPageIndex = 0;
    while (nodesToVisit.length) {`;

const FAST_PATH = `      pageDictCache = this.pageDictCache;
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
    while (nodesToVisit.length) {`;

export function patchWorker(source: string): string {
  if (source.split(NEEDLE).length !== 2) {
    throw new Error('pdf.js Catalog.getPageDict changed: update the fast path in scripts/pdfjs-assets.ts');
  }
  return source.replace(NEEDLE, () => FAST_PATH);
}

if (import.meta.main) {
  if (!existsSync(join(pkg, 'package.json'))) {
    throw new Error('pdfjs-dist is not installed: run `bun install` in frontend/');
  }
  const { version } = JSON.parse(readFileSync(join(pkg, 'package.json'), 'utf8')) as { version: string };
  rmSync(out, { recursive: true, force: true });
  mkdirSync(out, { recursive: true });
  for (const dir of ['cmaps', 'standard_fonts', 'wasm', 'iccs']) cpSync(join(pkg, dir), join(out, dir), { recursive: true });
  cpSync(join(pkg, 'web', 'images'), join(out, 'images'), { recursive: true });
  cpSync(join(pkg, 'LICENSE'), join(out, 'LICENSE'));
  writeFileSync(join(out, 'pdf.worker.mjs'), patchWorker(readFileSync(join(pkg, 'build', 'pdf.worker.mjs'), 'utf8')));
  console.log(`pdf.js ${version} assets -> ${out}`);
}
