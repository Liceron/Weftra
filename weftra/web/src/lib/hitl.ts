/** Human-in-the-loop cards of the playground (`human_input_required` events and stored card messages). */

import type { WireEvent } from "./stream";

export interface HitlOption {
  action_id: string;
  label: string;
}

export interface HitlCard {
  request_id: string;
  job_id: string | null;
  kind: string;
  prompt: string;
  options: HitlOption[];
  allowed_decisions: string[];
  /** The chosen action once answered. */
  submitted_action?: string | null;
  /** The run was stopped before an answer. */
  superseded?: boolean;
  /** An answer is being sent. */
  pending?: boolean;
}

type AnyRecord = Record<string, unknown>;

function toCard(c: AnyRecord, jobId: string | null): HitlCard | null {
  const request_id = typeof c.request_id === "string" ? c.request_id : "";
  if (!request_id) return null;
  const options = Array.isArray(c.options) ? (c.options as AnyRecord[]).filter((o) => typeof o?.action_id === "string").map((o) => ({ action_id: String(o.action_id), label: String(o.label ?? o.action_id) })) : [];
  return {
    request_id,
    job_id: typeof c.job_id === "string" ? c.job_id : jobId,
    kind: typeof c.kind === "string" ? c.kind : "node_input",
    prompt: typeof c.prompt === "string" ? c.prompt : "",
    options,
    allowed_decisions: Array.isArray(c.allowed_decisions) ? (c.allowed_decisions as unknown[]).map(String) : options.map((o) => o.action_id),
    submitted_action: typeof c.submitted_action === "string" ? c.submitted_action : null,
    superseded: c.superseded === true,
  };
}

/** The card of a `human_input_required` stream event (`jobId` from the stream's `x-job-id`). */
export function cardFromEvent(ev: WireEvent, jobId: string | null): HitlCard | null {
  if (ev.event !== "human_input_required" || !ev.data || typeof ev.data !== "object") return null;
  return toCard(ev.data as AnyRecord, jobId);
}

/** Cards stored in a message's `content_blocks` (category `human_input`). */
export function cardsFromMessage(m: { category?: string | null; content_blocks?: unknown }): HitlCard[] {
  if (m.category !== "human_input" || !Array.isArray(m.content_blocks)) return [];
  const out: HitlCard[] = [];
  for (const b of m.content_blocks as AnyRecord[]) {
    for (const c of (Array.isArray(b?.contents) ? b.contents : []) as AnyRecord[]) {
      if (c?.type !== "human_input") continue;
      const card = toCard(c, null);
      if (card) out.push(card);
    }
  }
  return out;
}

/** Add or replace (by request id) a card; answered state is kept when the same request arrives again. */
export function upsertCard(cards: HitlCard[], card: HitlCard): HitlCard[] {
  const i = cards.findIndex((c) => c.request_id === card.request_id);
  if (i < 0) return [...cards, card];
  const prev = cards[i];
  const merged: HitlCard = { ...card, submitted_action: card.submitted_action ?? prev.submitted_action, superseded: card.superseded || prev.superseded, pending: prev.pending };
  return cards.map((c, j) => (j === i ? merged : c));
}

/** Mark a card as being answered with `action`. */
export function markPending(cards: HitlCard[], requestId: string, action: string): HitlCard[] {
  return cards.map((c) => (c.request_id === requestId ? { ...c, pending: true, submitted_action: action } : c));
}

/** The answer failed: the card is interactive again. */
export function markFailed(cards: HitlCard[], requestId: string): HitlCard[] {
  return cards.map((c) => (c.request_id === requestId ? { ...c, pending: false, submitted_action: null } : c));
}

/** The answer was accepted. */
export function markAnswered(cards: HitlCard[], requestId: string): HitlCard[] {
  return cards.map((c) => (c.request_id === requestId ? { ...c, pending: false } : c));
}

/** A card still waiting for a decision. */
export const isOpen = (c: HitlCard) => !c.submitted_action && !c.superseded && !!c.job_id;
