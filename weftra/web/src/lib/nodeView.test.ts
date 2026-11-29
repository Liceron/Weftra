import { describe, expect, it } from "vitest";
import { bottomPort, fieldOnBottom, formatDuration, formatSeconds, isAgentLike, isClusterField, portShape, toolPointsUp } from "./nodeView";
import type { FrontendNode, TemplateField } from "./types";

const at = (y: number, height = 200) => ({ position: { x: 0, y }, measured: { height } });

describe("nodeView", () => {
  it("shapes ports by type", () => {
    expect(portShape(["Tool"])).toBe("diamond");
    expect(portShape(["LanguageModel"])).toBe("square");
    expect(portShape(["Memory"])).toBe("dashed");
    expect(portShape(["Message"])).toBe("circle");
    expect(portShape(null)).toBe("circle");
  });

  it("recognises agent cluster fields", () => {
    const tools = { type: "other", input_types: ["Tool"] } as TemplateField;
    const model = { type: "model" } as TemplateField;
    const text = { type: "str", input_types: ["Message"] } as TemplateField;
    const agent = { template: { tools, model, input_value: text } } as unknown as FrontendNode;
    expect(isAgentLike(agent)).toBe(true);
    expect(isClusterField(agent, tools)).toBe(true);
    expect(isClusterField(agent, model)).toBe(true);
    expect(isClusterField(agent, text)).toBe(false);
    expect(isClusterField({ template: { model } } as unknown as FrontendNode, model)).toBe(false);
  });

  it("puts ports on the bottom only when the sources sit below the agent", () => {
    expect(bottomPort(at(0), [])).toBe(true);
    expect(bottomPort(at(0), [at(400)])).toBe(true);
    expect(bottomPort(at(0), [at(400), at(-50)])).toBe(false);
  });

  it("points a tool up only when the agent port it feeds is on the bottom (mixed placement)", () => {
    const tools = { type: "other", input_types: ["Tool"] };
    const agent = { id: "ag", position: { x: 0, y: 0 }, measured: { height: 200 }, data: { node: { template: { tools } } } };
    const below = { id: "t1", position: { x: 0, y: 400 } };
    const beside = { id: "t2", position: { x: -300, y: 0 } };
    const e = (src: string) => ({ source: src, target: "ag", data: { targetHandle: { fieldName: "tools" } } });
    // only the tool below: bottom port, pointing up
    expect(fieldOnBottom(agent, "tools", [agent, below], [e("t1")])).toBe(true);
    expect(toolPointsUp("t1", [agent, below], [e("t1")])).toBe(true);
    // one below, one beside: the port goes to the side and the tool below must not point up
    const nodes = [agent, below, beside];
    const edges = [e("t1"), e("t2")];
    expect(fieldOnBottom(agent, "tools", nodes, edges)).toBe(false);
    expect(toolPointsUp("t1", nodes, edges)).toBe(false);
    expect(toolPointsUp("t2", nodes, edges)).toBe(false);
    expect(toolPointsUp("t1", nodes, [])).toBe(false);
  });

  it("formats server durations", () => {
    expect(formatSeconds(0.00034)).toBe("0.34 ms");
    expect(formatSeconds(0.0247)).toBe("25 ms");
    expect(formatSeconds(1.214)).toBe("1.21 s");
    expect(formatDuration({ status: "BUILT", data: { timedelta: 0.0019 } })).toBe("1.9 ms");
    expect(formatDuration({ status: "BUILT", data: { duration: "3 ms" } })).toBe("3 ms");
    expect(formatDuration(undefined)).toBeNull();
  });
});
