import { adminJson } from './admin-json';

export interface AgentKey {
  id: number;
  name: string;
  created_by: number | null;
  created_by_name: string | null;
  created_at: string;
  last_used_at: string | null;
  revoked_at: string | null;
  active: boolean;
}

export interface AgentAccess {
  keys: AgentKey[];
  max_active: number;
  env_token: boolean;
}

export function agentAccess(request: Request): Promise<AgentAccess | Response> {
  return adminJson(request, '/api/admin/agent-access', (data): data is AgentAccess => {
    const value = data as AgentAccess | null;
    return !!value && Array.isArray(value.keys) && typeof value.max_active === 'number';
  });
}
