import { describe, expect, it } from "vitest";
import { flowIcons, flowStats, formatMs, timeAgo } from "./home";

describe("home", () => {
  it("computes per-flow run stats from traces", () => {
    const s = flowStats([
      { id: "1", flowId: "a", totalLatencyMs: 30, startTime: "2026-11-29T09:00:00Z", status: "ok" } as never,
      { id: "2", flowId: "a", totalLatencyMs: 10, startTime: "2026-11-29T10:00:00Z", status: "error" } as never,
      { id: "3", flowId: "a", totalLatencyMs: 20, startTime: "2026-11-29T08:00:00Z", status: "ok" } as never,
      { id: "4", totalLatencyMs: 5 } as never,
    ]);
    expect(s.get("a")).toEqual({ runs: 3, p50Ms: 20, lastRun: "2026-11-29T10:00:00Z", lastOk: false });
    expect(s.size).toBe(1);
  });

  it("formats times", () => {
    const now = Date.parse("2026-11-29T10:00:00Z");
    expect(timeAgo("2026-11-29T09:59:50Z", now)).toBe("just now");
    expect(timeAgo("2026-11-29T09:50:00Z", now)).toBe("10 min ago");
    expect(timeAgo("2026-11-29T07:00:00Z", now)).toBe("3 h ago");
    expect(formatMs(612)).toBe("612 ms");
    expect(formatMs(1930)).toBe("1.93 s");
    expect(formatMs(null)).toBe("");
  });

  it("lists distinct component icons, skipping notes", () => {
    const data = { nodes: [{ type: "noteNode", data: { type: "note" } }, { data: { type: "ChatInput", node: { icon: "MessagesSquare" } } }, { data: { type: "ChatOutput", node: { icon: "MessagesSquare" } } }, { data: { type: "Agent", node: { icon: "bot" } } }], edges: [] };
    expect(flowIcons(data as never)).toEqual([{ icon: "MessagesSquare", type: "ChatInput" }, { icon: "bot", type: "Agent" }]);
  });
});
