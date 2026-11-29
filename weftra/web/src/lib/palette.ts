import type { Catalog, FrontendNode } from "./types";

export interface PaletteItem {
  type: string;
  node: FrontendNode;
}

/** Core categories, in the order the palette lists them; every other category (provider bundles) follows alphabetically. */
export const CORE_CATEGORIES = [
  "input_output",
  "models_and_agents",
  "processing",
  "flow_controls",
  "data_source",
  "files_and_knowledge",
  "files_ingestion",
  "embeddings",
  "llm_operations",
  "tools",
  "utilities",
  "langchain_utilities",
  "triggers",
] as const;

const LABELS: Record<string, string> = {
  input_output: "Input & Output",
  models_and_agents: "Models & Agents",
  flow_controls: "Flow Controls",
  data_source: "Data Sources",
  files_and_knowledge: "Files & Knowledge",
  files_ingestion: "Files Ingestion",
  llm_operations: "LLM Operations",
  langchain_utilities: "LangChain Utilities",
  aiml: "AI/ML",
  ibm: "IBM",
  nvidia: "NVIDIA",
  openai: "OpenAI",
  openrouter: "OpenRouter",
  orcarouter: "OrcaRouter",
  litellm: "LiteLLM",
  lmstudio: "LM Studio",
  mongodb: "MongoDB",
  pgvector: "PGVector",
  searchapi: "SearchApi",
  serpapi: "SerpApi",
  homeassistant: "Home Assistant",
  huggingface: "Hugging Face",
  deepseek: "DeepSeek",
  duckduckgo: "DuckDuckGo",
  youtube: "YouTube",
  langwatch: "LangWatch",
  jigsawstack: "JigsawStack",
  twelvelabs: "Twelve Labs",
  wolframalpha: "Wolfram Alpha",
  assemblyai: "AssemblyAI",
  agentql: "AgentQL",
  cometapi: "CometAPI",
  notdiamond: "Not Diamond",
  sambanova: "SambaNova",
  vlmrun: "VLM Run",
};

const CORE_RANK = new Map<string, number>(CORE_CATEGORIES.map((c, i) => [c, i]));

export function isCoreCategory(cat: string): boolean {
  return CORE_RANK.has(cat);
}

/** Human label of a catalog category key (`input_output` -> `Input & Output`, `datastax` -> `Datastax`). */
export function categoryLabel(cat: string): string {
  const known = LABELS[cat.toLowerCase()];
  if (known) return known;
  return cat
    .split(/[_\s]+/)
    .filter(Boolean)
    .map((w) => w.charAt(0).toUpperCase() + w.slice(1))
    .join(" ");
}

function compareCategories(a: string, b: string): number {
  const ra = CORE_RANK.get(a) ?? Number.MAX_SAFE_INTEGER;
  const rb = CORE_RANK.get(b) ?? Number.MAX_SAFE_INTEGER;
  return ra !== rb ? ra - rb : categoryLabel(a).localeCompare(categoryLabel(b));
}

/**
 * Relevance of a component for a query, lower is better: 0 exact name, 1 name prefix, 2 a word of the name starts with it,
 * 3 name contains it, 4 matched only by type, description, keywords or category. `null` when it does not match.
 */
export function matchScore(type: string, node: FrontendNode, cat: string, needle: string): number | null {
  if (!needle) return 4;
  const name = (node.display_name ?? type).toLowerCase();
  if (name === needle || type.toLowerCase() === needle) return 0;
  if (name.startsWith(needle)) return 1;
  if (name.split(/[\s\-_/()]+/).some((w) => w.startsWith(needle))) return 2;
  if (name.includes(needle)) return 3;
  const kw = ((node.metadata as { keywords?: string[] } | undefined)?.keywords ?? []).join(" ");
  const hay = `${type} ${node.description ?? ""} ${kw} ${cat} ${categoryLabel(cat)}`.toLowerCase();
  return hay.includes(needle) ? 4 : null;
}

/**
 * Group the catalog for the palette. Without a query: core categories first (in [`CORE_CATEGORIES`] order), then the rest by
 * label, items by name. With a query: only matches, best match first, and groups ordered by their best match.
 */
export function filterCatalog(catalog: Catalog, q: string): Array<[string, PaletteItem[]]> {
  const needle = q.trim().toLowerCase();
  const groups: Array<{ cat: string; best: number; items: Array<PaletteItem & { score: number }> }> = [];
  for (const [cat, comps] of Object.entries(catalog)) {
    const items: Array<PaletteItem & { score: number }> = [];
    for (const [type, node] of Object.entries(comps)) {
      const score = matchScore(type, node, cat, needle);
      if (score !== null) items.push({ type, node, score });
    }
    if (!items.length) continue;
    items.sort((a, b) => a.score - b.score || (a.node.display_name ?? a.type).localeCompare(b.node.display_name ?? b.type));
    groups.push({ cat, best: items[0].score, items });
  }
  groups.sort((a, b) => (needle ? a.best - b.best : 0) || compareCategories(a.cat, b.cat));
  return groups.map((g) => [g.cat, g.items.map(({ type, node }) => ({ type, node }))]);
}

export interface Rect {
  x: number;
  y: number;
  width: number;
  height: number;
}

function overlaps(a: Rect, b: Rect, gap: number): boolean {
  return a.x < b.x + b.width + gap && b.x < a.x + a.width + gap && a.y < b.y + b.height + gap && b.y < a.y + a.height + gap;
}

/**
 * A position near `want` (flow coordinates) where a new node of `size` does not overlap any of `taken`: tries `want`, then
 * steps right one node width at a time, then the next row down.
 */
export function freeSpot(want: { x: number; y: number }, size: { width: number; height: number }, taken: Rect[], gap = 40): { x: number; y: number } {
  for (let row = 0; row < 8; row++) {
    for (let col = 0; col < 8; col++) {
      const cand = { x: want.x + col * (size.width + gap), y: want.y + row * (size.height / 2 + gap), ...size };
      if (!taken.some((t) => overlaps(cand, t, gap / 2))) return { x: cand.x, y: cand.y };
    }
  }
  return want;
}
