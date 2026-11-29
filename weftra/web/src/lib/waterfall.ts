import type { BuildState, BuildStatus } from "./buildEvents";

export interface WaterfallRow {
  id: string;
  status: BuildStatus;
  /** ms from the first component's start; null while it has not finished */
  start: number | null;
  /** server duration in ms; null while it has not finished */
  dur: number | null;
}

export interface Waterfall {
  rows: WaterfallRow[];
  /** span from the first start to the last end, ms */
  span: number;
  built: number;
  total: number;
}

/**
 * Timeline of a run from server data only: each finished component's end time (`build_data.timestamp`) and duration
 * (`timedelta`, seconds); start = end - duration. Components still queued or running have no bar position.
 */
export function waterfall(build: BuildState): Waterfall {
  const done: Array<{ id: string; status: BuildStatus; start: number; end: number; dur: number }> = [];
  const pending: WaterfallRow[] = [];
  for (const [id, n] of Object.entries(build.nodes)) {
    const td = n.data?.timedelta;
    if (n.endedAt !== undefined && typeof td === "number" && Number.isFinite(td)) {
      const dur = td * 1000;
      done.push({ id, status: n.status, start: n.endedAt - dur, end: n.endedAt, dur });
    } else {
      pending.push({ id, status: n.status, start: null, dur: null });
    }
  }
  const t0 = done.length ? Math.min(...done.map((d) => d.start)) : 0;
  const t1 = done.length ? Math.max(...done.map((d) => d.end)) : 0;
  const rows: WaterfallRow[] = done
    .sort((a, b) => a.start - b.start || a.end - b.end)
    .map((d) => ({ id: d.id, status: d.status, start: Math.max(0, d.start - t0), dur: d.dur }));
  const order: Record<string, number> = { BUILDING: 0, TO_BUILD: 1, ERROR: 2, INACTIVE: 3, BUILT: 4 };
  pending.sort((a, b) => (order[a.status] ?? 9) - (order[b.status] ?? 9));
  return {
    rows: [...rows, ...pending],
    span: Math.max(t1 - t0, 0),
    built: Object.values(build.nodes).filter((n) => n.status === "BUILT").length,
    total: Object.keys(build.nodes).length,
  };
}
