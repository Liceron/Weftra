import type { WireEvent } from "./stream";

export type BuildStatus = "TO_BUILD" | "BUILDING" | "BUILT" | "ERROR" | "INACTIVE";

export interface NodeBuild {
  status: BuildStatus;
  /** error text when status is ERROR */
  error?: string;
  /** `build_data.data` (outputs, logs, results, duration) once finished */
  data?: {
    outputs?: Record<string, { message: unknown; type: string }>;
    logs?: Record<string, unknown>;
    results?: Record<string, unknown>;
    duration?: string | null;
    [k: string]: unknown;
  };
  params?: string;
  /** Server end time of the component (`build_data.timestamp`, ms since epoch). */
  endedAt?: number;
}

export interface BuildState {
  running: boolean;
  finished: boolean;
  nodes: Record<string, NodeBuild>;
  errors: string[];
  duration?: number;
  log: string[];
}

export const initialBuildState = (): BuildState => ({ running: false, finished: false, nodes: {}, errors: [], log: [] });

const setStatus = (s: BuildState, id: string, patch: Partial<NodeBuild>): BuildState => ({
  ...s,
  nodes: { ...s.nodes, [id]: { ...(s.nodes[id] ?? { status: "TO_BUILD" as BuildStatus }), ...patch } },
});

function errorText(data: any): string { // eslint-disable-line @typescript-eslint/no-explicit-any
  if (!data) return "unknown error";
  if (typeof data === "string") return data;
  return data.text ?? data.message ?? data.error ?? JSON.stringify(data);
}

/** Pure reducer folding one v1 build event into the build state. */
export function reduceBuildEvent(s: BuildState, ev: WireEvent): BuildState {
  const d = ev.data ?? {};
  switch (ev.event) {
    case "vertices_sorted": {
      let next: BuildState = { ...s, running: true, finished: false, errors: [], nodes: {} };
      for (const id of (d.to_run ?? d.ids ?? []) as string[]) next = setStatus(next, id, { status: "TO_BUILD" });
      return next;
    }
    case "build_start":
      if (d.id) return setStatus({ ...s, running: true }, d.id, { status: "BUILDING", error: undefined });
      return { ...s, running: true };
    case "end_vertex": {
      const b = d.build_data;
      if (!b?.id) return s;
      const ended = typeof b.timestamp === "string" ? Date.parse(b.timestamp) : NaN;
      const endedAt = Number.isFinite(ended) ? ended : undefined;
      let next: BuildState;
      if (b.valid === false) {
        const out = b.data?.outputs ? (Object.values(b.data.outputs)[0] as { message?: { errorMessage?: string } } | undefined) : undefined;
        const msg = out?.message?.errorMessage ?? (typeof b.params === "string" ? b.params : "build failed");
        next = setStatus(s, b.id, { status: "ERROR", error: msg, data: b.data, params: b.params, endedAt });
        next = { ...next, errors: [...next.errors, `${b.id}: ${msg}`] };
      } else {
        next = setStatus(s, b.id, { status: "BUILT", error: undefined, data: b.data, params: b.params, endedAt });
      }
      for (const id of (b.inactivated_vertices ?? []) as string[]) {
        if (next.nodes[id]?.status !== "BUILT") next = setStatus(next, id, { status: "INACTIVE" });
      }
      return next;
    }
    case "error": {
      const msg = errorText(d);
      return { ...s, errors: [...s.errors, msg] };
    }
    case "log":
      return { ...s, log: [...s.log, typeof d === "string" ? d : JSON.stringify(d)].slice(-200) };
    case "end": {
      // anything still building did not finish: leave final statuses as they are, mark pending as inactive
      const nodes: Record<string, NodeBuild> = {};
      for (const [id, n] of Object.entries(s.nodes)) nodes[id] = n.status === "BUILDING" ? { ...n, status: s.errors.length ? "ERROR" : n.status } : n;
      return { ...s, nodes, running: false, finished: true, duration: typeof d.build_duration === "number" ? d.build_duration : undefined };
    }
    case "cancelled":
      return { ...s, running: false, finished: true, errors: [...s.errors, `cancelled: ${d.reason ?? ""}`] };
    default:
      return s;
  }
}

/** Result of `GET /build/{job}/events` for a stream that already ended without an `end` event. */
export function finishBuild(s: BuildState): BuildState {
  return s.finished ? s : { ...s, running: false, finished: true };
}

// ---------------------------------------------------------------- chat (playground) reducer

export interface ChatMsg {
  id: string;
  sender: string;
  sender_name: string;
  text: string;
  state: "partial" | "complete";
  error?: boolean;
  local?: boolean;
  /** Text a new partial message arrived with: the stream repeats it as the first `token`, which is then skipped. */
  echo?: string;
}

export type ChatState = ChatMsg[];

/**
 * Fold `add_message` / `token` / `remove_message` into the message list. A streamed message first arrives as a
 * partial `add_message` already holding the first chunk, and that chunk is then sent again as a `token`
 * (Langflow's protocol); the repeat is not appended twice.
 */
export function reduceChatEvent(msgs: ChatState, ev: WireEvent): ChatState {
  const d = ev.data ?? {};
  if (ev.event === "add_message") {
    const id = String(d.id ?? "");
    if (!id) return msgs;
    const m: ChatMsg = {
      id,
      sender: d.sender ?? "Machine",
      sender_name: d.sender_name ?? d.sender ?? "",
      text: String(d.text ?? ""),
      state: d.properties?.state === "partial" ? "partial" : "complete",
      error: !!d.error,
    };
    // an optimistic local copy of the user's message is replaced by the stored one
    let list = msgs;
    if (m.sender === "User") list = list.filter((x) => !(x.local && x.text === m.text));
    const i = list.findIndex((x) => x.id === id);
    if (i >= 0) {
      // a late partial must not overwrite accumulated tokens with shorter text
      const keep = m.state === "partial" && list[i].text.length > m.text.length ? { ...m, text: list[i].text } : m;
      return list.map((x, j) => (j === i ? keep : x));
    }
    return [...list, m.state === "partial" && m.text ? { ...m, echo: m.text } : m];
  }
  if (ev.event === "token") {
    const id = String(d.id ?? "");
    const i = msgs.findIndex((x) => x.id === id);
    if (i < 0) return msgs;
    const chunk = String(d.chunk ?? "");
    return msgs.map((x, j) => {
      if (j !== i) return x;
      const { echo, ...rest } = x;
      return { ...rest, text: echo !== undefined && chunk === echo ? x.text : x.text + chunk, state: "partial" };
    });
  }
  if (ev.event === "remove_message") return msgs.filter((x) => x.id !== d.id);
  return msgs;
}
