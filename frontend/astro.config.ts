import { defineConfig } from 'astro/config';
import { resolve } from 'node:path';
import tailwindcss from '@tailwindcss/vite';
import node from '@astrojs/node';
import { napiImageService } from '@astrojs/image-napi';
import { visualizer } from 'rollup-plugin-visualizer';

// `ANALYZE=1 bun run build` writes Rollup bundle reports; normal builds are unchanged.
const analyze = process.env.ANALYZE === '1';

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
  vite: {
    plugins: [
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
