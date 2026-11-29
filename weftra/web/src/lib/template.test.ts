import { describe, expect, it } from "vitest";
import { buildEdge, cleanEdges, validateConnection, typeIsCompatibleWith, handlesTypeCompatible } from "./compat";
import { encodeHandle } from "./handles";
import { coerceValue, fieldHasHandle, handleTargetFor, newNodeFromTemplate, sourceHandleFor, visibleFields, widgetKind } from "./template";
import type { FrontendNode, NodeData } from "./types";

const chatInput: FrontendNode = {
  template: {
    _type: "Component",
    code: { type: "code", value: "x", show: true, advanced: true },
    input_value: { type: "str", input_types: ["Message"], multiline: true, show: true },
    sender: { type: "str", options: ["Machine", "User"], value: "User", show: true, advanced: true },
    secret: { type: "str", password: true, input_types: [], show: true },
    n: { type: "int", show: true },
    hidden: { type: "str", show: false },
    tools: { type: "other", input_types: ["Tool"], list: true, show: true },
    t: { type: "float", tool_mode: true, show: true },
  },
  field_order: ["input_value", "sender", "secret", "n", "hidden", "tools", "t"],
  outputs: [{ name: "message", types: ["Message"], selected: "Message" }],
};

function node(id: string, type: string, n: FrontendNode) {
  return { id, type: "genericNode", data: { id, type, node: n } as NodeData };
}

describe("template mapping", () => {
  it("maps field types to widgets", () => {
    expect(widgetKind({ type: "str" })).toBe("text");
    expect(widgetKind({ type: "str", multiline: true })).toBe("multiline");
    expect(widgetKind({ type: "str", password: true })).toBe("secret");
    expect(widgetKind({ type: "str", options: ["a"] })).toBe("dropdown");
    expect(widgetKind({ type: "str", list: true })).toBe("list");
    expect(widgetKind({ type: "str", list: true, options: ["a"] })).toBe("multiselect");
    expect(widgetKind({ type: "int" })).toBe("int");
    expect(widgetKind({ type: "float" })).toBe("float");
    expect(widgetKind({ type: "bool" })).toBe("bool");
    expect(widgetKind({ type: "dict" })).toBe("dict");
    expect(widgetKind({ type: "table" })).toBe("table");
    expect(widgetKind({ type: "file" })).toBe("file");
    expect(widgetKind({ type: "slider" })).toBe("slider");
    expect(widgetKind({ type: "code" })).toBe("code");
    expect(widgetKind({ type: "other" })).toBe("none");
  });
  it("applies the handle presence rule", () => {
    expect(fieldHasHandle({ type: "str" }, false)).toBe(false);
    expect(fieldHasHandle({ type: "str", input_types: ["Message"] }, false)).toBe(true);
    expect(fieldHasHandle({ type: "other", input_types: ["Tool"] }, false)).toBe(true);
    expect(fieldHasHandle({ type: "str", input_types: [] }, false)).toBe(false);
    expect(fieldHasHandle({ type: "model" }, false)).toBe(true);
    expect(fieldHasHandle({ type: "connection_ref", input_types: ["X"] }, false)).toBe(false);
    expect(fieldHasHandle({ type: "str", input_types: ["Message"], tool_mode: true }, true)).toBe(false);
    expect(fieldHasHandle({ type: "str", input_types: ["Message"], refresh_button: true }, false)).toBe(false);
  });
  it("orders and filters visible fields", () => {
    const v = visibleFields(chatInput);
    expect(v.main.map((f) => f.name)).toEqual(["input_value", "secret", "n", "tools", "t"]);
    expect(v.advanced.map((f) => f.name)).toEqual(["sender"]);
    const tool = visibleFields({ ...chatInput, tool_mode: true });
    expect(tool.main.map((f) => f.name)).not.toContain("t");
  });
  it("derives handles and clones templates", () => {
    expect(handleTargetFor("A-1", chatInput, "input_value", false)).toEqual({ fieldName: "input_value", id: "A-1", inputTypes: ["Message"], type: "str" });
    expect(handleTargetFor("A-1", chatInput, "n", false)).toBeNull();
    expect(handleTargetFor("A-1", chatInput, "code", false)).toBeNull();
    expect(sourceHandleFor({ id: "A-1", type: "ChatInput" }, chatInput.outputs![0])).toEqual({ dataType: "ChatInput", id: "A-1", name: "message", output_types: ["Message"] });
    const n = newNodeFromTemplate("ChatInput", chatInput, { x: 1, y: 2 }, () => 0);
    expect(n.id).toBe("ChatInput-aaaaa");
    expect(n.data.node).not.toBe(chatInput);
    expect(n.data.id).toBe(n.id);
  });
  it("coerces numbers", () => {
    expect(coerceValue("int", "42")).toBe(42);
    expect(coerceValue("float", "1.5")).toBe(1.5);
    expect(coerceValue("int", "x")).toBe("");
    expect(coerceValue("text", "x")).toBe("x");
  });
});

describe("type compatibility", () => {
  it("handles Data/JSON and DataFrame/Table migration both ways", () => {
    expect(typeIsCompatibleWith("Data", ["JSON"])).toBe(true);
    expect(typeIsCompatibleWith("JSON", ["Data"])).toBe(true);
    expect(typeIsCompatibleWith("DataFrame", ["Table"])).toBe(true);
    expect(typeIsCompatibleWith("Message", ["Data"])).toBe(false);
    expect(typeIsCompatibleWith("Message", [])).toBe(false);
  });
  it("matches output types, class name and field type", () => {
    const sh = { dataType: "ChatInput", id: "a", name: "message", output_types: ["Message"] };
    expect(handlesTypeCompatible(sh, { fieldName: "f", id: "b", inputTypes: ["Message"], type: "str" })).toBe(true);
    expect(handlesTypeCompatible(sh, { fieldName: "f", id: "b", inputTypes: ["Data"], type: "other" })).toBe(false);
    expect(handlesTypeCompatible(sh, { fieldName: "f", id: "b", inputTypes: ["ChatInput"], type: "other" })).toBe(true);
    expect(handlesTypeCompatible(sh, { fieldName: "f", id: "b", inputTypes: null, type: "Message" })).toBe(true);
  });
  it("loop targets compare against output types", () => {
    const sh = { dataType: "X", id: "a", name: "o", output_types: ["Data"] };
    expect(handlesTypeCompatible(sh, { dataType: "Loop", id: "l", name: "item", output_types: ["Data"] })).toBe(true);
    expect(handlesTypeCompatible(sh, { dataType: "Loop", id: "l", name: "item", output_types: ["Message"] })).toBe(false);
  });
});

function conn(sNode: string, sType: string, out: string, types: string[], tNode: string, field: string, inputTypes: string[] | null, type: string) {
  return {
    source: sNode,
    target: tNode,
    sourceHandle: encodeHandle({ dataType: sType, id: sNode, name: out, output_types: types }),
    targetHandle: encodeHandle({ fieldName: field, id: tNode, inputTypes, type }),
  };
}

describe("validateConnection", () => {
  const list = (_n: string, f: string) => f === "many";
  it("rejects self, bad types, and accepts good ones", () => {
    expect(validateConnection(conn("A", "T", "o", ["Message"], "A", "f", ["Message"], "str"), [], list).ok).toBe(false);
    expect(validateConnection(conn("A", "T", "o", ["Message"], "B", "f", ["Data"], "other"), [], list).ok).toBe(false);
    expect(validateConnection(conn("A", "T", "o", ["Message"], "B", "f", ["Message"], "str"), [], list).ok).toBe(true);
  });
  it("enforces capacity except for list fields", () => {
    const c1 = buildEdge(conn("A", "T", "o", ["Message"], "B", "f", ["Message"], "str"))!;
    expect(validateConnection(conn("C", "T", "o", ["Message"], "B", "f", ["Message"], "str"), [c1], list).reason).toMatch(/already/);
    const c2 = buildEdge(conn("A", "T", "o", ["Message"], "B", "many", ["Message"], "str"))!;
    expect(validateConnection(conn("C", "T", "o", ["Message"], "B", "many", ["Message"], "str"), [c2], list).ok).toBe(true);
  });
  it("rejects cycles unless through a loop handle", () => {
    const ab = buildEdge(conn("A", "T", "o", ["Message"], "B", "f", ["Message"], "str"))!;
    expect(validateConnection(conn("B", "T", "o", ["Message"], "A", "f", ["Message"], "str"), [ab], list).reason).toMatch(/cycle/);
    const loopBack = {
      source: "B",
      target: "A",
      sourceHandle: encodeHandle({ dataType: "T", id: "B", name: "o", output_types: ["Message"] }),
      targetHandle: encodeHandle({ dataType: "Loop", id: "A", name: "item", output_types: ["Message"] }),
    };
    expect(validateConnection(loopBack, [ab], list).ok).toBe(true);
  });
});

describe("buildEdge / cleanEdges", () => {
  const src = node("ChatInput-1", "ChatInput", chatInput);
  const dst = node("Chat-2", "Chat", chatInput);
  const c = conn("ChatInput-1", "ChatInput", "message", ["Message"], "Chat-2", "input_value", ["Message"], "str");
  it("writes handle objects, strings and id", () => {
    const e = buildEdge(c)!;
    expect(e.data?.sourceHandle?.name).toBe("message");
    expect(e.data?.targetHandle).toMatchObject({ fieldName: "input_value", type: "str" });
    expect(e.id).toContain("ChatInput-1{œdataTypeœ");
    expect(e.sourceHandle).toBe(c.sourceHandle);
  });
  it("keeps valid edges and drops broken ones", () => {
    const e = buildEdge(c)!;
    expect(cleanEdges([src, dst], [e]).edges).toHaveLength(1);
    expect(cleanEdges([src], [e]).broken).toHaveLength(1); // target removed
    const noOut = node("ChatInput-1", "ChatInput", { ...chatInput, outputs: [] });
    expect(cleanEdges([noOut, dst], [e]).broken).toHaveLength(1);
    const noField = node("Chat-2", "Chat", { ...chatInput, template: { _type: "Component" } });
    expect(cleanEdges([src, noField], [e]).broken).toHaveLength(1);
  });
  it("rewrites migrated types in place", () => {
    const dataSrc = { ...c, sourceHandle: encodeHandle({ dataType: "X", id: "ChatInput-1", name: "message", output_types: ["Data"] }), targetHandle: encodeHandle({ fieldName: "input_value", id: "Chat-2", inputTypes: ["Data"], type: "str" }) };
    const e = buildEdge(dataSrc)!;
    const jsonDst = node("Chat-2", "Chat", { ...chatInput, template: { ...chatInput.template, input_value: { type: "str", input_types: ["JSON"], show: true } } });
    const r = cleanEdges([src, jsonDst], [e]);
    expect(r.edges).toHaveLength(1);
    expect(r.edges[0].data?.targetHandle).toMatchObject({ inputTypes: ["JSON"] });
  });
});

import { extractPromptVars, syncPromptVariables } from "./template";
describe("prompt variables", () => {
  it("extracts single-brace variables only", () => {
    expect(extractPromptVars("Hi {name}, {{literal}} and {topic} {name}")).toEqual(["name", "topic"]);
  });
  it("adds and removes dynamic fields", () => {
    const base: FrontendNode = { template: { template: { type: "prompt", value: "" } }, field_order: ["template"] };
    const a = syncPromptVariables(base, "template", "Say {x}");
    expect(Object.keys(a.template)).toEqual(["template", "x"]);
    expect((a.template.x as { input_types: string[] }).input_types).toEqual(["Message"]);
    expect(a.field_order).toEqual(["template", "x"]);
    const b = syncPromptVariables(a, "template", "Say nothing");
    expect(Object.keys(b.template)).toEqual(["template"]);
    expect((b.custom_fields as { template: string[] }).template).toEqual([]);
  });
});
