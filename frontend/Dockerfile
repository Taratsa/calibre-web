FROM oven/bun:1.5.0-slim AS build

WORKDIR /app
COPY package.json bun.lock ./
RUN bun install --frozen-lockfile --ignore-scripts
COPY . .
RUN bun run build

# Ahead-of-time compile of the SSR server (Bun 1.5 `bun compile`, experimental). One executable holds the server code,
# the npm packages, the native `@napi-rs/image` / `@napi-rs/canvas` libraries and `dist/client`; nothing is read from
# node_modules at run time. Only src/data (the bind mount) stays outside. A type error or an unresolvable import fails
# the build. Rollback to the interpreted server: the previous image tag, or a runtime stage that copies `dist` and a
# production `node_modules` and starts `bun ./dist/server/entry.mjs`.
FROM build AS aot
RUN bun compile ./dist/server/entry.mjs --asset dist/client --outfile /app/server-aot

# The Bun image stays as the base: the compose healthcheck runs `bun -e`.
FROM oven/bun:1.5.0-slim AS runtime

ENV HOST=0.0.0.0 \
    PORT=4321 \
    NODE_ENV=production
WORKDIR /app
COPY --from=aot /app/server-aot /app/server-aot
# src/data (JSON snapshots, books/, clippings/, video-transcripts/) is bind-mounted read-only by docker-compose.yml.
EXPOSE 4321
CMD ["/app/server-aot"]
