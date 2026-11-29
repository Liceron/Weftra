import { describe, expect, it } from "vitest";
import { mergeRefreshed } from "./refresh";
import type { FrontendNode } from "./types";

const node = (template: Record<string, unknown>, outputs: string[] = ["out"]): FrontendNode => ({
  template,
  outputs: outputs.map((name) => ({ name, display_name: name, types: ["Message"] })) as never,
});

describe("mergeRefreshed", () => {
  it("takes the refreshed options, fields and outputs", () => {
    const sent = node({ mode: { type: "str", value: "Ingest" }, kb: { type: "str", value: "", options: [] } });
    const refreshed = node({ mode: { type: "str", value: "Retrieve" }, kb: { type: "str", value: "", options: ["docs", "notes"] }, search_query: { type: "str", value: "" } }, ["retrieve_data"]);
    const merged = mergeRefreshed(sent, sent, refreshed, "mode");
    expect((merged.template.kb as { options: string[] }).options).toEqual(["docs", "notes"]);
    expect(merged.template.search_query).toBeDefined();
    expect(merged.outputs?.map((o) => o.name)).toEqual(["retrieve_data"]);
  });

  it("keeps values the user edited while the refresh was in flight", () => {
    const sent = node({ mode: { type: "str", value: "Retrieve" }, top_k: { type: "int", value: 5 } });
    const current = node({ mode: { type: "str", value: "Retrieve" }, top_k: { type: "int", value: 9 } });
    const refreshed = node({ mode: { type: "str", value: "Retrieve" }, top_k: { type: "int", value: 5, show: true } });
    const merged = mergeRefreshed(current, sent, refreshed, "mode");
    expect((merged.template.top_k as { value: number; show: boolean }).value).toBe(9);
    expect((merged.template.top_k as { show: boolean }).show).toBe(true);
  });
});
