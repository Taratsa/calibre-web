# BEP 46 publisher (AGENTS.md "Torrents"). Runs as the compose `user:` (1000:1000); it only needs /state to be writable.
FROM oven/bun:1.5.0-slim

WORKDIR /app
COPY package.json bun.lock ./
RUN bun install --frozen-lockfile --production
COPY src/main.ts src/lib.ts ./src/

ENV NODE_ENV=production
CMD ["bun", "src/main.ts"]
