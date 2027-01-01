// Downloads Gill Sans, the Taratsa platforms' typeface, into src/assets/fonts. Run by `prebuild` and `predev`.
// The font is licensed from Monotype and this repository is public, so the files are git-ignored, never committed.
import { mkdirSync } from 'node:fs';
import { join } from 'node:path';

const FONTS = [
  { from: 'Gill Sans.otf', to: 'gill-sans-regular.otf', sha256: '170339f47a12a2513f911a974da18522eab38e0c469bd96163b0fd7d0d54204e' },
  { from: 'Gill Sans Italic.otf', to: 'gill-sans-italic.otf', sha256: '19b3ebe0b8a4669fd481f7efb7fd9c09bd45ef86c1a989632dd6da8a0ae4fd7b' },
  { from: 'Gill Sans Medium.otf', to: 'gill-sans-medium.otf', sha256: '87614b10d1c61359b01d8c6da1c9e1924cd1f479ef2296d1a5da558dd0f6d77e' },
  { from: 'Gill Sans Bold.otf', to: 'gill-sans-bold.otf', sha256: 'afb62c29e3198cabbea1b8ef109274e4df58863455309045569f99a2a9a4b7bf' },
  { from: 'Gill Sans Bold Italic.otf', to: 'gill-sans-bold-italic.otf', sha256: '714c55d0ef6658793efc3dbee7241ddd585a7de137fbd9d742827b571c147d36' },
];

const out = join(import.meta.dir, '..', 'src', 'assets', 'fonts');
const digest = (bytes: Uint8Array) => new Bun.CryptoHasher('sha256').update(bytes).digest('hex');
mkdirSync(out, { recursive: true });

await Promise.all(
  FONTS.map(async ({ from, to, sha256 }) => {
    const file = Bun.file(join(out, to));
    if ((await file.exists()) && digest(await file.bytes()) === sha256) return;
    const response = await fetch(`https://taratsa.id/assets/fonts/${encodeURIComponent(from)}`, {
      signal: AbortSignal.timeout(60_000),
    });
    if (!response.ok) throw new Error(`font ${from}: HTTP ${response.status}`);
    const bytes = await response.bytes();
    if (digest(bytes) !== sha256) throw new Error(`font ${from} changed on taratsa.id: update scripts/fetch-fonts.ts`);
    await Bun.write(file, bytes);
  }),
);
