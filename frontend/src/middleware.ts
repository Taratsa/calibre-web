import { defineMiddleware } from 'astro:middleware';

const HTML_CACHE_CONTROL = 'public, max-age=0, s-maxage=300, stale-while-revalidate=86400, stale-if-error=604800';
// RFC 8288 / RFC 9727 s3: agent discovery on the homepage. Same targets as the <link>
// tags in BaseLayout.astro; the routes are served by Flask (cps/web.py, /.well-known/*).
const HOME_LINK_HEADER = [
  '</.well-known/api-catalog>; rel="api-catalog"',
  '</opds>; rel="service-desc"',
  '</.well-known/agent-skills/index.json>; rel="service-doc"',
  '</.well-known/mcp/server-card.json>; rel="describedby"',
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
  for (const [name, value] of Object.entries(SECURITY_HEADERS)) {
    response.headers.set(name, value);
  }
  const contentType = response.headers.get('Content-Type') || '';
  if (context.url.pathname.startsWith('/read/')) {
    response.headers.set('Cache-Control', 'private, no-store');
  } else if (context.request.method === 'GET' && response.status === 200 && contentType.includes('text/html')) {
    response.headers.set('Cache-Control', context.url.pathname === '/'
      ? 'public, max-age=0, s-maxage=300'
      : HTML_CACHE_CONTROL);
  }
  if (context.url.pathname === '/' && context.request.method === 'GET' && response.status === 200) {
    response.headers.set('Link', HOME_LINK_HEADER);
  }
  return response;
});
