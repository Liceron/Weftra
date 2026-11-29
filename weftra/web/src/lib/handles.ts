import type { AnyTargetHandle, SourceHandle, TargetHandle } from "./types";

/** React Flow handle ids are strings: sorted-key compact JSON with every `"` replaced by `œ`. */
export const HANDLE_QUOTE = "œ";

function canonical(v: unknown): string {
  if (Array.isArray(v)) return `[${v.map(canonical).join(",")}]`;
  if (v !== null && typeof v === "object") {
    const o = v as Record<string, unknown>;
    const keys = Object.keys(o)
      .filter((k) => o[k] !== undefined)
      .sort();
    return `{${keys.map((k) => `${JSON.stringify(k)}:${canonical(o[k])}`).join(",")}}`;
  }
  return JSON.stringify(v) ?? "null";
}

/** Encode any handle object to its `œ` string form. */
export function encodeHandle(h: unknown): string {
  return canonical(h).split('"').join(HANDLE_QUOTE);
}

/** Decode a `œ` handle string (compact or Python-spaced, or plain JSON) back to an object. */
export function decodeHandle<T = Record<string, unknown>>(s: string): T | null {
  try {
    return JSON.parse(s.split(HANDLE_QUOTE).join('"')) as T;
  } catch {
    return null;
  }
}

export const decodeSource = (s: string) => decodeHandle<SourceHandle>(s);
export const decodeTarget = (s: string) => decodeHandle<AnyTargetHandle>(s);

export function isLoopTarget(h: AnyTargetHandle): h is Extract<AnyTargetHandle, { output_types: string[] }> {
  return Array.isArray((h as { output_types?: unknown }).output_types);
}

export function edgeId(source: string, sh: SourceHandle, target: string, th: AnyTargetHandle | TargetHandle): string {
  return `xy-edge__${source}${encodeHandle(sh)}-${target}${encodeHandle(th)}`;
}

/** Normalise two handle strings for comparison (spacing variants compare equal). */
export function sameHandle(a: string, b: string): boolean {
  const da = decodeHandle(a);
  const db = decodeHandle(b);
  if (!da || !db) return a === b;
  return canonical(da) === canonical(db);
}

/**
 * Re-encode every edge's `sourceHandle` / `targetHandle` to the canonical compact form the canvas renders. Langflow exports
 * (Python `json.dumps`) write `{œkœ: œvœ, ...}` with spaces; React Flow matches handle ids by exact string, so without this
 * an imported flow's edges stay in the data but are never drawn. Undecodable handles are left as they are.
 */
export function normalizeEdgeHandles<E extends { sourceHandle?: string | null; targetHandle?: string | null }>(edges: E[]): E[] {
  const norm = (h: string | null | undefined) => {
    if (typeof h !== "string") return h;
    const d = decodeHandle(h);
    return d && typeof d === "object" ? encodeHandle(d) : h;
  };
  return edges.map((e) => {
    const sourceHandle = norm(e.sourceHandle);
    const targetHandle = norm(e.targetHandle);
    return sourceHandle === e.sourceHandle && targetHandle === e.targetHandle ? e : { ...e, sourceHandle, targetHandle };
  });
}
