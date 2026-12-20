import { defineMiddleware } from 'astro:middleware';

const HTML_CACHE_CONTROL = 'public, max-age=0, s-maxage=300, stale-while-revalidate=86400, stale-if-error=604800';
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
  const response = await next();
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
    // The gallery follows the scan and can be switched off: pages are never stored. The photo bytes under
    // /galeri/<id>/image keep the immutable Cache-Control their route sets (an id's image never changes).
    if (!context.url.pathname.endsWith('/image')) {
      response.headers.set('Cache-Control', 'no-store');
      response.headers.set('Cloudflare-CDN-Cache-Control', 'no-store');
    }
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
