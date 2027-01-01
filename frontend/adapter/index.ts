// Astro server adapter on `Bun.serve`: `dist/server/entry.mjs` serves `dist/client` and renders everything else.
import type { AstroIntegration } from "astro";

const NAME = "pustaka-bun";

export default function bunAdapter(): AstroIntegration {
  return {
    name: NAME,
    hooks: {
      "astro:config:setup": ({ command, config, updateConfig }) => {
        updateConfig({
          build: { redirects: false },
          // This endpoint reads local images from `dist/client`; the default one would fetch them over HTTP.
          ...(command !== "dev" && {
            image: {
              endpoint: {
                route: config.image.endpoint.route,
                entrypoint: config.image.endpoint.entrypoint ?? "astro/assets/endpoint/node",
              },
            },
          }),
        });
      },
      "astro:config:done": ({ config, setAdapter }) => {
        // static.ts implements only these settings.
        if (
          config.base !== "/" ||
          config.trailingSlash !== "ignore" ||
          config.build.format !== "directory"
        ) {
          throw new Error(
            `${NAME} supports only base '/', trailingSlash 'ignore' and build.format 'directory'`,
          );
        }
        setAdapter({
          name: NAME,
          entrypointResolution: "auto",
          serverEntrypoint: new URL("./server.ts", import.meta.url),
          adapterFeatures: { buildOutput: "server" },
          supportedAstroFeatures: {
            serverOutput: "stable",
            hybridOutput: "stable",
            staticOutput: "stable",
            sharpImageService: "stable",
            envGetSecret: "stable",
          },
        });
      },
    },
  };
}
