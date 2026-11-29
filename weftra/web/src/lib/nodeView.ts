import type { NodeBuild } from "./buildEvents";
import { isField } from "./template";
import type { FrontendNode, TemplateField } from "./types";

export type PortShape = "circle" | "square" | "diamond" | "dashed";

/** Port shape by data type (DESIGN.md): square = language model, diamond = tool, dashed = memory, circle = data. */
export function portShape(types: Array<string | null | undefined> | null | undefined): PortShape {
  const t = new Set((types ?? []).filter(Boolean) as string[]);
  if (t.has("Tool")) return "diamond";
  if (t.has("LanguageModel")) return "square";
  if (t.has("Memory")) return "dashed";
  return "circle";
}

const CLUSTER_TYPES = new Set(["Tool", "LanguageModel", "Memory"]);

/** An agent-like component: it has a `tools` field that accepts Tool connections. */
export function isAgentLike(node: FrontendNode): boolean {
  const f = node.template?.tools;
  return isField(f) && (f.input_types ?? []).includes("Tool");
}

/** Fields of an agent-like node whose port sits on the bottom edge (model, tools, memory), n8n-style. */
export function isClusterField(node: FrontendNode, field: TemplateField): boolean {
  if (!isAgentLike(node)) return false;
  if (field.type === "model") return true;
  return (field.input_types ?? []).some((t) => CLUSTER_TYPES.has(t));
}

/** Short label of a port in the bottom bar. */
export function clusterLabel(name: string, field: TemplateField): string {
  if (field.type === "model" || (field.input_types ?? []).includes("LanguageModel")) return "Model";
  if ((field.input_types ?? []).includes("Tool")) return "Tools";
  if ((field.input_types ?? []).includes("Memory")) return "Memory";
  return field.display_name ?? name;
}

/** Duration of a built component from the server's `timedelta` (seconds), else its `duration` text. */
export function formatDuration(b: NodeBuild | undefined): string | null {
  const td = b?.data?.timedelta;
  if (typeof td === "number" && Number.isFinite(td)) return formatSeconds(td);
  const d = b?.data?.duration;
  return typeof d === "string" && d ? d : null;
}

export function formatSeconds(s: number): string {
  const ms = s * 1000;
  if (ms < 1) return `${ms.toFixed(2)} ms`;
  if (ms < 10) return `${ms.toFixed(1)} ms`;
  if (ms < 1000) return `${Math.round(ms)} ms`;
  if (s < 60) return `${s.toFixed(s < 10 ? 2 : 1)} s`;
  return `${Math.floor(s / 60)} m ${Math.round(s % 60)} s`;
}

interface Placed {
  position: { x: number; y: number };
  measured?: { width?: number; height?: number };
  height?: number;
}

const heightOf = (n: Placed, fallback: number) => n.measured?.height ?? n.height ?? fallback;

/**
 * Whether a tool / model / memory port of an agent sits on its bottom edge. Only when every connected source lies below
 * the agent's middle (or nothing is connected yet): imported Langflow layouts put tools beside the agent and keep side
 * ports, so their wires do not loop; new flows built below the agent get the cluster.
 */
export function bottomPort(agent: Placed, sources: Array<Placed | undefined>): boolean {
  const mid = agent.position.y + heightOf(agent, 300) / 2;
  return sources.every((s) => !!s && s.position.y > mid);
}

interface GraphNode extends Placed {
  id: string;
  data?: unknown;
}
interface GraphEdge {
  source: string;
  target: string;
  data?: { targetHandle?: unknown } | Record<string, unknown>;
}

const fieldOf = (e: GraphEdge) => ((e.data as { targetHandle?: { fieldName?: string } } | undefined)?.targetHandle?.fieldName ?? "");

/** Whether `agent`'s port for `fieldName` sits on its bottom edge (a cluster field whose sources all lie below it). */
export function fieldOnBottom(agent: GraphNode, fieldName: string, nodes: GraphNode[], edges: GraphEdge[]): boolean {
  const node = (agent.data as { node?: FrontendNode } | undefined)?.node;
  const f = node?.template?.[fieldName];
  if (!node || !isField(f) || !isClusterField(node, f)) return false;
  const srcs = edges.filter((e) => e.target === agent.id && fieldOf(e) === fieldName).map((e) => nodes.find((n) => n.id === e.source));
  return bottomPort(agent, srcs);
}

/**
 * A tool's output points up only when every port it feeds is on its agent's bottom edge; otherwise right. So a tool
 * below an agent whose other tools sit beside it (side port) does not draw a looping wire.
 */
export function toolPointsUp(toolId: string, nodes: GraphNode[], edges: GraphEdge[]): boolean {
  const out = edges.filter((e) => e.source === toolId);
  return (
    out.length > 0 &&
    out.every((e) => {
      const t = nodes.find((n) => n.id === e.target);
      return !!t && fieldOnBottom(t, fieldOf(e), nodes, edges);
    })
  );
}
