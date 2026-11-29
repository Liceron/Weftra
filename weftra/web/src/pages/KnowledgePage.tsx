import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useRef, useState } from "react";
import { Link } from "react-router-dom";
import { createKnowledgeBase, deleteKnowledgeBase, ingestFiles, listKbChunks, listKbRuns, listKnowledgeBases, type KnowledgeBase } from "../lib/api";
import { ThemeToggle } from "../components/ThemeToggle";
import UserMenu from "../components/UserMenu";
import { errText, useUi } from "../store/uiStore";

const NAME_RE = /^[A-Za-z0-9_-]{1,64}$/;

/** Knowledge bases: create (embedding model), upload files into an ingestion job, browse chunks, delete. */
export default function KnowledgePage() {
  const qc = useQueryClient();
  const toast = useUi((s) => s.toast);
  const [selected, setSelected] = useState<string | null>(null);
  const q = useQuery({ queryKey: ["kbs"], queryFn: listKnowledgeBases, refetchInterval: (query) => ((query.state.data ?? []).some((k) => k.status === "ingesting") ? 1500 : false) });
  const [form, setForm] = useState({ name: "", embedding_provider: "OpenAI", embedding_model: "text-embedding-3-small", chunk_size: 1000, chunk_overlap: 200 });
  const reload = () => qc.invalidateQueries({ queryKey: ["kbs"] });
  const create = useMutation({
    mutationFn: () => createKnowledgeBase(form),
    onSuccess: (kb) => {
      setForm((f) => ({ ...f, name: "" }));
      setSelected(kb.name);
      void reload();
    },
    onError: (e) => toast("error", errText(e)),
  });
  const del = useMutation({
    mutationFn: deleteKnowledgeBase,
    onSuccess: () => {
      setSelected(null);
      void reload();
    },
    onError: (e) => toast("error", errText(e)),
  });
  const kb = (q.data ?? []).find((k) => k.name === selected);
  return (
    <div className="settings">
      <nav>
        <Link to="/" className="btn ghost">
          &larr; Flows
        </Link>
        <h2>Knowledge</h2>
        {(q.data ?? []).map((k) => (
          <button key={k.id} className={`link-btn ${selected === k.name ? "active" : ""}`} onClick={() => setSelected(k.name)}>
            {k.name} <span className="muted">({k.chunks})</span>
          </button>
        ))}
        <div className="nav-foot">
          <UserMenu />
          <ThemeToggle />
        </div>
      </nav>
      <main>
        <section>
          <h2>New knowledge base</h2>
          <form
            className="row wrap"
            onSubmit={(e) => {
              e.preventDefault();
              if (!NAME_RE.test(form.name)) return toast("error", "Use letters, digits, '-' and '_' (at most 64)");
              create.mutate();
            }}
          >
            <input value={form.name} onChange={(e) => setForm({ ...form, name: e.target.value })} placeholder="name" aria-label="Knowledge base name" />
            <input value={form.embedding_provider} onChange={(e) => setForm({ ...form, embedding_provider: e.target.value })} aria-label="Embedding provider" />
            <input value={form.embedding_model} onChange={(e) => setForm({ ...form, embedding_model: e.target.value })} aria-label="Embedding model" />
            <input type="number" value={form.chunk_size} onChange={(e) => setForm({ ...form, chunk_size: Number(e.target.value) })} aria-label="Chunk size" style={{ width: "6em" }} />
            <input type="number" value={form.chunk_overlap} onChange={(e) => setForm({ ...form, chunk_overlap: Number(e.target.value) })} aria-label="Chunk overlap" style={{ width: "6em" }} />
            <button className="btn primary" disabled={create.isPending}>
              Create
            </button>
          </form>
          <p className="muted">The embedding provider uses your API-key variable (for example OPENAI_API_KEY).</p>
        </section>
        {q.error && <p className="error">{errText(q.error)}</p>}
        {kb && <KbDetail kb={kb} onDelete={() => window.confirm(`Delete knowledge base ${kb.name} and its chunks?`) && del.mutate(kb.name)} onChanged={() => void reload()} />}
        {!kb && (q.data?.length ?? 0) > 0 && <p className="muted">Select a knowledge base.</p>}
      </main>
    </div>
  );
}

function KbDetail({ kb, onDelete, onChanged }: { kb: KnowledgeBase; onDelete: () => void; onChanged: () => void }) {
  const toast = useUi((s) => s.toast);
  const ref = useRef<HTMLInputElement>(null);
  const [page, setPage] = useState(1);
  const [search, setSearch] = useState("");
  const runs = useQuery({ queryKey: ["kb-runs", kb.name, kb.last_job_id, kb.status], queryFn: () => listKbRuns(kb.name) });
  const chunks = useQuery({ queryKey: ["kb-chunks", kb.name, page, search, kb.chunks], queryFn: () => listKbChunks(kb.name, page, search) });
  const upload = useMutation({
    mutationFn: (files: File[]) => ingestFiles(kb.name, files),
    onSuccess: () => {
      toast("info", "Ingestion started");
      onChanged();
    },
    onError: (e) => toast("error", errText(e)),
  });
  return (
    <>
      <section>
        <h2>
          {kb.name} <span className={`badge ${kb.status}`}>{kb.status}</span>
        </h2>
        <p className="muted">
          {kb.embedding_provider} / {kb.embedding_model} - {kb.chunks} chunks, {kb.words} words, chunk size {kb.chunk_size} (overlap {kb.chunk_overlap})
        </p>
        {kb.failure_reason && <p className="error">{kb.failure_reason}</p>}
        <input
          ref={ref}
          type="file"
          multiple
          hidden
          onChange={(e) => {
            const f = Array.from(e.target.files ?? []);
            e.target.value = "";
            if (f.length) upload.mutate(f);
          }}
        />
        <button className="btn primary" disabled={upload.isPending || kb.status === "ingesting"} onClick={() => ref.current?.click()}>
          {kb.status === "ingesting" ? "Ingesting..." : "Upload files"}
        </button>{" "}
        <button className="btn danger" onClick={onDelete}>
          Delete
        </button>
      </section>
      <section>
        <h3>Ingestion runs</h3>
        <table className="grid">
          <thead>
            <tr>
              <th>Started</th>
              <th>Status</th>
              <th>Files</th>
              <th>Chunks</th>
            </tr>
          </thead>
          <tbody>
            {(runs.data ?? []).map((r) => (
              <tr key={r.id}>
                <td>{new Date(r.started_at).toLocaleString()}</td>
                <td className={r.status === "failed" ? "error" : ""}>{r.status}</td>
                <td>
                  {r.succeeded}/{r.total_items}
                  {r.failed ? ` (${r.failed} failed)` : ""}
                </td>
                <td>{r.chunks_created}</td>
              </tr>
            ))}
          </tbody>
        </table>
        {runs.data?.length === 0 && <p className="muted">No ingestion yet.</p>}
      </section>
      <section>
        <h3>Chunks</h3>
        <input
          value={search}
          onChange={(e) => {
            setSearch(e.target.value);
            setPage(1);
          }}
          placeholder="Filter chunks"
          aria-label="Filter chunks"
        />
        {(chunks.data?.chunks ?? []).map((c) => (
          <div key={c.id} className="chunk">
            <div className="muted">
              {String((c.metadata as { title?: string }).title ?? "")} #{String((c.metadata as { chunk_index?: number }).chunk_index ?? "")} - {c.char_count} chars
            </div>
            <pre>{c.content}</pre>
          </div>
        ))}
        {chunks.data && chunks.data.total_pages > 1 && (
          <div className="row">
            <button className="btn sm" disabled={page <= 1} onClick={() => setPage(page - 1)}>
              Previous
            </button>
            <span>
              {page} / {chunks.data.total_pages}
            </span>
            <button className="btn sm" disabled={page >= chunks.data.total_pages} onClick={() => setPage(page + 1)}>
              Next
            </button>
          </div>
        )}
        {chunks.error && <p className="error">{errText(chunks.error)}</p>}
      </section>
    </>
  );
}
