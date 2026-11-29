import { authFetch } from "./session";
import type { Catalog, ChatMessage, FlowGraph, FlowRecord, Folder } from "./types";

export class ApiError extends Error {
  constructor(public status: number, message: string) {
    super(message);
  }
}

async function errorOf(res: Response): Promise<ApiError> {
  let detail = res.statusText || `HTTP ${res.status}`;
  try {
    const j = await res.json();
    const d = j?.detail ?? j?.message ?? j;
    detail = typeof d === "string" ? d : JSON.stringify(d);
  } catch {
    /* no body */
  }
  return new ApiError(res.status, detail);
}

export async function request<T>(path: string, init: RequestInit & { json?: unknown } = {}): Promise<T> {
  const headers = new Headers(init.headers);
  let body = init.body;
  if (init.json !== undefined) {
    headers.set("content-type", "application/json");
    body = JSON.stringify(init.json);
  }
  const res = await authFetch(path, { ...init, headers, body });
  if (!res.ok) throw await errorOf(res);
  if (res.status === 204) return undefined as T;
  const text = await res.text();
  return (text ? JSON.parse(text) : undefined) as T;
}

const J = (method: string, json?: unknown, headers?: Record<string, string>): RequestInit & { json?: unknown } => ({ method, json, headers });

// ---------------------------------------------------------------- catalog / flows / projects
export const getCatalog = () => request<Catalog>("/api/v1/all");
export interface ServerConfigInfo {
  auth_enabled?: boolean;
  auto_login?: boolean;
  enable_signup?: boolean;
  hide_logout_button?: boolean;
  max_file_size_upload?: number;
}
export const getConfig = () => request<ServerConfigInfo>("/api/v1/config");

// ---------------------------------------------------------------- auth / users
export interface User {
  id: string;
  username: string;
  profile_image: string | null;
  is_active: boolean;
  is_superuser: boolean;
  create_at: string;
  updated_at: string;
  last_login_at: string | null;
  optins?: unknown;
}

/** `POST /api/v1/login` (OAuth2 password form). The server sets the session cookies. */
export async function login(username: string, password: string): Promise<void> {
  const body = new URLSearchParams({ username, password });
  await request<unknown>("/api/v1/login", { method: "POST", body, headers: { "content-type": "application/x-www-form-urlencoded" } });
}
export const autoLogin = () => request<unknown>("/api/v1/auto_login");
export const logout = () => request<unknown>("/api/v1/logout", J("POST"));
export const getSession = () => request<{ authenticated: boolean; user: User | null }>("/api/v1/session");
export const whoami = () => request<User>("/api/v1/users/whoami");
export const signUp = (username: string, password: string) => request<User>("/api/v1/users/", J("POST", { username, password }));

export interface UserPage {
  total_count: number;
  users: User[];
}
export const listUsers = (skip: number, limit: number, search: string) => {
  const q = new URLSearchParams({ skip: String(skip), limit: String(limit) });
  if (search) q.set("search", search);
  return request<UserPage>(`/api/v1/users/?${q}`);
};
export const createUser = (b: { username: string; password: string; is_active?: boolean; is_superuser?: boolean }) => request<User>("/api/v1/users/", J("POST", b));
export const updateUser = (id: string, b: Partial<Pick<User, "username" | "profile_image" | "is_active" | "is_superuser">> & { password?: string }) =>
  request<User>(`/api/v1/users/${id}`, J("PATCH", b));
export const deleteUser = (id: string) => request<unknown>(`/api/v1/users/${id}`, J("DELETE"));
export const resetPassword = (id: string, current_password: string, password: string) =>
  request<User>(`/api/v1/users/${id}/reset-password`, J("PATCH", { current_password, password }));

export const listFlows = (folderId?: string | null) => {
  const q = new URLSearchParams({ header_flows: "true", get_all: "true" });
  if (folderId) q.set("folder_id", folderId);
  return request<FlowRecord[]>(`/api/v1/flows/?${q}`);
};
export const getFlow = (id: string) => request<FlowRecord>(`/api/v1/flows/${id}`);
export const createFlow = (body: Partial<FlowRecord> & { name: string }) => request<FlowRecord>("/api/v1/flows/", J("POST", body));
export const patchFlow = (id: string, body: Record<string, unknown>, versionToken?: string) =>
  request<FlowRecord>(`/api/v1/flows/${id}`, J("PATCH", body, versionToken ? { "If-Match": versionToken } : undefined));
export const deleteFlow = (id: string) => request<unknown>(`/api/v1/flows/${id}`, J("DELETE"));

export async function uploadFlows(file: File, folderId?: string | null): Promise<FlowRecord[]> {
  const fd = new FormData();
  fd.append("file", file);
  const q = folderId ? `?folder_id=${encodeURIComponent(folderId)}` : "";
  return request<FlowRecord[]>(`/api/v1/flows/upload/${q}`, { method: "POST", body: fd });
}

/** Export one flow as its JSON document (several flows download as a ZIP from the server). */
export const downloadFlows = (ids: string[]) => request<unknown>("/api/v1/flows/download/", J("POST", ids));

export const listFolders = () => request<Folder[]>("/api/v1/projects/");
export const createFolder = (name: string) => request<Folder>("/api/v1/projects/", J("POST", { name }));
export const renameFolder = (id: string, name: string) => request<Folder>(`/api/v1/projects/${id}`, J("PATCH", { name }));
export const deleteFolder = (id: string) => request<unknown>(`/api/v1/projects/${id}`, J("DELETE"));

// ---------------------------------------------------------------- build
export const startBuild = (flowId: string, body: { inputs?: Record<string, unknown>; data?: FlowGraph }, q: Record<string, string> = {}) => {
  const qs = new URLSearchParams(q).toString();
  return request<{ job_id: string }>(`/api/v1/build/${flowId}/flow${qs ? `?${qs}` : ""}`, J("POST", body));
};
export const cancelBuild = (jobId: string) => request<{ success: boolean; message: string }>(`/api/v1/build/${jobId}/cancel`, J("POST"));

// ---------------------------------------------------------------- monitor
export const listSessions = (flowId: string) => request<string[]>(`/api/v1/monitor/messages/sessions?flow_id=${flowId}`);
export const listMessages = (flowId: string, sessionId: string) =>
  request<ChatMessage[]>(`/api/v1/monitor/messages?flow_id=${flowId}&session_id=${encodeURIComponent(sessionId)}&order_by=timestamp`);
export const deleteSession = (sessionId: string) => request<unknown>(`/api/v1/monitor/messages/session/${encodeURIComponent(sessionId)}`, J("DELETE"));

// ---------------------------------------------------------------- shareable (public) playground
/** `GET /flows/public_flow/{id}`: a PUBLIC flow without owner fields or secret values (404 otherwise). */
export interface PublicFlow {
  id: string;
  name: string;
  description?: string | null;
  data?: FlowGraph | null;
  access_type?: string;
  public_access?: { can_read: boolean; can_execute: boolean };
  [k: string]: unknown;
}
export const getPublicFlow = (id: string) => request<PublicFlow>(`/api/v1/flows/public_flow/${encodeURIComponent(id)}`);
/** Make a flow PUBLIC (shareable playground) or PRIVATE again. */
export const setFlowAccess = (id: string, access: "PUBLIC" | "PRIVATE") => request<FlowRecord>(`/api/v1/flows/${id}`, J("PATCH", { access_type: access }));
/** Start an anonymous build of the stored graph; the server sets the `client_id` cookie on first use and
 * namespaces `session` by it. */
export const startPublicBuild = (flowId: string, inputValue: string, session: string) =>
  request<{ job_id: string }>(`/api/v1/build_public_tmp/${encodeURIComponent(flowId)}/flow`, J("POST", { inputs: { input_value: inputValue, session } }));
export const publicBuildEventsUrl = (jobId: string) => `/api/v1/build_public_tmp/${encodeURIComponent(jobId)}/events`;

/** A shared-messages call made before this browser has a `client_id` cookie answers 404: nothing yet. */
async function emptyWhenUnknown<T>(p: Promise<T>, empty: T): Promise<T> {
  try {
    return await p;
  } catch (e) {
    if (e instanceof ApiError && e.status === 404) return empty;
    throw e;
  }
}
export const listSharedSessions = (flowId: string) =>
  emptyWhenUnknown(request<string[]>(`/api/v1/monitor/messages/shared/sessions?flow_id=${encodeURIComponent(flowId)}`), []);
export const listSharedMessages = (flowId: string, sessionId: string) =>
  emptyWhenUnknown(
    request<ChatMessage[]>(`/api/v1/monitor/messages/shared?flow_id=${encodeURIComponent(flowId)}&session_id=${encodeURIComponent(sessionId)}`),
    [],
  );
export const deleteSharedSession = (flowId: string, sessionId: string) =>
  request<unknown>(`/api/v1/monitor/messages/shared/session/${encodeURIComponent(sessionId)}?flow_id=${encodeURIComponent(flowId)}`, J("DELETE"));

// ---------------------------------------------------------------- variables / keys / files
export interface Variable {
  id: string;
  name: string;
  type: "Credential" | "Generic";
  value: string | null;
  has_value?: boolean;
  default_fields?: string[];
  created_at?: string;
  updated_at?: string;
}
export const listVariables = () => request<Variable[]>("/api/v1/variables/");
export const createVariable = (b: { name: string; value: string; type: string }) => request<Variable>("/api/v1/variables/", J("POST", b));
export const updateVariable = (id: string, b: { name?: string; value?: string }) => request<Variable>(`/api/v1/variables/${id}`, J("PATCH", b));
export const deleteVariable = (id: string) => request<unknown>(`/api/v1/variables/${id}`, J("DELETE"));

export interface ApiKeyRow {
  id: string;
  name: string;
  api_key: string;
  last_used_at?: string | null;
  total_uses?: number;
  created_at?: string;
  is_active?: boolean;
}
export const listApiKeys = () => request<{ total_count: number; api_keys: ApiKeyRow[] }>("/api/v1/api_key/");
export const createApiKey = (name: string) => request<ApiKeyRow>("/api/v1/api_key/", J("POST", { name }));
export const deleteApiKey = (id: string) => request<unknown>(`/api/v1/api_key/${id}`, J("DELETE"));

export interface FileRow {
  id: string;
  name: string;
  path?: string;
  size: number;
  created_at?: string;
}
export const listFiles = () => request<FileRow[]>("/api/v2/files");
export async function uploadFile(file: File): Promise<FileRow> {
  const fd = new FormData();
  fd.append("file", file);
  return request<FileRow>("/api/v2/files", { method: "POST", body: fd });
}
export async function uploadFlowFile(flowId: string, file: File): Promise<{ file_path: string }> {
  const fd = new FormData();
  fd.append("file", file);
  return request<{ file_path: string }>(`/api/v1/files/upload/${flowId}`, { method: "POST", body: fd });
}
export const deleteFile = (id: string) => request<unknown>(`/api/v2/files/${id}`, J("DELETE"));

/** Trigger a browser download of JSON text. */
export function saveJson(filename: string, value: unknown): void {
  const blob = new Blob([JSON.stringify(value, null, 2)], { type: "application/json" });
  const a = document.createElement("a");
  a.href = URL.createObjectURL(blob);
  a.download = filename;
  a.click();
  setTimeout(() => URL.revokeObjectURL(a.href), 1000);
}

// ---------------------------------------------------------------- v2 workflows / human input
export const resumeJob = (jobId: string, requestId: string, actionId: string) =>
  request<{ job_id: string; status: string; message: string }>(`/api/v2/workflows/${jobId}/resume`, J("POST", { request_id: requestId, decision: { action_id: actionId } }));
export interface PendingRequest {
  job_id: string;
  flow_id: string;
  session_id: string | null;
  request_id: string;
  kind: string;
  prompt: string;
  options: { action_id: string; label: string }[];
  allowed_decisions: string[];
}
export const listPending = (flowId: string) => request<PendingRequest[]>(`/api/v2/workflows/pending?flow_id=${encodeURIComponent(flowId)}`);

// ---------------------------------------------------------------- files (batch)
export async function downloadFilesZip(ids: string[]): Promise<void> {
  const res = await authFetch("/api/v2/files/batch/", { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(ids) });
  if (!res.ok) throw await errorOf(res);
  const blob = await res.blob();
  const a = document.createElement("a");
  a.href = URL.createObjectURL(blob);
  a.download = "files.zip";
  a.click();
  setTimeout(() => URL.revokeObjectURL(a.href), 1000);
}
export const deleteFiles = (ids: string[]) => request<unknown>("/api/v2/files/batch/", J("DELETE", ids));

// ---------------------------------------------------------------- MCP servers
export interface McpServerRow {
  name: string;
  mode: string | null;
  toolsCount: number | null;
  error?: string;
}
export const listMcpServers = (counts: boolean) => request<McpServerRow[]>(`/api/v2/mcp/servers?action_count=${counts}`);
export const getMcpServer = (name: string) => request<Record<string, unknown>>(`/api/v2/mcp/servers/${encodeURIComponent(name)}`);
export const addMcpServer = (name: string, config: Record<string, unknown>) => request<Record<string, unknown>>(`/api/v2/mcp/servers/${encodeURIComponent(name)}`, J("POST", config));
export const patchMcpServer = (name: string, config: Record<string, unknown>) => request<Record<string, unknown>>(`/api/v2/mcp/servers/${encodeURIComponent(name)}`, J("PATCH", config));
export const deleteMcpServer = (name: string) => request<unknown>(`/api/v2/mcp/servers/${encodeURIComponent(name)}`, J("DELETE"));

// ---------------------------------------------------------------- knowledge bases
export interface KnowledgeBase {
  id: string;
  name: string;
  embedding_provider: string;
  embedding_model: string;
  chunks: number;
  words: number;
  characters: number;
  size: number;
  chunk_size: number;
  chunk_overlap: number;
  status: string;
  failure_reason: string | null;
  last_job_id: string | null;
  source_types: string[];
}
export interface IngestionRun {
  id: string;
  status: string;
  total_items: number;
  succeeded: number;
  failed: number;
  chunks_created: number;
  started_at: string;
  finished_at: string | null;
  error_message: string | null;
}
export interface ChunkPage {
  chunks: { id: string; content: string; char_count: number; metadata: Record<string, unknown> }[];
  total: number;
  page: number;
  limit: number;
  total_pages: number;
}
export const listKnowledgeBases = () => request<KnowledgeBase[]>("/api/v1/knowledge_bases");
export const createKnowledgeBase = (b: { name: string; embedding_provider: string; embedding_model: string; chunk_size?: number; chunk_overlap?: number }) =>
  request<KnowledgeBase>("/api/v1/knowledge_bases", J("POST", b));
export const deleteKnowledgeBase = (name: string) => request<unknown>(`/api/v1/knowledge_bases/${encodeURIComponent(name)}`, J("DELETE"));
export const listKbRuns = (name: string) => request<IngestionRun[]>(`/api/v1/knowledge_bases/${encodeURIComponent(name)}/runs`);
export const listKbChunks = (name: string, page: number, search: string) =>
  request<ChunkPage>(`/api/v1/knowledge_bases/${encodeURIComponent(name)}/chunks?page=${page}&limit=20&search=${encodeURIComponent(search)}`);
export async function ingestFiles(name: string, files: File[]): Promise<{ job_id: string }> {
  const fd = new FormData();
  for (const f of files) fd.append("files", f);
  return request<{ job_id: string }>(`/api/v1/knowledge_bases/${encodeURIComponent(name)}/ingest`, { method: "POST", body: fd });
}

// ---------------------------------------------------------------- memories
export interface MemoryBase {
  id: string;
  name: string;
  flow_id: string;
  threshold: number;
  auto_capture: boolean;
  embedding_provider: string;
  embedding_model: string;
  kb_name: string;
  created_at: string;
}
export interface MemorySession {
  session_id: string;
  total_processed: number;
  pending_count: number;
  last_sync_at: string | null;
}
interface Page<T> {
  items: T[];
  total: number;
}
export const listMemories = (flowId: string) => request<Page<MemoryBase>>(`/api/v1/memories?flow_id=${encodeURIComponent(flowId)}`).then((p) => p.items);
export const createMemory = (b: { name: string; flow_id: string; threshold: number; auto_capture: boolean; embedding_provider: string; embedding_model: string }) =>
  request<MemoryBase>("/api/v1/memories", J("POST", b));
export const patchMemory = (id: string, b: { threshold?: number; auto_capture?: boolean; name?: string }) => request<MemoryBase>(`/api/v1/memories/${id}`, J("PATCH", b));
export const deleteMemory = (id: string) => request<unknown>(`/api/v1/memories/${id}`, J("DELETE"));
export const flushMemory = (id: string) => request<{ job_id: string | null; messages_ingested: number }>(`/api/v1/memories/${id}/flush`, J("POST"));
export const listMemorySessions = (id: string) => request<Page<MemorySession>>(`/api/v1/memories/${id}/sessions`).then((p) => p.items);

// ---------------------------------------------------------------- versions
export interface FlowVersion {
  id: string;
  version_number: number;
  description: string | null;
  created_at: string;
}
export const listVersions = (flowId: string) => request<{ entries: FlowVersion[] }>(`/api/v1/flows/${flowId}/versions/`).then((r) => r.entries);
export const createVersion = (flowId: string, description: string) => request<FlowVersion>(`/api/v1/flows/${flowId}/versions/`, J("POST", { description }));
export const activateVersion = (flowId: string, versionId: string, saveDraft: boolean) =>
  request<unknown>(`/api/v1/flows/${flowId}/versions/${versionId}/activate?save_draft=${saveDraft}`, J("POST"));
export const deleteVersion = (flowId: string, versionId: string) => request<unknown>(`/api/v1/flows/${flowId}/versions/${versionId}`, J("DELETE"));

// ---------------------------------------------------------------- traces
export interface TraceSummary {
  id: string;
  name: string;
  status: string;
  startTime: string;
  totalLatencyMs: number;
  totalTokens: number;
  sessionId: string;
  flowId?: string;
  output: { text?: string } | null;
}
export interface Span {
  id: string;
  name: string;
  type: string;
  status: string;
  latencyMs: number;
  error: string | null;
}
export const listTraces = (flowId: string) => request<{ traces: TraceSummary[]; total: number }>(`/api/v1/monitor/traces?flow_id=${flowId}`);
export const getTrace = (id: string) => request<TraceSummary & { spans: Span[] }>(`/api/v1/monitor/traces/${id}`);

// ---------------------------------------------------------------- home: templates and run stats
/** Starter flows from the server's `--starters-dir` (empty when none is configured). */
export const listStarters = () => request<Array<{ name: string; description?: string | null; data?: FlowGraph; icon?: string | null; tags?: string[] }>>("/api/v1/starter-projects/");
/** The latest traced runs across the user's flows (newest first, at most 200 per page). */
export const recentTraces = (size = 200) => request<{ traces: TraceSummary[]; total: number }>(`/api/v1/monitor/traces?size=${size}`);
