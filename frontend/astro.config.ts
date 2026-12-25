import { defineConfig } from 'astro/config';
import { resolve } from 'node:path';
import tailwindcss from '@tailwindcss/vite';
import node from '@astrojs/node';
import { napiImageService } from '@astrojs/image-napi';
import { visualizer } from 'rollup-plugin-visualizer';

// `ANALYZE=1 bun run build` writes Rollup bundle reports; normal builds are unchanged.
const analyze = process.env.ANALYZE === '1';

// Readium injects its own frame scripts as `blob:` script sources (Injector.scriptify sets `src`), so the frame CSP
// does not need `'unsafe-inline'` for scripts. Remove it so a missed book script is still blocked inside the blob
// iframe; the Rust sanitizer (readium.rs) strips active content before the bundle renders a member.
const noInlineScriptCsp = {
  name: 'no-inline-script-csp',
  enforce: 'pre',
  transform(code: string, id: string) {
    if (!id.includes('/@readium/navigator/') || !id.includes('FrameBlobBuilder')) return null;
    const patched = code.replace(/`script-src ([^`]+) blob: 'unsafe-inline'`/g, (_, sources) => `\`script-src ${sources} blob:\``);
    if (patched === code) throw new Error(`FrameBlobBuilder CSP pattern not found in ${id}`);
    return { code: patched, map: null };
  },
};

export default defineConfig({
  site: 'https://pustaka.taratsa.id',
  output: 'server',
  adapter: node({ mode: 'standalone' }),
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
      noInlineScriptCsp,
      tailwindcss(),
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
