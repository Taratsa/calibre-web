// Server-side fetch of a session-authenticated JSON endpoint on the Rust backend (the `/api/admin/...` pages read).
// Forwards only the session cookie and language; never derive the destination from Host or follow a redirect with the
// cookie. Returns 401 as a login redirect and 403/503 as plain responses, so callers can `return` the result directly.
export async function adminJson<T>(
  request: Request,
  path: string,
  validate: (data: unknown) => data is T,
): Promise<T | Response> {
  const headers = new Headers();
  for (const key of ['cookie', 'accept-language']) {
    const value = request.headers.get(key);
    if (value) headers.set(key, value);
  }
  try {
    const url = new URL(path, process.env.BACKEND_URL || 'http://127.0.0.1:8084');
    const reply = await fetch(url, { headers, redirect: 'manual', cache: 'no-store' });
    if (reply.status === 401) {
      const page = path.replace(/^\/api/, '');
      return new Response(null, { status: 303, headers: { Location: `/login?next=${encodeURIComponent(page)}` } });
    }
    if (reply.status === 403) return new Response('Only administrators can use this page.', { status: 403 });
    if (reply.ok) {
      const data: unknown = await reply.json();
      if (validate(data)) return data;
    }
  } catch (error) {
    console.error('[admin] JSON unavailable', path, error);
  }
  return new Response('Administration unavailable', { status: 503 });
}
