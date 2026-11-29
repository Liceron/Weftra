import { beforeEach, describe, expect, it } from "vitest";
import { useEditor } from "../store/editorStore";
import { missingRequired } from "./runBuild";

function node(id: string, toolMode: boolean) {
  return {
    id,
    type: "genericNode",
    position: { x: 0, y: 0 },
    data: {
      id,
      type: "WebSearch",
      node: {
        display_name: "Web Search",
        tool_mode: toolMode,
        template: { query: { type: "str", required: true, show: true, tool_mode: true, value: "", display_name: "Search Query" } },
      },
    },
  };
}

describe("missingRequired", () => {
  beforeEach(() => useEditor.setState({ nodes: [], edges: [] }));

  it("reports an empty required field", () => {
    useEditor.setState({ nodes: [node("a", false)] as never });
    expect(missingRequired()).toEqual(["Web Search: Search Query"]);
  });

  it("skips tool-mode fields of a component used as a tool", () => {
    useEditor.setState({ nodes: [node("a", true)] as never });
    expect(missingRequired()).toEqual([]);
  });
});
