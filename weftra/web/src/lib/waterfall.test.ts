import { describe, expect, it } from "vitest";
import { initialBuildState, reduceBuildEvent } from "./buildEvents";
import { waterfall } from "./waterfall";

const end = (id: string, timestamp: string, timedelta: number) => ({
  event: "end_vertex",
  data: { build_data: { id, valid: true, timestamp, data: { timedelta, outputs: {} } } },
});

describe("waterfall", () => {
  it("places components by server end time minus duration", () => {
    let s = reduceBuildEvent(initialBuildState(), { event: "vertices_sorted", data: { to_run: ["a", "b", "c"] } });
    s = reduceBuildEvent(s, end("a", "2026-11-29T09:10:43.100Z", 0.1));
    s = reduceBuildEvent(s, end("b", "2026-11-29T09:10:43.300Z", 0.15));
    s = reduceBuildEvent(s, { event: "build_start", data: { id: "c" } });
    const w = waterfall(s);
    expect(s.nodes.a.endedAt).toBe(Date.parse("2026-11-29T09:10:43.100Z"));
    expect(w.span).toBeCloseTo(300, 5);
    expect(w.rows.map((r) => r.id)).toEqual(["a", "b", "c"]);
    expect(w.rows[0].start).toBeCloseTo(0, 5);
    expect(w.rows[1].start).toBeCloseTo(150, 5);
    expect(w.rows[1].dur).toBeCloseTo(150, 5);
    expect(w.rows[2]).toMatchObject({ status: "BUILDING", start: null, dur: null });
    expect([w.built, w.total]).toEqual([2, 3]);
  });

  it("is empty before a run", () => {
    expect(waterfall(initialBuildState())).toEqual({ rows: [], span: 0, built: 0, total: 0 });
  });
});
