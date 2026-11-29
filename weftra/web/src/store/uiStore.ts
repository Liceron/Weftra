import { create } from "zustand";

export interface Toast {
  id: number;
  kind: "info" | "error" | "success";
  text: string;
}

interface UiState {
  toasts: Toast[];
  toast(kind: Toast["kind"], text: string): void;
  dismiss(id: number): void;
  panel: "none" | "playground";
  setPanel(p: UiState["panel"]): void;
  /** The run dock under the canvas. */
  dock: boolean;
  dockTab: "run" | "outputs" | "logs";
  setDock(open: boolean, tab?: UiState["dockTab"]): void;
  inspectNode: string | null;
  setInspect(id: string | null): void;
  apiDialog: boolean;
  setApiDialog(v: boolean): void;
}

let seq = 1;
export const useUi = create<UiState>((set, get) => ({
  toasts: [],
  toast(kind, text) {
    const id = seq++;
    set({ toasts: [...get().toasts, { id, kind, text }].slice(-5) });
    setTimeout(() => get().dismiss(id), kind === "error" ? 8000 : 3500);
  },
  dismiss(id) {
    set({ toasts: get().toasts.filter((t) => t.id !== id) });
  },
  panel: "none",
  setPanel(panel) {
    set({ panel });
  },
  dock: false,
  dockTab: "run",
  setDock(dock, tab) {
    set(tab ? { dock, dockTab: tab } : { dock });
  },
  inspectNode: null,
  setInspect(inspectNode) {
    set({ inspectNode });
  },
  apiDialog: false,
  setApiDialog(apiDialog) {
    set({ apiDialog });
  },
}));

export const errText = (e: unknown): string => (e instanceof Error ? e.message : String(e));
