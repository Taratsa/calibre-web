import { defineConfig, fontProviders } from 'astro/config';
import { resolve } from 'node:path';
import bunAdapter from './adapter/index.ts';
import { napiImageService } from '@astrojs/image-napi';
import { visualizer } from 'rollup-plugin-visualizer';

// `ANALYZE=1 bun run build` writes Rollup bundle reports; normal builds are unchanged.
const analyze = process.env.ANALYZE === '1';

// Readium injects its own frame scripts as `blob:` script sources (Injector.scriptify sets `src`), so the frame CSP
// needs neither `'unsafe-inline'` nor the publication root for scripts. Allow `blob:` only: a book script the Rust
// sanitizer (readium.rs) missed must not load from `/show/readium/`, because the blob frame has the site's origin.
const blobOnlyScriptCsp = {
  name: 'blob-only-script-csp',
  enforce: 'pre',
  transform(code: string, id: string) {
    if (!id.includes('/@readium/navigator/') || !id.includes('FrameBlobBuilder')) return null;
    const patched = code.replace(/`script-src [^`]+ blob: 'unsafe-inline'`/g, '`script-src blob:`');
    if (patched === code) throw new Error(`FrameBlobBuilder CSP pattern not found in ${id}`);
    return { code: patched, map: null };
  },
};

export default defineConfig({
  site: 'https://pustaka.taratsa.id',
  output: 'server',
  adapter: bunAdapter(),
  // The Taratsa platforms' typeface, with the same fallback stack as https://taratsa.id/.
  fonts: [
    {
      provider: fontProviders.local(),
      name: 'Gill Sans',
      cssVariable: '--font-sans',
      fallbacks: ['Gill Sans MT', 'Calibri', 'Trebuchet MS', 'Inter', '-apple-system', 'BlinkMacSystemFont', 'Segoe UI', 'Helvetica', 'Arial', 'sans-serif'],
      options: {
        variants: [
          { src: ['./src/assets/fonts/gill-sans-regular.otf'], weight: 400, style: 'normal' },
          { src: ['./src/assets/fonts/gill-sans-italic.otf'], weight: 400, style: 'italic' },
          { src: ['./src/assets/fonts/gill-sans-medium.otf'], weight: '500 600', style: 'normal' },
          { src: ['./src/assets/fonts/gill-sans-bold.otf'], weight: 700, style: 'normal' },
          { src: ['./src/assets/fonts/gill-sans-bold-italic.otf'], weight: 700, style: 'italic' },
        ],
      },
    },
  ],
  image: {
    service: napiImageService(),
  },
  build: {
    format: 'directory',
  },
  // The proxy terminates TLS. Without this list Astro ignores Host and X-Forwarded-Proto, sees `http://localhost`, and
  // its cross-site check refuses the report form's POST.
  security: {
    allowedDomains: [{ hostname: 'pustaka.taratsa.id' }, { hostname: '**.onion' }],
  },
  vite: {
    plugins: [
      blobOnlyScriptCsp,
      ...(analyze
        ? [
            visualizer({
              filename: 'bundle-stats.html',
              emitFile: true,
              gzipSize: true,
              brotliSize: true,
            }),
          ]
        : []),
    ],
    resolve: {
      alias: {
        '~': resolve('./src'),
      },
    },
  },
});
