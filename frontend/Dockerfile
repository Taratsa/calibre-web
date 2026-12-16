FROM oven/bun:1.4.5-slim AS build

WORKDIR /app
COPY package.json bun.lock ./
RUN bun install --frozen-lockfile --ignore-scripts
COPY . .
RUN bun run build

FROM oven/bun:1.4.5-slim AS runtime

ENV HOST=0.0.0.0 \
    PORT=4321 \
    NODE_ENV=production
WORKDIR /app
COPY package.json bun.lock ./
RUN bun install --frozen-lockfile --ignore-scripts --production
COPY --from=build /app/dist ./dist
# src/data (JSON snapshots, books/, clippings/, video-transcripts/) is bind-mounted read-only by docker-compose.yml.
EXPOSE 4321
CMD ["bun", "./dist/server/entry.mjs"]
