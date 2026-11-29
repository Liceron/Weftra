import { describe, expect, it } from "vitest";
import { initialBuildState, reduceBuildEvent, reduceChatEvent, type ChatMsg } from "./buildEvents";
import { parseFrames, type WireEvent } from "./stream";

const run = (evs: WireEvent[]) => evs.reduce(reduceBuildEvent, initialBuildState());

describe("build reducer", () => {
  it("tracks a successful build", () => {
    const s = run([
      { event: "vertices_sorted", data: { ids: ["A"], to_run: ["A", "B"] } },
      { event: "build_start", data: {} },
      { event: "build_start", data: { id: "A" } },
    ]);
    expect(s.running).toBe(true);
    expect(s.nodes.A.status).toBe("BUILDING");
    expect(s.nodes.B.status).toBe("TO_BUILD");
    const s2 = reduceBuildEvent(s, {
      event: "end_vertex",
      data: { build_data: { id: "A", valid: true, params: "p", inactivated_vertices: ["B"], data: { outputs: { o: { message: "hi", type: "text" } } } } },
    });
    expect(s2.nodes.A.status).toBe("BUILT");
    expect(s2.nodes.A.data?.outputs?.o.message).toBe("hi");
    expect(s2.nodes.B.status).toBe("INACTIVE");
    const s3 = reduceBuildEvent(s2, { event: "end", data: { build_duration: 1.5 } });
    expect(s3.running).toBe(false);
    expect(s3.finished).toBe(true);
    expect(s3.duration).toBe(1.5);
  });
  it("records vertex errors with their message", () => {
    const s = run([
      { event: "vertices_sorted", data: { ids: ["A"], to_run: ["A"] } },
      { event: "end_vertex", data: { build_data: { id: "A", valid: false, params: "bad", data: { outputs: { o: { message: { errorMessage: "boom" }, type: "error" } } } } } },
      { event: "error", data: { text: "flow failed" } },
      { event: "end", data: {} },
    ]);
    expect(s.nodes.A.status).toBe("ERROR");
    expect(s.nodes.A.error).toBe("boom");
    expect(s.errors).toEqual(["A: boom", "flow failed"]);
    expect(s.finished).toBe(true);
  });
  it("restarting a build resets node state", () => {
    const first = run([{ event: "vertices_sorted", data: { ids: ["A"], to_run: ["A"] } }, { event: "build_start", data: { id: "A" } }]);
    const again = reduceBuildEvent(first, { event: "vertices_sorted", data: { ids: ["B"], to_run: ["B"] } });
    expect(Object.keys(again.nodes)).toEqual(["B"]);
  });
  it("ignores unknown events", () => {
    const s = initialBuildState();
    expect(reduceBuildEvent(s, { event: "weird", data: {} })).toBe(s);
  });
});

describe("chat reducer", () => {
  const fold = (evs: WireEvent[], init: ChatMsg[] = []) => evs.reduce(reduceChatEvent, init);
  it("streams tokens into a partial message and completes it", () => {
    const m = fold([
      { event: "add_message", data: { id: "m1", sender: "Machine", sender_name: "AI", text: "", properties: { state: "partial" } } },
      { event: "token", data: { id: "m1", chunk: "He" } },
      { event: "token", data: { id: "m1", chunk: "llo" } },
    ]);
    expect(m[0].text).toBe("Hello");
    expect(m[0].state).toBe("partial");
    const done = reduceChatEvent(m, { event: "add_message", data: { id: "m1", sender: "Machine", sender_name: "AI", text: "Hello", properties: { state: "complete" } } });
    expect(done).toHaveLength(1);
    expect(done[0].state).toBe("complete");
  });
  it("does not double the first chunk that a partial message arrives with", () => {
    const m = fold([
      { event: "add_message", data: { id: "m1", sender: "Machine", sender_name: "AI", text: "He", properties: { state: "partial" } } },
      { event: "token", data: { id: "m1", chunk: "He" } },
      { event: "token", data: { id: "m1", chunk: "He" } },
      { event: "token", data: { id: "m1", chunk: "llo" } },
    ]);
    expect(m[0].text).toBe("HeHello");
    expect(m[0].echo).toBeUndefined();
  });
  it("replaces the optimistic user message and removes retracted ones", () => {
    const local: ChatMsg = { id: "local-1", sender: "User", sender_name: "You", text: "hi", state: "complete", local: true };
    const m = fold([{ event: "add_message", data: { id: "u1", sender: "User", sender_name: "User", text: "hi" } }], [local]);
    expect(m.map((x) => x.id)).toEqual(["u1"]);
    expect(reduceChatEvent(m, { event: "remove_message", data: { id: "u1" } })).toEqual([]);
  });
});

describe("frame parser", () => {
  it("parses ndjson with blank-line framing and keeps partial remainders", () => {
    const a = '{"event":"a","data":{}}\n\n{"event":"b","data":{"x":1}}\n\n{"event":"c"';
    const r = parseFrames(a);
    expect(r.events.map((e) => e.event)).toEqual(["a", "b"]);
    expect(r.rest).toBe('{"event":"c"');
    const r2 = parseFrames(r.rest + ',"data":{}}\n\n');
    expect(r2.events.map((e) => e.event)).toEqual(["c"]);
  });
  it("parses SSE data frames and one-per-line polling output", () => {
    const sse = 'id: 1\ndata: {"event":"token","data":{"chunk":"a","id":"m"}}\n\n';
    expect(parseFrames(sse).events[0].data.chunk).toBe("a");
    const lines = '{"event":"a","data":{}}\n{"event":"b","data":{}}\n';
    expect(parseFrames(lines).events.map((e) => e.event)).toEqual(["a", "b"]);
  });
});
