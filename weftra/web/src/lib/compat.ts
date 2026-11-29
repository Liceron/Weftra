import { decodeSource, decodeTarget, edgeId, encodeHandle, isLoopTarget, sameHandle } from "./handles";
import { handleTargetFor, isToolMode } from "./template";
import type { AnyTargetHandle, NodeData, SourceHandle } from "./types";

/** Legacy rename pairs: a name on either side is compatible with the other. */
const MIGRATION: Array<[string, string]> = [
  ["Data", "JSON"],
  ["DataFrame", "Table"],
];

function aliases(t: string): string[] {
  const out = [t];
  for (const [a, b] of MIGRATION) {
    if (t === a) out.push(b);
    if (t === b) out.push(a);
  }
  return out;
}

/** `s` is accepted by any of `targets` (with Data/JSON and DataFrame/Table migration both ways). */
export function typeIsCompatibleWith(s: string, targets: readonly string[] | null | undefined): boolean {
  if (!targets || targets.length === 0) return false;
  const al = aliases(s);
  return targets.some((t) => al.includes(t));
}

export function typesAreCompatible(sources: readonly string[] | null | undefined, targets: readonly string[] | null | undefined): boolean {
  return (sources ?? []).some((s) => typeIsCompatibleWith(s, targets));
}

/** Pure type-compatibility of a parsed source/target handle pair (no capacity, cycle or self checks). */
export function handlesTypeCompatible(source: SourceHandle, target: AnyTargetHandle): boolean {
  if (isLoopTarget(target)) {
    return typesAreCompatible(source.output_types, target.output_types) || typeIsCompatibleWith(source.dataType, target.output_types);
  }
  if (typeIsCompatibleWith(source.dataType, target.inputTypes)) return true;
  if (typesAreCompatible(source.output_types, target.inputTypes)) return true;
  if (typeIsCompatibleWith(source.dataType, [target.type])) return true;
  return (source.output_types ?? []).some((t) => typeIsCompatibleWith(t, [target.type]));
}

export interface EdgeLike {
  id: string;
  source: string;
  target: string;
  sourceHandle?: string | null;
  targetHandle?: string | null;
  data?: { sourceHandle?: SourceHandle; targetHandle?: AnyTargetHandle } | null;
  [k: string]: unknown;
}

export interface ConnectionLike {
  source: string | null;
  target: string | null;
  sourceHandle?: string | null;
  targetHandle?: string | null;
}

function edgeIsLoop(e: EdgeLike): boolean {
  const th = e.data?.targetHandle ?? (e.targetHandle ? decodeTarget(e.targetHandle) : null);
  return !!th && isLoopTarget(th);
}

/** Would adding `source -> target` close a directed cycle made only of non-loop edges? */
export function createsIllegalCycle(source: string, target: string, edges: readonly EdgeLike[], newIsLoop: boolean): boolean {
  if (newIsLoop) return false;
  // find a path target ->* source; cycle is legal when any edge on it is a loop edge
  const out = new Map<string, EdgeLike[]>();
  for (const e of edges) {
    const l = out.get(e.source) ?? [];
    l.push(e);
    out.set(e.source, l);
  }
  const seen = new Set<string>();
  const stack: string[] = [target];
  while (stack.length) {
    const n = stack.pop() as string;
    if (n === source) return true;
    if (seen.has(n)) continue;
    seen.add(n);
    for (const e of out.get(n) ?? []) {
      if (edgeIsLoop(e)) continue; // paths through loop edges are legal
      stack.push(e.target);
    }
  }
  return false;
}

export interface ValidationResult {
  ok: boolean;
  reason?: string;
}

/**
 * Langflow `isValidConnection`: no self loops, type match, capacity for non-list targets and
 * no cycle unless it goes through a loop handle.
 */
export function validateConnection(
  c: ConnectionLike,
  edges: readonly EdgeLike[],
  isListField: (nodeId: string, fieldName: string) => boolean,
): ValidationResult {
  if (!c.source || !c.target || !c.sourceHandle || !c.targetHandle) return { ok: false, reason: "incomplete connection" };
  if (c.source === c.target) return { ok: false, reason: "cannot connect a node to itself" };
  const sh = decodeSource(c.sourceHandle);
  const th = decodeTarget(c.targetHandle);
  if (!sh || !th) return { ok: false, reason: "unreadable handle" };
  if (!handlesTypeCompatible(sh, th)) return { ok: false, reason: "incompatible types" };
  const loop = isLoopTarget(th);
  if (!loop) {
    const fieldName = (th as { fieldName: string }).fieldName;
    const taken = edges.some((e) => e.target === c.target && e.targetHandle && sameHandle(e.targetHandle, c.targetHandle as string));
    if (taken && !isListField(c.target, fieldName)) return { ok: false, reason: "input already connected" };
  }
  if (createsIllegalCycle(c.source, c.target, edges, loop)) return { ok: false, reason: "would create a cycle (only Loop components may)" };
  return { ok: true };
}

/** Build the edge for a connection: handle objects in `data`, escaped strings, deterministic id. */
export function buildEdge(c: { source: string; target: string; sourceHandle: string; targetHandle: string }): EdgeLike | null {
  const sh = decodeSource(c.sourceHandle);
  const th = decodeTarget(c.targetHandle);
  if (!sh || !th) return null;
  return {
    id: edgeId(c.source, sh, c.target, th),
    source: c.source,
    target: c.target,
    sourceHandle: encodeHandle(sh),
    targetHandle: encodeHandle(th),
    data: { sourceHandle: sh, targetHandle: th },
    animated: false,
    className: "",
  };
}

export interface NodeLike {
  id: string;
  type?: string;
  data: NodeData;
}

/**
 * Drop edges that no longer match their nodes (node removed, output gone, field gone or its
 * accepted types changed). Valid edges are re-encoded in canonical form. Returns the removed ones.
 */
export function cleanEdges<E extends EdgeLike>(nodes: readonly NodeLike[], edges: readonly E[]): { edges: E[]; broken: E[] } {
  const byId = new Map(nodes.map((n) => [n.id, n]));
  const kept: E[] = [];
  const broken: E[] = [];
  for (const e of edges) {
    const s = byId.get(e.source);
    const t = byId.get(e.target);
    const sh = e.data?.sourceHandle ?? (e.sourceHandle ? decodeSource(e.sourceHandle) : null);
    const th = e.data?.targetHandle ?? (e.targetHandle ? decodeTarget(e.targetHandle) : null);
    if (!s || !t || !sh || !th) {
      broken.push(e);
      continue;
    }
    const outs = s.data.node.outputs ?? [];
    if (!outs.some((o) => o.name === sh.name)) {
      broken.push(e);
      continue;
    }
    if (isLoopTarget(th)) {
      const touts = t.data.node.outputs ?? [];
      if (!touts.some((o) => o.name === th.name && o.allows_loop)) {
        broken.push(e);
        continue;
      }
    } else {
      const expect = handleTargetFor(t.id, t.data.node, th.fieldName, isToolMode(t.data.node));
      if (!expect) {
        broken.push(e);
        continue;
      }
      // the accepted types / field type changed -> the edge no longer matches the template
      const sameTypes = JSON.stringify(expect.inputTypes ?? null) === JSON.stringify(th.inputTypes ?? null) && expect.type === th.type;
      if (!sameTypes) {
        // migrated names (Data <-> JSON) are rewritten in place instead of dropped
        if (handlesTypeCompatible(sh, expect)) {
          kept.push({ ...e, targetHandle: encodeHandle(expect), data: { sourceHandle: sh, targetHandle: expect } });
          continue;
        }
        broken.push(e);
        continue;
      }
    }
    kept.push({ ...e, sourceHandle: encodeHandle(sh), targetHandle: encodeHandle(th), data: { sourceHandle: sh, targetHandle: th } });
  }
  return { edges: kept, broken };
}

