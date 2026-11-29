import { ApiError, getFlow, patchFlow } from "./api";
import { useEditor } from "../store/editorStore";

let timer: ReturnType<typeof setTimeout> | undefined;
let inflight: Promise<void> | null = null;

/** Persist the current canvas with `PATCH /flows/{id}` and `If-Match: <version_token>`. */
export async function saveNow(): Promise<void> {
  clearTimeout(timer);
  if (inflight) await inflight;
  const s = useEditor.getState();
  if (!s.flowId || s.saveState === "idle" || s.saveState === "saved" || s.saveState === "conflict") return;
  const rev = s.rev;
  s.setSave("saving");
  inflight = (async () => {
    try {
      const body = { name: s.name, description: s.description, data: s.toGraph() };
      const r = await patchFlow(s.flowId as string, body, s.versionToken);
      const cur = useEditor.getState();
      // changes made while the request was in flight keep the state dirty
      cur.setSave(cur.rev === rev ? "saved" : "dirty", undefined, r.version_token);
    } catch (e) {
      const cur = useEditor.getState();
      if (e instanceof ApiError && e.status === 412) cur.setSave("conflict", "The flow was changed elsewhere. Reload to get the latest version.");
      else cur.setSave("error", e instanceof Error ? e.message : String(e));
    } finally {
      inflight = null;
    }
  })();
  await inflight;
}

export function scheduleSave(delayMs = 1200): void {
  clearTimeout(timer);
  timer = setTimeout(() => void saveNow(), delayMs);
}

export function cancelScheduledSave(): void {
  clearTimeout(timer);
}

/** Re-read the flow from the server, discarding local edits (used after a version conflict). */
export async function reloadFlow(id: string): Promise<void> {
  cancelScheduledSave();
  useEditor.getState().load(await getFlow(id));
}
