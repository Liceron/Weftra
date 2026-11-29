import {
  Background,
  Controls,
  MiniMap,
  ReactFlow,
  ReactFlowProvider,
  useReactFlow,
  type Connection,
  type Edge,
  type Node,
  type NodeTypes,
} from "@xyflow/react";
import "@xyflow/react/dist/style.css";
import { useQuery } from "@tanstack/react-query";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Link, useParams } from "react-router-dom";
import { ApiDialog } from "../components/ApiDialog";
import { FlowTools, type FlowToolsTab } from "../components/FlowTools";
import { GenericNode, NoteNode } from "../components/GenericNode";
import { BrandMark } from "../components/BrandMark";
import { DRAG_MIME, Palette } from "../components/Palette";
import { ThemeToggle } from "../components/ThemeToggle";
import { Playground } from "../components/Playground";
import { RunDock } from "../components/RunDock";
import { downloadFlows, getCatalog, getFlow, saveJson } from "../lib/api";
import { reloadFlow, saveNow, scheduleSave, cancelScheduledSave } from "../lib/autosave";
import { typeColor } from "../lib/colors";
import { validateConnection, type EdgeLike } from "../lib/compat";
import { decodeSource } from "../lib/handles";
import { runBuild, stopBuild } from "../lib/runBuild";
import { Icon } from "../lib/icons";
import { freeSpot } from "../lib/palette";
import { isListField } from "../lib/template";
import type { FrontendNode, NodeData } from "../lib/types";
import { useEditor } from "../store/editorStore";
import { errText, useUi } from "../store/uiStore";

const nodeTypes: NodeTypes = { genericNode: GenericNode, noteNode: NoteNode };
const SAVE_LABEL: Record<string, string> = { idle: "", dirty: "unsaved changes", saving: "saving...", saved: "saved", error: "save failed", conflict: "conflict" };
/** Footprint assumed for a node not yet measured (the generic node is 320 px wide). */
const NEW_NODE = { width: 320, height: 240 };

function isTyping(t: EventTarget | null): boolean {
  const el = t as HTMLElement | null;
  return !!el && (el.tagName === "INPUT" || el.tagName === "TEXTAREA" || el.tagName === "SELECT" || el.isContentEditable);
}

function Canvas({ searchRef }: { searchRef: React.RefObject<HTMLInputElement | null> }) {
  const rf = useReactFlow();
  const nodes = useEditor((s) => s.nodes);
  const edges = useEditor((s) => s.edges);
  const buildNodes = useEditor((s) => s.build.nodes);
  const running = useEditor((s) => s.build.running);
  // render-only edge styling (never stored): wire colour from the source's data type, live dashes into a running component
  const shownEdges = useMemo(
    () =>
      edges.map((e) => {
        const sh = typeof e.sourceHandle === "string" ? decodeSource(e.sourceHandle) : null;
        const live = running && buildNodes[e.target]?.status === "BUILDING";
        return { ...e, style: { ["--ec" as string]: typeColor(sh?.output_types?.[0]) }, className: live ? "live" : undefined, animated: false };
      }),
    [edges, buildNodes, running],
  );
  const st = useEditor.getState;
  const catalog = useQuery({ queryKey: ["catalog"], queryFn: getCatalog, staleTime: Infinity });
  const toast = useUi((s) => s.toast);
  const wrapRef = useRef<HTMLDivElement>(null);
  const rev = useEditor((s) => s.rev);
  const viewport = useRef(useEditor.getState().viewport);
  // fit only a flow that opens with nodes and no saved viewport; adding the first node to an empty flow must not zoom in on it
  const fitOnOpen = useRef(useEditor.getState().nodes.length > 0 && viewport.current.x === 0 && viewport.current.y === 0 && viewport.current.zoom === 1);

  // autosave: debounce after every persistent change
  useEffect(() => {
    if (rev > 0) scheduleSave();
  }, [rev]);

  const isValid = useCallback(
    (c: Connection | Edge) => {
      const state = useEditor.getState();
      const isList = (nodeId: string, field: string) => {
        const n = state.nodes.find((x) => x.id === nodeId);
        const f = (n?.data as NodeData | undefined)?.node?.template?.[field];
        return isListField(f as never);
      };
      return validateConnection(c as Connection, state.edges as unknown as EdgeLike[], isList).ok;
    },
    [],
  );

  const addAt = useCallback(
    (type: string, template: FrontendNode, pos?: { x: number; y: number }) => {
      const box = wrapRef.current?.getBoundingClientRect();
      // "+" / double-click: aim a little left of the viewport centre, then step aside from nodes already there
      const want = rf.screenToFlowPosition({ x: (box?.left ?? 0) + (box?.width ?? 600) * 0.3, y: (box?.top ?? 0) + (box?.height ?? 400) * 0.3 });
      const taken = st().nodes.map((n) => ({ x: n.position.x, y: n.position.y, width: n.measured?.width ?? n.width ?? NEW_NODE.width, height: n.measured?.height ?? n.height ?? NEW_NODE.height }));
      st().addTemplateNode(type, template, pos ?? freeSpot(want, NEW_NODE, taken));
    },
    [rf, st],
  );

  useEffect(() => {
    const h = (e: KeyboardEvent) => {
      const mod = e.ctrlKey || e.metaKey;
      const k = e.key.toLowerCase();
      if (mod && k === "k") {
        e.preventDefault();
        searchRef.current?.focus();
        return;
      }
      if (mod && k === "s") {
        e.preventDefault();
        void saveNow().then(() => toast("success", "Saved"));
        return;
      }
      if (mod && k === "enter") {
        e.preventDefault();
        void runBuild();
        return;
      }
      if (isTyping(e.target)) return;
      if (mod && k === "z") {
        e.preventDefault();
        if (e.shiftKey) st().redo();
        else st().undo();
      } else if (mod && k === "y") {
        e.preventDefault();
        st().redo();
      } else if (mod && k === "d") {
        e.preventDefault();
        st().duplicateSelected();
      } else if (k === "delete") {
        st().deleteSelected();
      }
    };
    window.addEventListener("keydown", h);
    return () => window.removeEventListener("keydown", h);
  }, [searchRef, st, toast]);

  return (
    <div
      className="canvas"
      ref={wrapRef}
      onDragOver={(e) => {
        if (e.dataTransfer.types.includes(DRAG_MIME)) {
          e.preventDefault();
          e.dataTransfer.dropEffect = "move";
        }
      }}
      onDrop={(e) => {
        const raw = e.dataTransfer.getData(DRAG_MIME);
        if (!raw || !catalog.data) return;
        e.preventDefault();
        const { type, category } = JSON.parse(raw) as { type: string; category: string };
        const tpl = catalog.data[category]?.[type];
        if (tpl) st().addTemplateNode(type, tpl, rf.screenToFlowPosition({ x: e.clientX, y: e.clientY }));
      }}
    >
      <ReactFlow
        nodes={nodes as Node[]}
        edges={shownEdges as Edge[]}
        nodeTypes={nodeTypes}
        onNodesChange={useEditor.getState().onNodesChange}
        onEdgesChange={useEditor.getState().onEdgesChange}
        onConnect={(c) => {
          if (c.source && c.target && c.sourceHandle && c.targetHandle) st().connect({ source: c.source, target: c.target, sourceHandle: c.sourceHandle, targetHandle: c.targetHandle });
        }}
        isValidConnection={isValid}
        onNodeDragStart={() => st().snapshot()}
        onMoveEnd={(_, v) => st().setViewport(v)}
        defaultViewport={viewport.current}
        deleteKeyCode={["Backspace", "Delete"]}
        multiSelectionKeyCode="Shift"
        minZoom={0.1}
        maxZoom={2}
        proOptions={{ hideAttribution: true }}
        fitView={fitOnOpen.current}
        fitViewOptions={{ maxZoom: 1, padding: 0.2 }}
      >
        <Background gap={20} />
        <Controls />
        <MiniMap pannable zoomable />
      </ReactFlow>
      <AddRef addAt={addAt} />
    </div>
  );
}

/** Lets the sidebar add components at the viewport centre without prop drilling through ReactFlow. */
let adder: ((type: string, t: FrontendNode) => void) | null = null;
function AddRef({ addAt }: { addAt: (type: string, t: FrontendNode) => void }) {
  useEffect(() => {
    adder = addAt;
    return () => {
      adder = null;
    };
  }, [addAt]);
  return null;
}

function TopBar({ onApi, onTools }: { onApi(): void; onTools(tab?: FlowToolsTab): void }) {
  const s = useEditor();
  const ui = useUi();
  const toast = ui.toast;
  const rf = useReactFlow();
  const exportFlow = async () => {
    try {
      await saveNow();
      const r = await downloadFlows([s.flowId as string]);
      saveJson(`${s.name || "flow"}.json`, r);
    } catch (e) {
      toast("error", errText(e));
    }
  };
  return (
    <header className="topbar">
      <Link to="/" className="btn ghost icon" title="All flows" aria-label="All flows">
        <BrandMark size={22} />
      </Link>
      <input className="flow-name" value={s.name} onChange={(e) => s.setMeta({ name: e.target.value })} aria-label="Flow name" />
      <span className={`save ${s.saveState}`} title={s.saveError}>
        {SAVE_LABEL[s.saveState]}
      </span>
      {s.saveState === "conflict" && (
        <button className="btn sm" onClick={() => void reloadFlow(s.flowId as string)}>
          Reload latest
        </button>
      )}
      {s.saveState === "error" && (
        <button className="btn sm" onClick={() => void saveNow()}>
          Retry
        </button>
      )}
      <span className="spacer" />
      <button className="btn ghost icon" onClick={() => s.undo()} disabled={!s.past.length} title="Undo (Ctrl+Z)" aria-label="Undo">
        <Icon name="undo-2" />
      </button>
      <button className="btn ghost icon" onClick={() => s.redo()} disabled={!s.future.length} title="Redo (Ctrl+Shift+Z)" aria-label="Redo">
        <Icon name="redo-2" />
      </button>
      <button className="btn ghost icon" onClick={() => s.duplicateSelected()} title="Duplicate selection (Ctrl+D)" aria-label="Duplicate selection">
        <Icon name="copy" />
      </button>
      <button className="btn ghost icon" onClick={() => s.deleteSelected()} title="Delete selection (Del)" aria-label="Delete selection">
        <Icon name="trash-2" />
      </button>
      <button className="btn ghost icon" onClick={() => s.addNote(rf.screenToFlowPosition({ x: window.innerWidth / 2, y: window.innerHeight / 2 }))} title="Add a note" aria-label="Add a note">
        <Icon name="sticky-note" />
      </button>
      <button className="btn ghost icon" onClick={exportFlow} title="Export as Langflow JSON" aria-label="Export">
        <Icon name="download" />
      </button>
      <ThemeToggle />
      <span className="sep" />
      <button className="btn" onClick={onApi} data-testid="open-api">
        <Icon name="code-xml" />
        API
      </button>
      <button className="btn" onClick={() => onTools("share")} title="Shareable playground: a public link to chat with this flow">
        <Icon name="share-2" />
        Share
      </button>
      <button className="btn" onClick={() => onTools()} title="Versions, memories, traces, A2A, sharing" data-testid="open-flow-settings">
        <Icon name="settings" />
        Flow settings
      </button>
      <button className={`btn ${ui.dock ? "on" : ""}`} onClick={() => ui.setDock(!ui.dock)} data-testid="toggle-run-panel">
        <Icon name="activity" />
        Run log
      </button>
      <button className={`btn ${ui.panel === "playground" ? "on" : ""}`} onClick={() => ui.setPanel(ui.panel === "playground" ? "none" : "playground")} data-testid="toggle-playground">
        <Icon name="messages-square" />
        Playground
      </button>
      {s.build.running ? (
        <button className="btn danger" onClick={() => void stopBuild()} data-testid="stop-flow">
          <Icon name="square" />
          Stop
        </button>
      ) : (
        <button className="btn primary" onClick={() => void runBuild()} title="Run the whole flow (Ctrl+Enter)" data-testid="run-flow">
          <Icon name="play" />
          Run
          <span className="kbd">Ctrl ↵</span>
        </button>
      )}
    </header>
  );
}

function EditorInner() {
  const { id } = useParams();
  const flowId = useEditor((s) => s.flowId);
  const loaded = flowId === id;
  const [err, setErr] = useState<string | null>(null);
  const catalog = useQuery({ queryKey: ["catalog"], queryFn: getCatalog, staleTime: Infinity });
  const ui = useUi();
  const searchRef = useRef<HTMLInputElement>(null);
  const name = useEditor((s) => s.name);
  const flowEndpoint = useRef<string | null>(null);
  const [tools, setTools] = useState<FlowToolsTab | null>(null);

  useEffect(() => {
    if (!id) return;
    let live = true;
    setErr(null);
    getFlow(id)
      .then((f) => {
        if (!live) return;
        flowEndpoint.current = (f.endpoint_name as string | null) ?? null;
        useEditor.getState().load(f);
      })
      .catch((e) => live && setErr(errText(e)));
    return () => {
      live = false;
      cancelScheduledSave();
      void saveNow();
      useEditor.getState().reset();
    };
  }, [id]);

  useEffect(() => {
    document.title = name ? `${name} · Weftra` : "Weftra Studio";
  }, [name]);

  useEffect(() => {
    const h = (e: BeforeUnloadEvent) => {
      const s = useEditor.getState().saveState;
      if (s === "dirty" || s === "saving" || s === "error") {
        e.preventDefault();
        void saveNow();
      }
    };
    window.addEventListener("beforeunload", h);
    return () => window.removeEventListener("beforeunload", h);
  }, []);

  if (err)
    return (
      <div className="center-msg">
        <p className="error">Could not load the flow: {err}</p>
        <Link to="/" className="btn">
          Back to flows
        </Link>
      </div>
    );
  if (!loaded) return <div className="center-msg muted">Loading flow...</div>;

  return (
    <div className="editor">
      <TopBar onApi={() => ui.setApiDialog(true)} onTools={(tab) => setTools(tab ?? "versions")} />
      <div className="editor-body">
        <Palette
          ref={searchRef}
          catalog={catalog.data}
          loading={catalog.isLoading}
          error={catalog.error ? errText(catalog.error) : undefined}
          onAdd={(type, node) => adder?.(type, node)}
        />
        <div className="canvas-col">
          <Canvas searchRef={searchRef} />
          {ui.dock && <RunDock />}
        </div>
        {ui.panel !== "none" && (
          <aside className="rpanel">
            <div className="rpanel-head">
              <h3>
                <Icon name="messages-square" />
                Playground
              </h3>
              <button className="btn ghost icon sm" onClick={() => ui.setPanel("none")} aria-label="Close panel">
                <Icon name="x" />
              </button>
            </div>
            <Playground />
          </aside>
        )}
      </div>
      {ui.apiDialog && <ApiDialog flowId={flowId as string} endpoint={flowEndpoint.current} onClose={() => ui.setApiDialog(false)} />}
      {tools && <FlowTools flowId={flowId as string} initialTab={tools} onClose={() => setTools(null)} />}
    </div>
  );
}

export default function EditorPage() {
  return (
    <ReactFlowProvider>
      <EditorInner />
    </ReactFlowProvider>
  );
}
