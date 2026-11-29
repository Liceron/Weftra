import { cancelBuild, startBuild } from "./api";
import { finishBuild, initialBuildState, reduceBuildEvent } from "./buildEvents";
import { isField, isToolMode } from "./template";
import { saveNow } from "./autosave";
import { streamEvents } from "./stream";
import { useEditor } from "../store/editorStore";
import { useUi, errText } from "../store/uiStore";
import type { NodeData } from "./types";

let abort: AbortController | null = null;
let jobId: string | null = null;

/** Required, visible fields that have no value and no incoming edge. */
export function missingRequired(): string[] {
  const { nodes, edges } = useEditor.getState();
  const out: string[] = [];
  for (const n of nodes) {
    if (n.type !== "genericNode") continue;
    const d = n.data as NodeData;
    const toolMode = isToolMode(d.node);
    for (const [name, f] of Object.entries(d.node.template)) {
      if (!isField(f) || name === "code" || f.show === false || !f.required) continue;
      // a component used as a tool gets its tool-mode fields from the agent at call time (Langflow skips them too)
      if (toolMode && f.tool_mode) continue;
      if (f.type === "bool" || f.type === "other" || f.type === "tools") continue;
      const connected = edges.some((e) => e.target === n.id && (e.data?.targetHandle as { fieldName?: string } | undefined)?.fieldName === name);
      const empty = f.value === "" || f.value === null || f.value === undefined || (Array.isArray(f.value) && f.value.length === 0);
      if (empty && !connected && f.type !== "model") out.push(`${d.node.display_name ?? d.type}: ${f.display_name ?? name}`);
    }
  }
  return out;
}

export interface BuildOpts {
  startId?: string;
  stopId?: string;
}

/** Start a build over the live canvas and fold the NDJSON event stream into the editor store. */
export async function runBuild(opts: BuildOpts = {}): Promise<void> {
  const st = useEditor.getState();
  const ui = useUi.getState();
  if (!st.flowId || st.build.running) return;
  const missing = missingRequired();
  if (missing.length) {
    ui.toast("error", `Missing required values: ${missing.slice(0, 4).join("; ")}${missing.length > 4 ? "..." : ""}`);
    return;
  }
  await saveNow();
  ui.setDock(true, "run");
  ui.setInspect(null);
  st.setBuild(() => ({ ...initialBuildState(), running: true }));
  abort = new AbortController();
  try {
    const params: Record<string, string> = {};
    if (opts.startId) params.start_component_id = opts.startId;
    if (opts.stopId) params.stop_component_id = opts.stopId;
    const r = await startBuild(st.flowId, { inputs: { session: st.flowId }, data: st.toGraph() }, params);
    jobId = r.job_id;
    await streamEvents(`/api/v1/build/${r.job_id}/events`, { signal: abort.signal }, (e) => useEditor.getState().setBuild((b) => reduceBuildEvent(b, e)));
    useEditor.getState().setBuild(finishBuild);
  } catch (e) {
    if ((e as Error).name !== "AbortError") {
      useEditor.getState().setBuild((b) => ({ ...finishBuild(b), errors: [...b.errors, errText(e)] }));
      useUi.getState().toast("error", `Build failed: ${errText(e)}`);
    } else {
      useEditor.getState().setBuild(finishBuild);
    }
  } finally {
    abort = null;
    jobId = null;
  }
}

export async function stopBuild(): Promise<void> {
  const id = jobId;
  if (id) {
    try {
      await cancelBuild(id);
    } catch {
      /* the stream abort below is enough */
    }
  }
  abort?.abort();
}
