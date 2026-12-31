// Separate budgets keep slow reader requests from starving search. Never queue another SSR context.
export function renderLimit(limit: number) {
  let active = 0;
  return async (signal: AbortSignal, next: () => Promise<Response>): Promise<Response> => {
    if (signal.aborted || active >= limit) {
      return new Response('Server sibuk. Silakan coba lagi.', {
        status: 503,
        headers: { 'Cache-Control': 'no-store', 'Cloudflare-CDN-Cache-Control': 'no-store', 'Retry-After': '2' },
      });
    }
    active++;
    let streaming = false;
    try {
      const response = await next();
      if (!response.body) return response;
      // next() can resolve at the first chunk. Forward backpressure and disconnects until rendering ends.
      const { readable, writable } = new TransformStream<Uint8Array, Uint8Array>();
      const output = new Response(readable, response);
      const release = () => { active--; };
      // pipeTo propagates source errors to the readable side, and downstream cancellation to the source.
      void response.body.pipeTo(writable, { signal }).then(release, release);
      streaming = true;
      return output;
    } finally {
      if (!streaming) active--;
    }
  };
}
