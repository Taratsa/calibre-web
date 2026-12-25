interface Torrent {
  name: string;
  created: string;
  infohash: string;
  magnet: string;
  torrent_file: string;
  bytes: number;
  files: number;
  pieces: number;
  piece_length: number;
}

export interface Account {
  name: string;
  instance: string;
  locale: string;
  edit: boolean;
  admin: boolean;
  dashboard?: {
    csrf: string;
    upload_formats: string;
    workers: number;
    max_workers: number;
    users: { id: number; name: string; email: string; downloads: number; role: number }[];
    torrent: { entry: Torrent; state: string } | null;
    pending_changes?: number;
    open_reports?: number;
  };
}

// Never derive the server-side destination from Host, or forward the cookie across a redirect.
export async function dashboard(request: Request, next = '/admin/view'): Promise<Account | Response> {
  const headers = new Headers();
  for (const key of ['cookie', 'accept-language']) {
    const value = request.headers.get(key);
    if (value) headers.set(key, value);
  }
  try {
    const url = new URL('/api/admin/dashboard', process.env.BACKEND_URL || 'http://127.0.0.1:8084');
    const reply = await fetch(url, { headers, redirect: 'manual', cache: 'no-store' });
    if (reply.status === 401) {
      return new Response(null, { status: 303, headers: { Location: `/login?next=${encodeURIComponent(next)}` } });
    }
    if (reply.ok) {
      const account: Account = await reply.json();
      if (typeof account.admin === 'boolean' && account.admin === Boolean(account.dashboard)) return account;
    }
  } catch (error) {
    console.error('[admin] dashboard unavailable', error);
  }
  return new Response('Administration unavailable', { status: 503 });
}
