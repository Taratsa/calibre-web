import { defineMiddleware } from 'astro:middleware';
import { createHash } from 'node:crypto';
import { renderLimit } from './utils/render-limit';

// A crawler or a restored tab set arrives as a burst, so OCR reader requests wait briefly for a slot before the 503.
const renderOcr = renderLimit(6, { queue: 32, waitMs: 2000 });
const renderSearch = renderLimit(8);
// One request per typing pause, from any visitor: keep them from crowding out page renders.
const renderSuggest = renderLimit(4);
// Archive pages filter up to 160,000 message headers, and crawlers walk all of them.
const renderMemorial = renderLimit(4, { queue: 32, waitMs: 2000 });

const HTML_CACHE_CONTROL = 'public, max-age=0, s-maxage=300, stale-while-revalidate=86400, stale-if-error=604800';
// The gallery follows the scan and can be switched off, so unlike the catalogue it gets no stale window: a copy older
// than two minutes is revalidated, and the ETag makes that a 304 when nothing changed.
const GALLERY_CACHE_CONTROL = 'public, max-age=0, s-maxage=120, must-revalidate';

/** True when an `If-None-Match` header names `etag` (weak or strong, a list, or `*`). */
function etagMatches(header: string | null, etag: string): boolean {
  if (!header) return false;
  return header.split(',').some((part) => {
    const value = part.trim();
    return value === '*' || value.replace(/^W\//, '') === etag;
  });
}
// Keep homepage discovery in sync with BaseLayout.astro.
const HOME_LINK_HEADER = [
  '</.well-known/api-catalog>; rel="api-catalog"',
  '</.well-known/ard.json>; rel="ard"',
  '</opds/osd>; rel="service-desc"',
  '</llms.txt>; rel="service-doc describedby"',
].join(', ');

// Headers the Rust backend already sets on its own pages. Astro served the public pages without them (audit 2026-12-05):
// HSTS, MIME sniffing, framing, referrer leakage and the plugin/base-URI CSP basics. Full script-src is not attempted:
// pages use inline scripts and third-party tags, so those sources would need nonces first.
const SECURITY_HEADERS: Record<string, string> = {
  'Strict-Transport-Security': 'max-age=31536000; includeSubDomains',
  'X-Content-Type-Options': 'nosniff',
  'X-Frame-Options': 'SAMEORIGIN',
  'Referrer-Policy': 'strict-origin-when-cross-origin',
  'Permissions-Policy': 'camera=(), microphone=(), geolocation=(), payment=(), usb=()',
  'Content-Security-Policy': "frame-ancestors 'self'; object-src 'none'; base-uri 'self'",
  'Cross-Origin-Opener-Policy': 'same-origin',
};

export const onRequest = defineMiddleware(async (context, next) => {
  const path = context.url.pathname;
  const render = /^\/read\/[^/]+\/ocr\/[^/]+\/?$/.test(path) ? renderOcr
    : /^\/search(?:\/text)?\/?$/.test(path) ? renderSearch
    : path === '/search/suggest.json' ? renderSuggest
    : path.startsWith('/memorial/') ? renderMemorial : null;
  const response = await (render ? render(context.request.signal, next) : next());
  const csp = response.headers.get('x-reader-csp');
  if (csp) response.headers.delete('x-reader-csp');
  for (const [name, value] of Object.entries(SECURITY_HEADERS)) {
    response.headers.set(name, value);
  }
  if (csp) response.headers.set('Content-Security-Policy', csp);
  const contentType = response.headers.get('Content-Type') || '';
  if (context.url.pathname === '/admin' || context.url.pathname.startsWith('/admin/')) {
    response.headers.set('Cache-Control', 'private, no-store');
    response.headers.set('Cloudflare-CDN-Cache-Control', 'no-store');
    response.headers.set('X-Robots-Tag', 'noindex');
    response.headers.append('Vary', 'Cookie, Accept-Language');
    response.headers.set('Content-Security-Policy', "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; object-src 'none'; base-uri 'self'; frame-ancestors 'self'; form-action 'self'");
  } else if (context.url.pathname.startsWith('/read/')) {
    response.headers.set('Cache-Control', 'private, no-store');
    response.headers.set('Cloudflare-CDN-Cache-Control', 'no-store');
  } else if (context.url.pathname === '/galeri' || context.url.pathname.startsWith('/galeri/')) {
    // The photo bytes under /galeri/<id>/image keep the Cache-Control and ETag their route sets (an id's image never
    // changes). A gallery page that rendered (200) is cached briefly and revalidated by a hash of its body; anything
    // else (a 404, a 503 while the backend is down, a redirect) is never stored.
    if (context.url.pathname.endsWith('/image')) return response;
    if (context.request.method === 'GET' && response.status === 200 && contentType.includes('text/html')) {
      const body = await response.text();
      const etag = `"${createHash('sha1').update(body).digest('base64url')}"`;
      const headers = new Headers(response.headers);
      // Weak, because Cloudflare (and Caddy's `encode`) recompress the HTML and drop a strong ETag when they do; a weak
      // one survives, and a page that renders the same bytes is equivalent for a 304.
      headers.set('ETag', `W/${etag}`);
      headers.set('Cache-Control', GALLERY_CACHE_CONTROL);
      headers.delete('Cloudflare-CDN-Cache-Control');
      if (etagMatches(context.request.headers.get('if-none-match'), etag)) {
        headers.delete('Content-Length');
        headers.delete('Content-Type');
        return new Response(null, { status: 304, headers });
      }
      headers.delete('Content-Length');
      return new Response(body, { status: 200, headers });
    }
    response.headers.set('Cache-Control', 'no-store');
    response.headers.set('Cloudflare-CDN-Cache-Control', 'no-store');
  } else if (context.url.pathname === '/torrent/') {
    // The page sets its own short cache: its magnet changes with every build, so the day-long stale window is wrong.
  } else if (context.request.method === 'GET' && response.status === 200 && contentType.includes('text/html')) {
    response.headers.set('Cache-Control', HTML_CACHE_CONTROL);
  }
  if (context.url.pathname === '/' && context.request.method === 'GET' && response.status === 200) {
    response.headers.set('Link', HOME_LINK_HEADER);
  }
  return response;
});
