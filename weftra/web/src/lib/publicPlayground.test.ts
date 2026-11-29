import { describe, expect, it } from "vitest";
import { ApiError } from "./api";
import { publicPlaygroundPath, publicPlaygroundUrl, reducePublicEvent, rowsFromStored, settleRows, startErrorText, type PublicRow } from "./publicPlayground";
import { parseFrames, type WireEvent } from "./stream";
// NDJSON recorded from the server's `GET /api/v1/build_public_tmp/{job}/events` (test components: a streaming
// component between Chat Input and Chat Output, and a component whose input fails to convert)
import okStream from "./fixtures/public-build-ok.ndjson?raw";
import failStream from "./fixtures/public-build-fail.ndjson?raw";

const events = (text: string): WireEvent[] => {
  const { events, rest } = parseFrames(text);
  expect(rest.trim()).toBe("");
  return events;
};
const local = (text: string): PublicRow => ({ id: "local-1", sender: "User", sender_name: "You", text, state: "complete", local: true });
const fold = (start: PublicRow[], evs: WireEvent[]) => evs.reduce(reducePublicEvent, start);

describe("public playground links", () => {
  it("builds the client route and the absolute share link", () => {
    expect(publicPlaygroundPath("0b06da02-bee9")).toBe("/playground/0b06da02-bee9");
    expect(publicPlaygroundUrl("http://127.0.0.1:7860", "abc")).toBe("http://127.0.0.1:7860/playground/abc");
    expect(publicPlaygroundUrl("https://flows.example/", "a b")).toBe("https://flows.example/playground/a%20b");
  });
});

describe("public build events", () => {
  it("renders a streamed reply from a recorded build and replaces the optimistic user message", () => {
    const evs = events(okStream);
    expect(evs.map((e) => e.event)).toContain("token");
    const rows = fold([local("hi")], evs);
    expect(rows.some((r) => r.local)).toBe(false);
    expect(rows.map((r) => [r.sender, r.text])).toEqual([
      ["User", "hi"],
      ["Machine", "hi"],
      ["Machine", "hi"],
    ]);
    expect(rows.every((r) => !r.error)).toBe(true);
  });

  it("accumulates tokens into the streamed message while the run is going", () => {
    const evs = events(okStream);
    const firstToken = evs.findIndex((e) => e.event === "token");
    const mid = fold([], evs.slice(0, firstToken + 1));
    const streaming = mid[mid.length - 1];
    expect(streaming.state).toBe("partial");
    expect(streaming.text).toBe("h");
    // before the final add_message, all tokens are in
    const lastToken = evs.map((e) => e.event).lastIndexOf("token");
    expect(fold([], evs.slice(0, lastToken + 1)).at(-1)?.text).toBe("hi");
  });

  it("shows a failed component once, from the recorded end_vertex", () => {
    const evs = events(failStream);
    const rows = fold([local("hi")], evs);
    const errors = rows.filter((r) => r.error);
    expect(errors).toHaveLength(1);
    expect(errors[0].notice).toBe(true);
    expect(errors[0].text).toContain("invalid input 'ms'");
    // the same failure reported again (an `error` event) is not repeated
    const again = reducePublicEvent(rows, { event: "error", data: { text: errors[0].text } });
    expect(again.filter((r) => r.error)).toHaveLength(1);
    const other = reducePublicEvent(rows, { event: "error", data: { error: "flow timed out" } });
    expect(other.filter((r) => r.error).map((r) => r.text)).toEqual([errors[0].text, "flow timed out"]);
  });

  it("tells the visitor that a human-input request cannot be answered here, once", () => {
    const ev: WireEvent = { event: "human_input_required", data: { request_id: "r1", prompt: "approve?", options: [{ action_id: "approve", label: "Approve" }] } };
    const rows = fold([], [ev, ev]);
    expect(rows).toHaveLength(1);
    expect(rows[0].notice).toBe(true);
    expect(rows[0].error).toBe(false);
    expect(rows[0].text).toContain("approve?");
  });

  it("ignores build bookkeeping events", () => {
    expect(fold([], [{ event: "vertices_sorted", data: { ids: [] } }, { event: "build_start", data: {} }, { event: "end", data: {} }])).toEqual([]);
  });
});

describe("history and errors", () => {
  it("maps stored shared messages and settles partial rows", () => {
    const rows = rowsFromStored([
      { id: "m1", session_id: "s", sender: "User", sender_name: "User", text: "hello" },
      { id: "m2", session_id: "s", sender: "Machine", sender_name: "AI", text: "oops", error: true },
    ]);
    expect(rows.map((r) => [r.id, r.error])).toEqual([
      ["m1", false],
      ["m2", true],
    ]);
    const settled = settleRows([{ id: "x", sender: "Machine", sender_name: "AI", text: "part", state: "partial" }]);
    expect(settled[0].state).toBe("complete");
  });

  it("explains why a run could not start", () => {
    expect(startErrorText(new ApiError(429, "Too many builds. Try again later."))).toMatch(/wait a minute/i);
    expect(startErrorText(new ApiError(403, "Flow is not public"))).toMatch(/no longer shared/);
    expect(startErrorText(new ApiError(404, "Flow not found"))).toMatch(/no longer shared/);
    expect(startErrorText(new Error("500: boom"))).toBe("The run failed: 500: boom");
  });
});
