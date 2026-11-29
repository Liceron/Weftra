import { describe, expect, it } from "vitest";
import { categoryLabel, filterCatalog, freeSpot } from "./palette";
import type { Catalog } from "./types";

const catalog = {
  apify: { ApifyActors: { display_name: "Apify Actors", description: "Run an Apify Actor as an agent tool." } },
  models_and_agents: {
    Agent: { display_name: "Agent", description: "Define the agent's instructions." },
    LanguageModelComponent: { display_name: "Language Model", description: "Runs a language model." },
  },
  input_output: { ChatInput: { display_name: "Chat Input", description: "Get chat inputs." } },
  datastax: { AstraDB: { display_name: "Astra DB", description: "Vector store." } },
} as unknown as Catalog;

describe("palette", () => {
  it("labels categories for people", () => {
    expect(categoryLabel("input_output")).toBe("Input & Output");
    expect(categoryLabel("models_and_agents")).toBe("Models & Agents");
    expect(categoryLabel("data_source")).toBe("Data Sources");
    expect(categoryLabel("aiml")).toBe("AI/ML");
    expect(categoryLabel("datastax")).toBe("Datastax");
  });

  it("lists core categories first, then bundles by label", () => {
    expect(filterCatalog(catalog, "").map(([c]) => c)).toEqual(["input_output", "models_and_agents", "apify", "datastax"]);
  });

  it("ranks an exact name match above description matches", () => {
    const groups = filterCatalog(catalog, "agent");
    expect(groups[0][0]).toBe("models_and_agents");
    expect(groups[0][1][0].type).toBe("Agent");
    expect(groups.map(([c]) => c)).toContain("apify");
  });

  it("finds a free spot instead of stacking nodes", () => {
    const size = { width: 300, height: 200 };
    const first = freeSpot({ x: 0, y: 0 }, size, []);
    expect(first).toEqual({ x: 0, y: 0 });
    const second = freeSpot({ x: 10, y: 10 }, size, [{ ...first, ...size }]);
    expect(second.x).toBeGreaterThanOrEqual(300);
  });
});
