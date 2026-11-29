import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { addMcpServer, deleteMcpServer, getMcpServer, listMcpServers, patchMcpServer } from "../lib/api";
import { hasMaskedSecrets, parseMcpConfig } from "../lib/mcp";
import { errText, useUi } from "../store/uiStore";

const EXAMPLE = '{\n  "url": "https://mcp.example.com/mcp",\n  "headers": {"Authorization": "Bearer <token>"}\n}';

/** Settings > MCP servers: the user's MCP server configurations (secrets are shown masked). */
export function McpServers() {
  const qc = useQueryClient();
  const toast = useUi((s) => s.toast);
  const [counts, setCounts] = useState(false);
  const q = useQuery({ queryKey: ["mcp-servers", counts], queryFn: () => listMcpServers(counts) });
  const [name, setName] = useState("");
  const [text, setText] = useState(EXAMPLE);
  const [editing, setEditing] = useState<string | null>(null);
  const reload = () => qc.invalidateQueries({ queryKey: ["mcp-servers"] });
  const save = useMutation({
    mutationFn: async () => {
      const { entries, error } = parseMcpConfig(text, editing ?? name);
      if (error) throw new Error(error);
      for (const [n, cfg] of entries) {
        if (editing) await patchMcpServer(n, cfg);
        else await addMcpServer(n, cfg);
      }
      return entries.length;
    },
    onSuccess: (n) => {
      toast("success", editing ? "Server updated" : `${n} server(s) added`);
      setEditing(null);
      setName("");
      setText(EXAMPLE);
      void reload();
    },
    onError: (e) => toast("error", errText(e)),
  });
  const del = useMutation({ mutationFn: deleteMcpServer, onSuccess: reload, onError: (e) => toast("error", errText(e)) });
  const edit = async (n: string) => {
    try {
      const cfg = await getMcpServer(n);
      setEditing(n);
      setText(JSON.stringify(cfg, null, 2));
    } catch (e) {
      toast("error", errText(e));
    }
  };
  return (
    <section>
      <h2>MCP servers</h2>
      <p className="muted">Servers used by the MCP Tools component. Credentials are stored encrypted and shown as ******** (keep the mask to keep the stored value).</p>
      <label className="row">
        <input type="checkbox" checked={counts} onChange={(e) => setCounts(e.target.checked)} /> Check servers (tool counts)
      </label>
      <table className="grid">
        <thead>
          <tr>
            <th>Name</th>
            <th>Mode</th>
            <th>Tools</th>
            <th />
          </tr>
        </thead>
        <tbody>
          {(q.data ?? []).map((s) => (
            <tr key={s.name}>
              <td>{s.name}</td>
              <td>{s.mode ?? ""}</td>
              <td title={s.error}>{s.toolsCount ?? (s.error ? <span className="error">{s.error}</span> : "")}</td>
              <td className="right">
                <button className="link-btn" onClick={() => void edit(s.name)}>
                  Edit
                </button>{" "}
                <button className="link-btn danger" onClick={() => window.confirm(`Delete MCP server ${s.name}?`) && del.mutate(s.name)}>
                  Delete
                </button>
              </td>
            </tr>
          ))}
        </tbody>
      </table>
      {q.data?.length === 0 && <p className="muted">No MCP servers.</p>}
      {q.error && <p className="error">{errText(q.error)}</p>}
      <h3>{editing ? `Edit ${editing}` : "Add a server"}</h3>
      <form
        onSubmit={(e) => {
          e.preventDefault();
          save.mutate();
        }}
      >
        {!editing && <input value={name} onChange={(e) => setName(e.target.value)} placeholder="Name (not needed for an mcpServers object)" aria-label="Server name" />}
        <textarea className="code" rows={8} value={text} onChange={(e) => setText(e.target.value)} aria-label="Server configuration (JSON)" />
        {editing && hasMaskedSecrets(JSON.parse(safeJson(text))) && <p className="muted">Masked values keep the stored secrets.</p>}
        <div className="row">
          <button className="btn primary" disabled={save.isPending}>
            {editing ? "Save" : "Add"}
          </button>
          {editing && (
            <button
              type="button"
              className="btn"
              onClick={() => {
                setEditing(null);
                setText(EXAMPLE);
              }}
            >
              Cancel
            </button>
          )}
        </div>
      </form>
    </section>
  );
}

function safeJson(t: string): string {
  try {
    JSON.parse(t);
    return t;
  } catch {
    return "{}";
  }
}
