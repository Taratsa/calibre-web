// The server entry (`dist/server/entry.mjs`): importing it starts `Bun.serve` on HOST:PORT.
import { AsyncLocalStorage } from "node:async_hooks";
import { basename, dirname, join } from "node:path";
import { App } from "astro/app";
import { createApp } from "astro/app/entrypoint";
import { setGetEnv } from "astro/env/setup";
import { createStaticHandler } from "./static";

setGetEnv((key) => process.env[key]);
const app = createApp({ streaming: true });

// This code can end up in a chunk below `server/`; `client/` is the sibling of `server/`.
let serverDir = import.meta.dir;
while (basename(serverDir) !== "server" && dirname(serverDir) !== serverDir)
  serverDir = dirname(serverDir);
const serveStatic = createStaticHandler(join(serverDir, "../client"), app.manifest.assetsDir);

const port = Number(process.env.PORT || 4321);
const hostname = process.env.HOST ?? "localhost";

// Only a prerendered 404/500 page is fetched this way; without it Astro would request it over HTTP.
async function prerenderedErrorPageFetch(input: string | URL | Request): Promise<Response> {
  const url = new URL(input instanceof Request ? input.url : input);
  return (await serveStatic(new Request(url), url.pathname)) ?? new Response(null, { status: 404 });
}

// An unhandled rejection must not take the server down.
const rendering = new AsyncLocalStorage<string>();
process.on("unhandledRejection", (reason) => {
  const url = rendering.getStore();
  const error = reason instanceof Error ? reason.stack || reason.message : String(reason);
  app.adapterLogger.error(
    `Unhandled rejection ${url ? `while rendering ${url}` : "outside request context"}\n${error}`,
  );
  if (!url) process.exitCode = 1;
});

/** The first value of a header a proxy chain may have appended to. */
const first = (value: string | null) => value?.split(",", 1)[0].trim();

function handle(incoming: Request): Response | Promise<Response> {
  const raw = incoming.url;
  // Bun leaves the URL relative when it cannot build one from the `Host` header.
  const target = raw.startsWith("/") ? raw : raw.slice(raw.indexOf("/", raw.indexOf("//") + 2));
  if (target.includes("%")) {
    try {
      decodeURI(target);
    } catch {
      return new Response("Bad request.", {
        status: 400,
        headers: { "Content-Type": "text/plain; charset=utf-8" },
      });
    }
  }

  // Only a `Host` matching `security.allowedDomains` may control `request.url`; Astro applies X-Forwarded-* itself.
  const protocol = first(incoming.headers.get("x-forwarded-proto"))?.toLowerCase();
  const domains = app.getAllowedDomains();
  const allowed = (host: string | null | undefined) =>
    !!host &&
    (App.validateForwardedHost(host, domains, "http") ||
      (!!protocol && App.validateForwardedHost(host, domains, protocol)));
  const host = incoming.headers.get("host");
  const trustedHost = allowed(host);
  const fallback = `http://localhost:${port}`;
  const url =
    URL.parse(`${trustedHost ? `http://${host}` : fallback}${target}`) ?? new URL(fallback);

  const file = serveStatic(incoming, url.pathname);
  if (file) return file;

  const request = url.href === raw ? incoming : new Request(url, incoming);
  const forwardedFor =
    trustedHost || allowed(first(incoming.headers.get("x-forwarded-host")))
      ? first(incoming.headers.get("x-forwarded-for"))
      : undefined;
  return rendering.run(url.href, () =>
    app.render(request, {
      addCookieHeader: true,
      clientAddress: forwardedFor || server.requestIP(incoming)?.address,
      prerenderedErrorPageFetch,
    }),
  );
}

export const server = Bun.serve({
  hostname,
  port,
  maxRequestBodySize: 1024 * 1024 * 1024,
  // Seconds without traffic before a connection closes, idle keep-alive included. Long enough for any slow render.
  idleTimeout: 120,
  fetch: handle,
  error(error) {
    app.adapterLogger.error(`Could not render\n${error.stack || error.message}`);
    return new Response("Internal Server Error", { status: 500 });
  },
});
console.log(`Server listening on ${server.url.href}`);

// Finish the requests in flight, then exit; the deadline stays below `docker stop`'s 10 s.
async function drain() {
  setTimeout(() => process.exit(0), 8000).unref();
  await server.stop();
  app.logger.close();
  process.exit(0);
}
process.once("SIGTERM", drain);
process.once("SIGINT", drain);
