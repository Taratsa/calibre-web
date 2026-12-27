import type { APIRoute } from "astro";

import { proxySnapshot } from "~/utils/torrent-proxy";

export const prerender = false;

export const GET: APIRoute = () => proxySnapshot("metadata");
