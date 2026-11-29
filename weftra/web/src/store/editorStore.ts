import type { Edge, EdgeChangeset, Node, NodeChangeset } from "@xyflow/react";
import { create } from "zustand";
import { buildEdge, cleanEdges, type EdgeLike, type NodeLike } from "../lib/compat";
import { initialBuildState, type BuildState } from "../lib/buildEvents";
import { decodeSource, decodeTarget, encodeHandle, normalizeEdgeHandles } from "../lib/handles";
import { makeNodeId, newNodeFromTemplate } from "../lib/template";
import type { FlowGraph, FlowRecord, FlowViewport, FrontendNode, NodeData, TemplateField } from "../lib/types";

export type FNode = Node<NodeData> | Node<Record<string, unknown>>;
export type FEdge = Edge<Record<string, unknown>>;
interface Snap {
  nodes: FNode[];
  edges: FEdge[];
}
export type SaveState = "idle" | "dirty" | "saving" | "saved" | "error" | "conflict";

const HISTORY_LIMIT = 100;
export const TOOL_OUTPUT = {
  name: "component_as_tool",
  display_name: "Toolset",
  method: "to_toolkit",
  types: ["Tool"],
  selected: "Tool",
  cache: true,
  allows_loop: false,
  group_outputs: false,
  tool_mode: false,
  value: "__UNDEFINED__",
};

interface EditorState {
  flowId: string | null;
  name: string;
  description: string;
  versionToken?: string;
  nodes: FNode[];
  edges: FEdge[];
  viewport: FlowViewport;
  past: Snap[];
  future: Snap[];
  /** increments on every persistent change (drives autosave) */
  rev: number;
  saveState: SaveState;
  saveError?: string;
  build: BuildState;
  brokenEdgeCount: number;
  lastSnapAt: number;
  lastSnapKey: string;

  load(flow: FlowRecord): void;
  reset(): void;
  setMeta(m: { name?: string; description?: string }): void;
  setViewport(v: FlowViewport): void;
  snapshot(key?: string): void;
  undo(): void;
  redo(): void;
  onNodesChange(c: NodeChangeset<Node>): void;
  onEdgesChange(c: EdgeChangeset<Edge>): void;
  connect(c: { source: string; target: string; sourceHandle: string; targetHandle: string }): void;
  addNode(node: FNode): void;
  addTemplateNode(type: string, template: FrontendNode, pos: { x: number; y: number }): string;
  addNote(pos: { x: number; y: number }): void;
  deleteSelected(): void;
  duplicateSelected(): void;
  patchNodeData(id: string, fn: (d: NodeData) => NodeData, key?: string): void;
  patchField(nodeId: string, field: string, patch: Partial<TemplateField>): void;
  setSelectedOutput(nodeId: string, outputName: string, type: string): void;
  setToolMode(nodeId: string, on: boolean, catalogTemplate?: FrontendNode): void;
  setBuild(fn: (b: BuildState) => BuildState): void;
  setSave(s: SaveState, err?: string, token?: string): void;
  toGraph(): FlowGraph;
}

const strip = (n: FNode): Record<string, unknown> => {
  // eslint-disable-next-line @typescript-eslint/no-unused-vars
  const { selected, dragging, measured, resizing, positionAbsolute, ...rest } = n as Record<string, unknown>;
  return rest;
};
const stripEdge = (e: FEdge): Record<string, unknown> => {
  // eslint-disable-next-line @typescript-eslint/no-unused-vars
  const { selected, ...rest } = e as Record<string, unknown>;
  return rest;
};

const asNodeLikes = (nodes: FNode[]): NodeLike[] => nodes.filter((n) => n.type === "genericNode").map((n) => n as unknown as NodeLike);

export const useEditor = create<EditorState>((set, get) => ({
  flowId: null,
  name: "",
  description: "",
  nodes: [],
  edges: [],
  viewport: { x: 0, y: 0, zoom: 1 },
  past: [],
  future: [],
  rev: 0,
  saveState: "idle",
  build: initialBuildState(),
  brokenEdgeCount: 0,
  lastSnapAt: 0,
  lastSnapKey: "",

  load(flow) {
    const g = flow.data ?? { nodes: [], edges: [] };
    set({
      flowId: flow.id,
      name: flow.name,
      description: flow.description ?? "",
      versionToken: flow.version_token,
      nodes: (g.nodes ?? []) as unknown as FNode[],
      // Langflow exports space their handle JSON; the canvas only draws edges whose handle ids match exactly
      edges: normalizeEdgeHandles((g.edges ?? []) as unknown as FEdge[]),
      viewport: g.viewport ?? { x: 0, y: 0, zoom: 1 },
      past: [],
      future: [],
      saveState: "idle",
      saveError: undefined,
      build: initialBuildState(),
      brokenEdgeCount: 0,
    });
  },
  reset() {
    set({ flowId: null, nodes: [], edges: [], past: [], future: [], saveState: "idle", build: initialBuildState() });
  },
  setMeta(m) {
    set((s) => ({ ...m, rev: s.rev + 1, saveState: "dirty" }));
  },
  setViewport(viewport) {
    set({ viewport });
  },

  snapshot(key = "") {
    const s = get();
    const now = Date.now();
    // coalesce: bursts (node + edge removal in one gesture) and repeated edits of one field
    if (key ? key === s.lastSnapKey && now - s.lastSnapAt < 1500 : now - s.lastSnapAt < 60) {
      set({ lastSnapAt: now });
      return;
    }
    set({
      past: [...s.past, { nodes: s.nodes, edges: s.edges }].slice(-HISTORY_LIMIT),
      future: [],
      lastSnapAt: now,
      lastSnapKey: key,
    });
  },
  undo() {
    const s = get();
    const prev = s.past[s.past.length - 1];
    if (!prev) return;
    set({
      nodes: prev.nodes,
      edges: prev.edges,
      past: s.past.slice(0, -1),
      future: [...s.future, { nodes: s.nodes, edges: s.edges }],
      rev: s.rev + 1,
      saveState: "dirty",
      lastSnapKey: "",
    });
  },
  redo() {
    const s = get();
    const next = s.future[s.future.length - 1];
    if (!next) return;
    set({
      nodes: next.nodes,
      edges: next.edges,
      future: s.future.slice(0, -1),
      past: [...s.past, { nodes: s.nodes, edges: s.edges }],
      rev: s.rev + 1,
      saveState: "dirty",
      lastSnapKey: "",
    });
  },

  onNodesChange(cs) {
    const changes = cs.toArray();
    const persistent = changes.some(
      (c) => c.type === "remove" || c.type === "add" || c.type === "replace" || (c.type === "position" && c.dragging === false) || (c.type === "dimensions" && c.setAttributes),
    );
    if (changes.some((c) => c.type === "remove")) get().snapshot();
    set((s) => ({
      nodes: cs.applyTo(s.nodes as Node[]) as FNode[],
      ...(persistent ? { rev: s.rev + 1, saveState: "dirty" as SaveState } : {}),
    }));
  },
  onEdgesChange(cs) {
    const changes = cs.toArray();
    const persistent = changes.some((c) => c.type !== "select");
    if (changes.some((c) => c.type === "remove")) get().snapshot();
    set((s) => ({
      edges: cs.applyTo(s.edges as Edge[]) as FEdge[],
      ...(persistent ? { rev: s.rev + 1, saveState: "dirty" as SaveState } : {}),
    }));
  },
  connect(c) {
    const e = buildEdge(c);
    if (!e) return;
    get().snapshot();
    set((s) => {
      if (s.edges.some((x) => x.id === e.id)) return s;
      return { edges: [...s.edges.map((x) => ({ ...x, selected: false })), e as unknown as FEdge], rev: s.rev + 1, saveState: "dirty" };
    });
  },
  addNode(node) {
    get().snapshot();
    set((s) => ({ nodes: [...s.nodes.map((n) => ({ ...n, selected: false })), { ...node, selected: true }], rev: s.rev + 1, saveState: "dirty" }));
  },
  addTemplateNode(type, template, pos) {
    const n = newNodeFromTemplate(type, template, pos) as unknown as FNode;
    get().addNode(n);
    return n.id;
  },
  addNote(pos) {
    const id = makeNodeId("note");
    get().addNode({
      id,
      type: "noteNode",
      position: pos,
      width: 260,
      height: 140,
      data: { id, type: "note", node: { template: { backgroundColor: "#fef3c7" }, description: "Note", display_name: "Note" } },
    } as unknown as FNode);
  },
  deleteSelected() {
    const s = get();
    const ids = new Set(s.nodes.filter((n) => n.selected).map((n) => n.id));
    const hasEdge = s.edges.some((e) => e.selected);
    if (!ids.size && !hasEdge) return;
    get().snapshot();
    set({
      nodes: s.nodes.filter((n) => !ids.has(n.id)),
      edges: s.edges.filter((e) => !e.selected && !ids.has(e.source) && !ids.has(e.target)),
      rev: s.rev + 1,
      saveState: "dirty",
    });
  },
  duplicateSelected() {
    const s = get();
    const sel = s.nodes.filter((n) => n.selected);
    if (!sel.length) return;
    get().snapshot();
    const map = new Map<string, string>();
    const copies = sel.map((n) => {
      const base = (n.data as NodeData).type ?? "node";
      const id = makeNodeId(base);
      map.set(n.id, id);
      const data = JSON.parse(JSON.stringify(n.data)) as NodeData;
      data.id = id;
      return { ...JSON.parse(JSON.stringify(strip(n))), id, data, position: { x: n.position.x + 40, y: n.position.y + 40 }, selected: true } as FNode;
    });
    const edges: FEdge[] = [];
    for (const e of s.edges) {
      const a = map.get(e.source);
      const b = map.get(e.target);
      const sh = e.data?.sourceHandle ?? (e.sourceHandle ? decodeSource(e.sourceHandle) : null);
      const th = e.data?.targetHandle ?? (e.targetHandle ? decodeTarget(e.targetHandle) : null);
      if (!a || !b || !sh || !th) continue;
      const ne = buildEdge({
        source: a,
        target: b,
        sourceHandle: encodeHandle({ ...(sh as object), id: a }),
        targetHandle: encodeHandle({ ...(th as object), id: b }),
      });
      if (ne) edges.push(ne as unknown as FEdge);
    }
    set({
      nodes: [...s.nodes.map((n) => ({ ...n, selected: false })), ...copies],
      edges: [...s.edges, ...edges],
      rev: s.rev + 1,
      saveState: "dirty",
    });
  },

  patchNodeData(id, fn, key) {
    get().snapshot(key);
    set((s) => ({
      nodes: s.nodes.map((n) => (n.id === id ? ({ ...n, data: fn(n.data as NodeData) } as FNode) : n)),
      rev: s.rev + 1,
      saveState: "dirty",
    }));
  },
  patchField(nodeId, field, patch) {
    get().patchNodeData(
      nodeId,
      (d) => ({
        ...d,
        node: { ...d.node, template: { ...d.node.template, [field]: { ...(d.node.template[field] as TemplateField), ...patch } } },
      }),
      `field:${nodeId}:${field}`,
    );
  },
  setSelectedOutput(nodeId, outputName, type) {
    get().patchNodeData(nodeId, (d) => ({
      ...d,
      selected_output: outputName,
      node: { ...d.node, outputs: (d.node.outputs ?? []).map((o) => (o.name === outputName ? { ...o, selected: type } : o)) },
    }));
  },

  setToolMode(nodeId, on, catalogTemplate) {
    get().snapshot();
    set((s) => {
      const nodes = s.nodes.map((n) => {
        if (n.id !== nodeId) return n;
        const d = n.data as NodeData;
        const node: FrontendNode = { ...d.node, tool_mode: on };
        if (on) {
          node.outputs = [{ ...TOOL_OUTPUT } as never];
          node.base_classes = ["Tool"];
        } else if (catalogTemplate) {
          node.outputs = JSON.parse(JSON.stringify(catalogTemplate.outputs ?? []));
          node.base_classes = [...(catalogTemplate.base_classes ?? [])];
        }
        return { ...n, data: { ...d, node } } as FNode;
      });
      const cleaned = cleanEdges(asNodeLikes(nodes), s.edges as unknown as EdgeLike[]);
      return { nodes, edges: cleaned.edges as unknown as FEdge[], brokenEdgeCount: cleaned.broken.length, rev: s.rev + 1, saveState: "dirty" };
    });
  },
  setBuild(fn) {
    set((s) => ({ build: fn(s.build) }));
  },
  setSave(saveState, saveError, token) {
    set((s) => ({ saveState, saveError, versionToken: token ?? s.versionToken }));
  },
  toGraph() {
    const s = get();
    return { nodes: s.nodes.map(strip), edges: s.edges.map(stripEdge), viewport: s.viewport };
  },
}));
