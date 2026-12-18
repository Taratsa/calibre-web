/** Responses shared by the cover-less OG card routes (home page and the entity pages). */
export function cardResponse(image: Buffer): Response {
  return new Response(new Uint8Array(image), {
    headers: {
      'Content-Type': 'image/png',
      'Content-Length': String(image.byteLength),
      'Cache-Control': 'public, max-age=86400, stale-while-revalidate=604800',
      'Cloudflare-CDN-Cache-Control': 'public, max-age=86400',
    },
  });
}

export function cardFailure(what: string, error: unknown): Response {
  console.error(`Failed to generate ${what} OG image`, error);
  return new Response('Unable to generate image', {
    status: 503,
    headers: { 'Content-Type': 'text/plain; charset=utf-8', 'Cache-Control': 'no-store' },
  });
}

export const notFound = (): Response => new Response(null, { status: 404 });
