import { adminJson } from './admin-json';

export interface AgentProposal {
  id: number;
  book_id: number;
  book_title: string;
  changes: Record<string, unknown> & {
    clipping?: {
      title: string;
      body: string;
      status?: 'draft' | 'published';
      publication?: string;
      date?: string;
      page?: string;
      authors?: string[];
      tags?: string[];
      source_url?: string;
    };
    replacement?: {
      format: 'PDF' | 'EPUB';
      size: number;
      sha256: string;
      previous_size: number;
      previous_sha256: string;
    };
  };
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
  /** Id of the newest pending proposal: the limit for bulk file replacement on all pages. */
  latest_pending?: number;
  page?: number;
  per_page?: number;
  pages?: number;
}

export function agentChanges(request: Request, page = 1): Promise<AgentChangeList | Response> {
  const query = page > 1 ? `?page=${page}` : '';
  return adminJson(request, `/api/admin/agent-changes${query}`, (data): data is AgentChangeList => {
    const value = data as AgentChangeList | null;
    return !!value && Array.isArray(value.pending) && Array.isArray(value.recent);
  });
}
