import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useRef, useState } from "react";
import {
  activateVersion,
  createMemory,
  createVersion,
  deleteMemory,
  deleteVersion,
  flushMemory,
  getFlow,
  getTrace,
  listMemories,
  listMemorySessions,
  listTraces,
  listVersions,
  patchFlow,
  patchMemory,
  setFlowAccess,
  type MemoryBase,
} from "../lib/api";
import { reloadFlow, saveNow } from "../lib/autosave";
import { publicPlaygroundUrl } from "../lib/publicPlayground";
import { errText, useUi } from "../store/uiStore";
import { Modal } from "./Modal";

export type FlowToolsTab = "versions" | "memories" | "traces" | "a2a" | "share";
const TABS: FlowToolsTab[] = ["versions", "memories", "traces", "a2a", "share"];

/** Per-flow tools: version history, memory bases, run traces, A2A exposure and the shareable playground. */
export function FlowTools({ flowId, onClose, initialTab = "versions" }: { flowId: string; onClose: () => void; initialTab?: FlowToolsTab }) {
  const [tab, setTab] = useState<FlowToolsTab>(initialTab);
  return (
    <Modal title="Flow settings" onClose={onClose} wide>
      <div className="tabs" role="tablist">
        {TABS.map((t) => (
          <button key={t} role="tab" aria-selected={tab === t} className={`btn sm ${tab === t ? "on" : "ghost"}`} onClick={() => setTab(t)}>
            {t === "a2a" ? "A2A" : t[0].toUpperCase() + t.slice(1)}
          </button>
        ))}
      </div>
      {tab === "versions" ? (
        <Versions flowId={flowId} />
      ) : tab === "memories" ? (
        <Memories flowId={flowId} />
      ) : tab === "traces" ? (
        <Traces flowId={flowId} />
      ) : tab === "a2a" ? (
        <A2a flowId={flowId} />
      ) : (
        <Share flowId={flowId} />
      )}
    </Modal>
  );
}

/** Shareable playground: `access_type` PUBLIC lets anyone with the link chat with the stored flow. */
function Share({ flowId }: { flowId: string }) {
  const qc = useQueryClient();
  const toast = useUi((s) => s.toast);
  const linkRef = useRef<HTMLInputElement>(null);
  const q = useQuery({ queryKey: ["flow-meta", flowId], queryFn: () => getFlow(flowId) });
  const shared = q.data?.access_type === "PUBLIC";
  const toggle = useMutation({
    mutationFn: async (on: boolean) => {
      // visitors run the stored graph, so the canvas is saved first
      await saveNow();
      return setFlowAccess(flowId, on ? "PUBLIC" : "PRIVATE");
    },
    onSuccess: (flow, on) => {
      toast("success", on ? "The playground is shared" : "The playground is private again");
      qc.setQueryData(["flow-meta", flowId], flow);
    },
    onError: (e) => toast("error", errText(e)),
  });
  const url = publicPlaygroundUrl(window.location.origin, flowId);
  const copy = async () => {
    try {
      // the Clipboard API exists only in secure contexts (https or localhost)
      if (!navigator.clipboard) throw new Error("no clipboard");
      await navigator.clipboard.writeText(url);
      toast("success", "Link copied");
    } catch {
      linkRef.current?.select();
      toast("info", "Press Ctrl+C to copy the selected link");
    }
  };
  return (
    <section>
      <label className="row">
        <input
          type="checkbox"
          checked={toggle.isPending ? !!toggle.variables : shared}
          disabled={q.isLoading || toggle.isPending}
          onChange={(e) => toggle.mutate(e.target.checked)}
        />
        Shareable playground
      </label>
      <p className="muted">
        Anyone with the link can chat with this flow without logging in. Runs use the saved flow with your credentials and variables; visitors never
        see secret field values, and each visitor only sees their own chats. Runs are limited to 10 per minute per visitor and per network address.
      </p>
      {shared && (
        <div className="row">
          <input ref={linkRef} readOnly value={url} aria-label="Public playground link" onFocus={(e) => e.currentTarget.select()} />
          <button className="btn" onClick={() => void copy()}>
            Copy link
          </button>
          <a className="btn" href={url} target="_blank" rel="noopener noreferrer">
            Open
          </a>
        </div>
      )}
      {q.error && <p className="error">{errText(q.error)}</p>}
    </section>
  );
}

function Versions({ flowId }: { flowId: string }) {
  const qc = useQueryClient();
  const toast = useUi((s) => s.toast);
  const q = useQuery({ queryKey: ["versions", flowId], queryFn: () => listVersions(flowId) });
  const [desc, setDesc] = useState("");
  const reload = () => qc.invalidateQueries({ queryKey: ["versions", flowId] });
  const snap = useMutation({
    mutationFn: async () => {
      await saveNow();
      return createVersion(flowId, desc);
    },
    onSuccess: () => {
      setDesc("");
      toast("success", "Snapshot saved");
      void reload();
    },
    onError: (e) => toast("error", errText(e)),
  });
  const restore = useMutation({
    mutationFn: async (v: { id: string; saveDraft: boolean }) => {
      await saveNow();
      await activateVersion(flowId, v.id, v.saveDraft);
      await reloadFlow(flowId);
    },
    onSuccess: () => {
      toast("success", "Version restored");
      void reload();
    },
    onError: (e) => toast("error", errText(e)),
  });
  const del = useMutation({ mutationFn: (id: string) => deleteVersion(flowId, id), onSuccess: reload, onError: (e) => toast("error", errText(e)) });
  return (
    <section>
      <form
        className="row"
        onSubmit={(e) => {
          e.preventDefault();
          snap.mutate();
        }}
      >
        <input value={desc} onChange={(e) => setDesc(e.target.value)} placeholder="Description of this snapshot" aria-label="Snapshot description" />
        <button className="btn primary" disabled={snap.isPending}>
          Save snapshot
        </button>
      </form>
      <table className="grid">
        <thead>
          <tr>
            <th>#</th>
            <th>Description</th>
            <th>Saved</th>
            <th />
          </tr>
        </thead>
        <tbody>
          {(q.data ?? []).map((v) => (
            <tr key={v.id}>
              <td>{v.version_number}</td>
              <td>{v.description || <span className="muted">(none)</span>}</td>
              <td>{new Date(v.created_at).toLocaleString()}</td>
              <td className="right">
                <button className="link-btn" onClick={() => window.confirm("Restore this version? The current draft is saved as a snapshot first.") && restore.mutate({ id: v.id, saveDraft: true })}>
                  Restore
                </button>{" "}
                <button className="link-btn danger" onClick={() => window.confirm(`Delete version ${v.version_number}?`) && del.mutate(v.id)}>
                  Delete
                </button>
              </td>
            </tr>
          ))}
        </tbody>
      </table>
      {q.data?.length === 0 && <p className="muted">No snapshots yet.</p>}
      {q.error && <p className="error">{errText(q.error)}</p>}
    </section>
  );
}

function MemoryRow({ m, onChange }: { m: MemoryBase; onChange: () => void }) {
  const toast = useUi((s) => s.toast);
  const [open, setOpen] = useState(false);
  const sessions = useQuery({ queryKey: ["memory-sessions", m.id], queryFn: () => listMemorySessions(m.id), enabled: open });
  const run = async (f: () => Promise<unknown>, ok: string) => {
    try {
      await f();
      toast("success", ok);
      onChange();
      void sessions.refetch();
    } catch (e) {
      toast("error", errText(e));
    }
  };
  return (
    <>
      <tr>
        <td>
          <button className="link-btn" onClick={() => setOpen(!open)} aria-expanded={open}>
            {m.name}
          </button>
        </td>
        <td>{m.embedding_model}</td>
        <td>
          <input type="number" min={1} defaultValue={m.threshold} style={{ width: "5em" }} onBlur={(e) => Number(e.target.value) !== m.threshold && void run(() => patchMemory(m.id, { threshold: Number(e.target.value) }), "Threshold updated")} aria-label="Threshold" />
        </td>
        <td>
          <input type="checkbox" checked={m.auto_capture} onChange={(e) => void run(() => patchMemory(m.id, { auto_capture: e.target.checked }), "Updated")} aria-label="Auto capture" />
        </td>
        <td className="right">
          <button className="link-btn" onClick={() => void run(() => flushMemory(m.id), "Captured pending messages")}>
            Flush
          </button>{" "}
          <button className="link-btn danger" onClick={() => window.confirm(`Delete memory base ${m.name}?`) && void run(() => deleteMemory(m.id), "Deleted")}>
            Delete
          </button>
        </td>
      </tr>
      {open && (
        <tr>
          <td colSpan={5}>
            {(sessions.data ?? []).map((s) => (
              <div key={s.session_id} className="muted">
                {s.session_id}: {s.total_processed} captured, {s.pending_count} runs pending{s.last_sync_at ? `, last ${new Date(s.last_sync_at).toLocaleString()}` : ""}
              </div>
            ))}
            {sessions.data?.length === 0 && <span className="muted">No sessions yet.</span>}
          </td>
        </tr>
      )}
    </>
  );
}

function Memories({ flowId }: { flowId: string }) {
  const qc = useQueryClient();
  const toast = useUi((s) => s.toast);
  const q = useQuery({ queryKey: ["memories", flowId], queryFn: () => listMemories(flowId) });
  const [form, setForm] = useState({ name: "", embedding_provider: "OpenAI", embedding_model: "text-embedding-3-small", threshold: 10 });
  const reload = () => qc.invalidateQueries({ queryKey: ["memories", flowId] });
  const add = useMutation({
    mutationFn: () => createMemory({ ...form, flow_id: flowId, auto_capture: true }),
    onSuccess: () => {
      setForm((f) => ({ ...f, name: "" }));
      void reload();
    },
    onError: (e) => toast("error", errText(e)),
  });
  return (
    <section>
      <p className="muted">A memory base captures this flow's chat messages into its own knowledge base after the given number of runs per session; the Memory Base component searches it.</p>
      <form
        className="row"
        onSubmit={(e) => {
          e.preventDefault();
          if (form.name.trim()) add.mutate();
        }}
      >
        <input value={form.name} onChange={(e) => setForm({ ...form, name: e.target.value })} placeholder="Name" aria-label="Memory base name" />
        <input value={form.embedding_provider} onChange={(e) => setForm({ ...form, embedding_provider: e.target.value })} placeholder="Embedding provider" aria-label="Embedding provider" />
        <input value={form.embedding_model} onChange={(e) => setForm({ ...form, embedding_model: e.target.value })} placeholder="Embedding model" aria-label="Embedding model" />
        <input type="number" min={1} value={form.threshold} onChange={(e) => setForm({ ...form, threshold: Number(e.target.value) })} aria-label="Threshold" style={{ width: "5em" }} />
        <button className="btn primary" disabled={add.isPending}>
          Add
        </button>
      </form>
      <table className="grid">
        <thead>
          <tr>
            <th>Name</th>
            <th>Embedding model</th>
            <th>Runs per capture</th>
            <th>Auto</th>
            <th />
          </tr>
        </thead>
        <tbody>
          {(q.data ?? []).map((m) => (
            <MemoryRow key={m.id} m={m} onChange={() => void reload()} />
          ))}
        </tbody>
      </table>
      {q.data?.length === 0 && <p className="muted">No memory bases for this flow.</p>}
      {q.error && <p className="error">{errText(q.error)}</p>}
    </section>
  );
}

function Traces({ flowId }: { flowId: string }) {
  const q = useQuery({ queryKey: ["traces", flowId], queryFn: () => listTraces(flowId) });
  const [open, setOpen] = useState<string | null>(null);
  const detail = useQuery({ queryKey: ["trace", open], queryFn: () => getTrace(open as string), enabled: !!open });
  return (
    <section>
      <table className="grid">
        <thead>
          <tr>
            <th>Started</th>
            <th>Session</th>
            <th>Status</th>
            <th>Latency</th>
            <th>Output</th>
          </tr>
        </thead>
        <tbody>
          {(q.data?.traces ?? []).map((t) => (
            <tr key={t.id} onClick={() => setOpen(open === t.id ? null : t.id)} className="clickable">
              <td>{new Date(t.startTime).toLocaleString()}</td>
              <td>{t.sessionId}</td>
              <td className={t.status === "error" ? "error" : ""}>{t.status}</td>
              <td>{t.totalLatencyMs} ms</td>
              <td>{(t.output?.text ?? "").slice(0, 80)}</td>
            </tr>
          ))}
        </tbody>
      </table>
      {q.data?.traces.length === 0 && <p className="muted">No runs traced yet.</p>}
      {open && detail.data && (
        <div className="spans">
          <h4>Spans</h4>
          {detail.data.spans.map((s) => (
            <div key={s.id} className={`span ${s.status}`}>
              <code>{s.type}</code> {s.name} <span className="muted">{s.latencyMs} ms</span>
              {s.error && <div className="error">{s.error}</div>}
            </div>
          ))}
        </div>
      )}
      {q.error && <p className="error">{errText(q.error)}</p>}
    </section>
  );
}

function A2a({ flowId }: { flowId: string }) {
  const qc = useQueryClient();
  const toast = useUi((s) => s.toast);
  const q = useQuery({ queryKey: ["flow-meta", flowId], queryFn: () => getFlow(flowId) });
  const enabled = !!(q.data as { a2a_enabled?: boolean } | undefined)?.a2a_enabled;
  const toggle = useMutation({
    mutationFn: async (on: boolean) => {
      await saveNow();
      await patchFlow(flowId, { a2a_enabled: on });
    },
    onSuccess: () => qc.invalidateQueries({ queryKey: ["flow-meta", flowId] }),
    onError: (e) => toast("error", errText(e)),
  });
  const card = `${window.location.origin}/api/v1/a2a/${flowId}/.well-known/agent-card.json`;
  return (
    <section>
      <label className="row">
        <input type="checkbox" checked={enabled} disabled={q.isLoading || toggle.isPending} onChange={(e) => toggle.mutate(e.target.checked)} />
        Expose this flow as an A2A agent
      </label>
      {enabled && (
        <>
          <p>
            Agent card: <code>{card}</code>
          </p>
          <p>
            JSON-RPC endpoint: <code>{`${window.location.origin}/api/v1/a2a/${flowId}/jsonrpc`}</code> (an API key or session is required unless the flow is public).
          </p>
        </>
      )}
    </section>
  );
}
