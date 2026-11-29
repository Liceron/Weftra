import { describe, expect, it } from "vitest";
import { cardFromEvent, cardsFromMessage, isOpen, markAnswered, markFailed, markPending, upsertCard } from "./hitl";
import { parseFrames } from "./stream";

const pause = {
  event: "human_input_required",
  data: { request_id: "Gate-1:job", kind: "node_input", prompt: "ok?", options: [{ action_id: "approve", label: "Approve" }, { action_id: "reject", label: "Reject" }], allowed_decisions: ["approve", "reject"] },
};

describe("hitl cards", () => {
  it("builds a card from the stream event with the job id of the stream", () => {
    const c = cardFromEvent(pause, "job")!;
    expect(c.request_id).toBe("Gate-1:job");
    expect(c.job_id).toBe("job");
    expect(c.options.map((o) => o.label)).toEqual(["Approve", "Reject"]);
    expect(isOpen(c)).toBe(true);
    expect(cardFromEvent({ event: "add_message", data: {} }, "job")).toBeNull();
  });

  it("reads stored cards from human_input messages", () => {
    const m = {
      category: "human_input",
      content_blocks: [{ title: "Human input required", contents: [{ type: "human_input", request_id: "r1", job_id: "j1", prompt: "go?", options: [{ action_id: "yes", label: "Yes" }], submitted_action: "yes" }, { type: "text", text: "x" }] }],
    };
    const cards = cardsFromMessage(m);
    expect(cards).toHaveLength(1);
    expect(cards[0].job_id).toBe("j1");
    expect(isOpen(cards[0])).toBe(false);
    expect(cardsFromMessage({ category: "message", content_blocks: m.content_blocks })).toEqual([]);
  });

  it("tracks pending, failed and answered decisions and keeps answers on re-delivery", () => {
    let cards = upsertCard([], cardFromEvent(pause, "job")!);
    cards = markPending(cards, "Gate-1:job", "approve");
    expect(cards[0].pending).toBe(true);
    expect(isOpen(cards[0])).toBe(false);
    cards = markFailed(cards, "Gate-1:job");
    expect(isOpen(cards[0])).toBe(true);
    cards = markAnswered(markPending(cards, "Gate-1:job", "reject"), "Gate-1:job");
    // the same request replayed from the event log does not reopen the card
    cards = upsertCard(cards, cardFromEvent(pause, "job")!);
    expect(cards).toHaveLength(1);
    expect(cards[0].submitted_action).toBe("reject");
  });
});

describe("sse ids", () => {
  it("keeps the SSE id of each event", () => {
    const { events } = parseFrames('id: 4\ndata: {"event":"add_message","data":{}}\n\nid: 5\ndata: {"event":"end","data":{}}\n\n');
    expect(events.map((e) => e.id)).toEqual([4, 5]);
  });
});
