export interface AgentProposal {
  id: number;
  book_id: number;
  book_title: string;
  changes: Record<string, unknown>;
  current: Record<string, unknown> | null;
  note: string;
  status: string;
  created_at: string;
  decided_by: number | null;
  decided_by_name: string | null;
  decided_at: string | null;
  applied_at: string | null;
  error: string | null;
}

export interface AgentChangeList {
  pending: AgentProposal[];
  recent: AgentProposal[];
  pending_count: number;
}

// Same origin-free server-side fetch as `dashboard()`: forward only the session cookie and language to the backend,
// never derive the destination from Host or follow a redirect with the cookie.
export async function agentChanges(request: Request): Promise<AgentChangeList | Response> {
  const headers = new Headers();
  for (const key of ['cookie', 'accept-language']) {
    const value = request.headers.get(key);
    if (value) headers.set(key, value);
  }
  try {
    const url = new URL('/api/admin/agent-changes', process.env.BACKEND_URL || 'http://127.0.0.1:8084');
    const reply = await fetch(url, { headers, redirect: 'manual', cache: 'no-store' });
    if (reply.status === 401) {
      return new Response(null, { status: 303, headers: { Location: '/login?next=%2Fadmin%2Fagent-changes' } });
    }
    if (reply.status === 403) return new Response('Only administrators can review agent changes.', { status: 403 });
    if (reply.ok) {
      const data: AgentChangeList = await reply.json();
      if (Array.isArray(data.pending) && Array.isArray(data.recent)) return data;
    }
  } catch (error) {
    console.error('[admin] agent changes unavailable', error);
  }
  return new Response('Administration unavailable', { status: 503 });
}
