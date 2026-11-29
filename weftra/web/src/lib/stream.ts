/** Frame parsing and fetch streaming for NDJSON (build) and SSE (`/run?stream=true`, v2 workflows). */

import { authFetch } from "./session";

export interface WireEvent {
  event: string;
  data: any; // eslint-disable-line @typescript-eslint/no-explicit-any
  /** SSE `id:` of the frame (v2 workflow streams), when present. */
  id?: number;
}

/**
 * Split a text buffer into complete frames. A frame is a block of lines ended by a blank line
 * (NDJSON events are `json\n\n`, SSE events are `id: n\ndata: json\n\n`, bare chunks have no prefix),
 * or a single complete JSON line when the server uses one line per event.
 * Returns parsed events and the unconsumed remainder.
 */
export function parseFrames(buffer: string): { events: WireEvent[]; rest: string } {
  const events: WireEvent[] = [];
  let rest = buffer;
  for (;;) {
    const idx = rest.search(/\r?\n\r?\n/);
    let block: string;
    if (idx >= 0) {
      block = rest.slice(0, idx);
      rest = rest.slice(idx + (rest.slice(idx).startsWith("\r\n\r\n") ? 4 : 2));
    } else {
      // a trailing single line may already be a complete JSON event (polling output is one per line)
      const nl = rest.indexOf("\n");
      if (nl < 0) break;
      const line = rest.slice(0, nl).trim();
      if (!line.startsWith("{") || !tryParse(line)) break;
      block = line;
      rest = rest.slice(nl + 1);
    }
    for (const ev of parseBlock(block)) events.push(ev);
  }
  return { events, rest };
}

function tryParse(s: string): unknown {
  try {
    return JSON.parse(s);
  } catch {
    return undefined;
  }
}

function parseBlock(block: string): WireEvent[] {
  const out: WireEvent[] = [];
  const dataLines: string[] = [];
  let id: number | undefined;
  const asEvent = (v: unknown) => {
    if (v && typeof v === "object" && typeof (v as WireEvent).event === "string") out.push(id === undefined ? (v as WireEvent) : { ...(v as WireEvent), id });
  };
  for (const raw of block.split(/\r?\n/)) {
    const line = raw.trim();
    if (line.startsWith("id:")) {
      const n = Number(line.slice(3).trim());
      if (Number.isFinite(n)) id = n;
      continue;
    }
    if (!line || line.startsWith(":") || line.startsWith("event:") || line.startsWith("retry:")) continue;
    if (line.startsWith("data:")) {
      dataLines.push(line.slice(5).trim());
    } else if (line.startsWith("{")) {
      const whole = tryParse(line);
      if (whole !== undefined) asEvent(whole);
      else dataLines.push(line);
    }
  }
  if (dataLines.length) {
    const joined = dataLines.join("\n");
    const v = tryParse(joined);
    if (v !== undefined) asEvent(v);
    else for (const l of dataLines) asEvent(tryParse(l));
  }
  return out;
}

/** POST/GET and feed every parsed event to `onEvent` until the stream ends or `signal` aborts.
 * `onResponse` sees the response headers first (the v2 stream's `x-job-id`). */
export async function streamEvents(url: string, init: RequestInit, onEvent: (e: WireEvent) => void, onResponse?: (res: Response) => void): Promise<void> {
  const res = await authFetch(url, init);
  if (res.ok) onResponse?.(res);
  if (!res.ok) {
    let detail = res.statusText;
    try {
      const j = await res.json();
      detail = typeof j.detail === "string" ? j.detail : JSON.stringify(j.detail ?? j);
    } catch {
      /* keep status text */
    }
    throw new Error(`${res.status}: ${detail}`);
  }
  if (!res.body) throw new Error("response has no body");
  const reader = res.body.getReader();
  const dec = new TextDecoder();
  let buf = "";
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    buf += dec.decode(value, { stream: true });
    const { events, rest } = parseFrames(buf);
    buf = rest;
    for (const e of events) onEvent(e);
  }
  buf += dec.decode();
  const tail = parseFrames(buf + "\n\n");
  for (const e of tail.events) onEvent(e);
}
