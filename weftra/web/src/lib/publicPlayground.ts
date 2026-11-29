/**
 * Shareable public playground: links, and folding anonymous build events (`/build_public_tmp/{job}/events`,
 * NDJSON) and stored shared messages into chat rows.
 */

import { ApiError } from "./api";
import { reduceChatEvent, type ChatMsg } from "./buildEvents";
import type { WireEvent } from "./stream";
import type { ChatMessage } from "./types";

/** Client route of the public playground of a flow. */
export const publicPlaygroundPath = (flowId: string) => `/playground/${encodeURIComponent(flowId)}`;

/** Absolute link to share (`origin` is `window.location.origin` in the app). */
export const publicPlaygroundUrl = (origin: string, flowId: string) => `${origin.replace(/\/+$/, "")}${publicPlaygroundPath(flowId)}`;

/** A chat row of the public page. `notice` rows are status lines (errors, input requests), not messages. */
export type PublicRow = ChatMsg & { notice?: boolean };

const notice = (id: string, text: string, error: boolean): PublicRow => ({ id, sender: "Machine", sender_name: error ? "Error" : "Notice", text, state: "complete", error, notice: true });

function eventErrorText(d: unknown): string {
  if (typeof d === "string") return d;
  const o = (d ?? {}) as Record<string, unknown>;
  const t = o.text ?? o.error ?? o.message;
  return typeof t === "string" && t ? t : JSON.stringify(d);
}

/** The error message of a failed vertex (`end_vertex` with `valid: false`), if any. */
function vertexError(d: Record<string, unknown>): string | null {
  const b = d.build_data as Record<string, unknown> | undefined;
  if (!b || b.valid !== false) return null;
  const outputs = (b.data as { outputs?: Record<string, { message?: { errorMessage?: string } }> } | undefined)?.outputs;
  const first = outputs ? Object.values(outputs)[0] : undefined;
  const msg = first?.message?.errorMessage ?? (typeof b.params === "string" ? b.params : "");
  return msg || "A component failed.";
}

/** An error notice is shown once, however many events report the same failure. */
function addNotice(rows: PublicRow[], row: PublicRow): PublicRow[] {
  return rows.some((r) => r.error && r.text === row.text) ? rows : [...rows, row];
}

/**
 * Fold one build event into the chat: messages (`add_message` / `token` / `remove_message`), failures
 * (`error`, failed `end_vertex`, each failure shown once), and input requests, which an anonymous visitor
 * cannot answer.
 */
export function reducePublicEvent(rows: PublicRow[], ev: WireEvent): PublicRow[] {
  const d = (ev.data ?? {}) as Record<string, unknown>;
  switch (ev.event) {
    case "add_message":
    case "token":
    case "remove_message":
      return reduceChatEvent(rows, ev) as PublicRow[];
    case "error":
      return addNotice(rows, notice(`err-${rows.length}`, eventErrorText(ev.data), true));
    case "end_vertex": {
      const msg = vertexError(d);
      return msg ? addNotice(rows, notice(`err-${rows.length}`, msg, true)) : rows;
    }
    case "human_input_required": {
      const id = `hitl-${String(d.request_id ?? rows.length)}`;
      if (rows.some((r) => r.id === id)) return rows;
      const prompt = typeof d.prompt === "string" && d.prompt ? ` (${d.prompt})` : "";
      return [...rows, notice(id, `The flow is waiting for a decision${prompt}, which only its owner can give. This run stops here.`, false)];
    }
    default:
      return rows;
  }
}

/** Rows of stored shared messages (`/monitor/messages/shared`). */
export function rowsFromStored(messages: ChatMessage[]): PublicRow[] {
  return messages.map((m) => ({ id: m.id, sender: m.sender, sender_name: m.sender_name, text: m.text, state: "complete", error: !!m.error }));
}

/** Finish a run: partial (streaming) rows become complete. */
export const settleRows = (rows: PublicRow[]): PublicRow[] => rows.map((r) => (r.state === "partial" ? { ...r, state: "complete" } : r));

/** What a visitor is told when a run cannot start. */
export function startErrorText(e: unknown): string {
  if (e instanceof ApiError) {
    if (e.status === 429) return "Too many messages in a short time. Wait a minute and try again.";
    if (e.status === 403 || e.status === 404) return "This flow is no longer shared.";
  }
  return `The run failed: ${e instanceof Error ? e.message : String(e)}`;
}

/** A fresh session name for "New chat". */
export const newPublicSession = () => `chat-${Math.random().toString(36).slice(2, 8)}`;
