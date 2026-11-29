import type { TraceSummary } from "./api";
import type { FlowGraph } from "./types";

export interface FlowStats {
  runs: number;
  p50Ms: number | null;
  lastRun: string | null;
  lastOk: boolean | null;
}

/** Per-flow stats over the traces we fetched (the latest page only, so `runs` counts runs in that window). */
export function flowStats(traces: TraceSummary[]): Map<string, FlowStats> {
  const by = new Map<string, TraceSummary[]>();
  for (const t of traces) {
    if (!t.flowId) continue;
    const l = by.get(t.flowId) ?? [];
    l.push(t);
    by.set(t.flowId, l);
  }
  const out = new Map<string, FlowStats>();
  for (const [id, l] of by) {
    const lat = l.map((t) => t.totalLatencyMs).filter((v): v is number => typeof v === "number" && Number.isFinite(v)).sort((a, b) => a - b);
    const p50 = lat.length ? (lat.length % 2 ? lat[(lat.length - 1) / 2] : (lat[lat.length / 2 - 1] + lat[lat.length / 2]) / 2) : null;
    const latest = [...l].sort((a, b) => (b.startTime ?? "").localeCompare(a.startTime ?? ""))[0];
    out.set(id, { runs: l.length, p50Ms: p50, lastRun: latest?.startTime ?? null, lastOk: latest ? latest.status !== "error" : null });
  }
  return out;
}

/** "just now", "5 min ago", "3 h ago", "2 d ago", else the date. */
export function timeAgo(iso: string | null | undefined, now = Date.now()): string {
  if (!iso) return "";
  const t = Date.parse(iso);
  if (Number.isNaN(t)) return iso;
  const s = Math.max(0, (now - t) / 1000);
  if (s < 45) return "just now";
  if (s < 3600) return `${Math.round(s / 60)} min ago`;
  if (s < 86400) return `${Math.round(s / 3600)} h ago`;
  if (s < 86400 * 14) return `${Math.round(s / 86400)} d ago`;
  return new Date(t).toLocaleDateString();
}

export function formatMs(ms: number | null): string {
  if (ms === null) return "";
  if (ms < 1000) return `${Math.round(ms)} ms`;
  return `${(ms / 1000).toFixed(ms < 10000 ? 2 : 1)} s`;
}

/** Up to `n` distinct component icons of a flow (with their component type), in node order, notes skipped. */
export function flowIcons(data: FlowGraph | null | undefined, n = 4): Array<{ icon?: string; type: string }> {
  const out: Array<{ icon?: string; type: string }> = [];
  const seen = new Set<string>();
  for (const node of data?.nodes ?? []) {
    const d = (node as { data?: { type?: string; node?: { icon?: string } } }).data;
    if (!d?.type || d.type === "note" || (node as { type?: string }).type === "noteNode") continue;
    const key = d.node?.icon ?? d.type;
    if (seen.has(key)) continue;
    seen.add(key);
    out.push({ icon: d.node?.icon, type: d.type });
    if (out.length >= n) break;
  }
  return out;
}
