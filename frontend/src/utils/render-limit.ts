// Separate budgets keep slow reader requests from starving search. `limit` renders run at once; up to `queue` more
// requests wait at most `waitMs` for a slot, and everything beyond that is refused at once.
export function renderLimit(limit: number, { queue = 0, waitMs = 0 } = {}) {
  let active = 0;
  // Grant callbacks in arrival order (a Set iterates in insertion order).
  const waiting = new Set<() => void>();
  // A freed slot goes straight to the oldest waiter, so `active` stays at the limit and newcomers cannot jump ahead.
  const release = () => {
    const [grant] = waiting;
    if (grant) grant();
    else active--;
  };
  const acquire = (signal: AbortSignal): boolean | Promise<boolean> => {
    if (signal.aborted) return false;
    if (active < limit) {
      active++;
      return true;
    }
    if (waiting.size >= queue) return false;
    return new Promise<boolean>((resolve) => {
      const settle = (granted: boolean) => {
        waiting.delete(grant);
        clearTimeout(timer);
        signal.removeEventListener('abort', refuse);
        resolve(granted);
      };
      const grant = () => settle(true);
      const refuse = () => settle(false);
      const timer = setTimeout(refuse, waitMs);
      signal.addEventListener('abort', refuse, { once: true });
      waiting.add(grant);
    });
  };
  const busy = () =>
    new Response('Server sibuk. Silakan coba lagi.', {
      status: 503,
      headers: { 'Cache-Control': 'no-store', 'Cloudflare-CDN-Cache-Control': 'no-store', 'Retry-After': '2' },
    });
  return async (signal: AbortSignal, next: () => Promise<Response>): Promise<Response> => {
    if (!(await acquire(signal))) return busy();
    let streaming = false;
    try {
      // The client can leave between the grant and this turn.
      if (signal.aborted) return busy();
      const response = await next();
      if (!response.body) return response;
      // next() can resolve at the first chunk. Forward backpressure and disconnects until rendering ends.
      const { readable, writable } = new TransformStream<Uint8Array, Uint8Array>();
      const output = new Response(readable, response);
      // pipeTo propagates source errors to the readable side, and downstream cancellation to the source.
      void response.body.pipeTo(writable, { signal }).then(release, release);
      streaming = true;
      return output;
    } finally {
      if (!streaming) release();
    }
  };
}
