import type { APIRoute } from 'astro';

export const GET: APIRoute = () => {
  const site = 'https://pustaka.taratsa.id';
  const body = `User-agent: *
Allow: /
Disallow: /admin/
Disallow: /ajax/
Disallow: /send/
Disallow: /login
Disallow: /me
Disallow: /galeri/?*q=
Content-Signal: ai-train=no, search=yes, ai-input=yes, use=reference

Sitemap: ${site}/sitemap.xml
Sitemap: ${site}/video-sitemap.xml
`;
  return new Response(body, {
    headers: {
      'Content-Type': 'text/plain; charset=utf-8',
      'Cache-Control': 'public, max-age=86400',
    },
  });
};
