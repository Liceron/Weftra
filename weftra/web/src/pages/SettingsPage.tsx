import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useRef, useState } from "react";
import { Link, NavLink, useParams } from "react-router-dom";
import { ThemeToggle } from "../components/ThemeToggle";
import UserMenu from "../components/UserMenu";
import { createApiKey, createVariable, deleteApiKey, deleteFile, deleteFiles, deleteVariable, downloadFilesZip, listApiKeys, listFiles, listVariables, resetPassword, updateUser, updateVariable, uploadFile } from "../lib/api";
import { McpServers } from "../components/McpServers";
import { useAuth } from "../store/authStore";
import { errText, useUi } from "../store/uiStore";

/** Profile (username) and password change. Changing the password signs out every other session. */
function Account() {
  const user = useAuth((s) => s.user);
  const setUser = useAuth((s) => s.setUser);
  const toast = useUi((s) => s.toast);
  const [name, setName] = useState(user?.username ?? "");
  const [current, setCurrent] = useState("");
  const [next, setNext] = useState("");
  const [again, setAgain] = useState("");
  const [busy, setBusy] = useState(false);
  if (!user) return null;
  return (
    <section>
      <h2>Account</h2>
      <p className="muted">
        Signed in as <strong>{user.username}</strong>
        {user.is_superuser ? " (superuser)" : ""}.
      </p>
      <form
        className="inline-form"
        onSubmit={async (e) => {
          e.preventDefault();
          if (!name.trim() || name.trim() === user.username) return;
          try {
            setUser(await updateUser(user.id, { username: name.trim() }));
            toast("success", "Username updated");
          } catch (err) {
            toast("error", errText(err));
          }
        }}
      >
        <input aria-label="Username" value={name} onChange={(e) => setName(e.target.value)} />
        <button className="btn" disabled={!name.trim() || name.trim() === user.username}>
          Rename
        </button>
      </form>
      <h3>Change password</h3>
      <form
        className="stack-form"
        onSubmit={async (e) => {
          e.preventDefault();
          if (next !== again) {
            toast("error", "The new passwords do not match");
            return;
          }
          setBusy(true);
          try {
            setUser(await resetPassword(user.id, current, next));
            setCurrent("");
            setNext("");
            setAgain("");
            toast("success", "Password changed. Other sessions were signed out.");
          } catch (err) {
            toast("error", errText(err));
          } finally {
            setBusy(false);
          }
        }}
      >
        <input type="password" placeholder="Current password" autoComplete="current-password" value={current} onChange={(e) => setCurrent(e.target.value)} />
        <input type="password" placeholder="New password" autoComplete="new-password" value={next} onChange={(e) => setNext(e.target.value)} />
        <input type="password" placeholder="Repeat new password" autoComplete="new-password" value={again} onChange={(e) => setAgain(e.target.value)} />
        <button className="btn primary" disabled={busy || !current || !next}>
          Change password
        </button>
      </form>
    </section>
  );
}

function Variables() {
  const qc = useQueryClient();
  const toast = useUi((s) => s.toast);
  const q = useQuery({ queryKey: ["variables"], queryFn: listVariables });
  const [name, setName] = useState("");
  const [value, setValue] = useState("");
  const [type, setType] = useState("Credential");
  const reload = () => qc.invalidateQueries({ queryKey: ["variables"] });
  const add = useMutation({
    mutationFn: () => createVariable({ name: name.trim(), value, type }),
    onSuccess: () => {
      setName("");
      setValue("");
      void reload();
    },
    onError: (e) => toast("error", errText(e)),
  });
  const del = useMutation({ mutationFn: deleteVariable, onSuccess: reload, onError: (e) => toast("error", errText(e)) });
  return (
    <section>
      <h2>Global variables</h2>
      <p className="muted">Credential values are encrypted and never shown again. Reference a variable from a field using its picker.</p>
      <form
        className="inline-form"
        onSubmit={(e) => {
          e.preventDefault();
          if (name.trim() && value) add.mutate();
        }}
      >
        <input placeholder="NAME" value={name} onChange={(e) => setName(e.target.value)} />
        <input placeholder="value" type={type === "Credential" ? "password" : "text"} autoComplete="off" value={value} onChange={(e) => setValue(e.target.value)} />
        <select value={type} onChange={(e) => setType(e.target.value)}>
          <option>Credential</option>
          <option>Generic</option>
        </select>
        <button className="btn primary" disabled={!name.trim() || !value || add.isPending}>
          Add
        </button>
      </form>
      <table className="grid">
        <thead>
          <tr>
            <th>Name</th>
            <th>Type</th>
            <th>Value</th>
            <th />
          </tr>
        </thead>
        <tbody>
          {(q.data ?? []).map((v) => (
            <tr key={v.id}>
              <td>{v.name}</td>
              <td>{v.type}</td>
              <td>{v.type === "Credential" ? <span className="muted">hidden</span> : (v.value ?? "")}</td>
              <td className="right">
                <button
                  className="link-btn"
                  onClick={async () => {
                    const nv = window.prompt(`New value for ${v.name}${v.type === "Credential" ? " (stored encrypted)" : ""}`);
                    if (nv === null || nv === "") return;
                    try {
                      await updateVariable(v.id, { value: nv });
                      toast("success", "Updated");
                      void reload();
                    } catch (e) {
                      toast("error", errText(e));
                    }
                  }}
                >
                  Replace value
                </button>
                <button
                  className="link-btn danger"
                  onClick={() => {
                    if (window.confirm(`Delete variable ${v.name}?`)) del.mutate(v.id);
                  }}
                >
                  Delete
                </button>
              </td>
            </tr>
          ))}
        </tbody>
      </table>
      {q.error && <p className="error">{errText(q.error)}</p>}
    </section>
  );
}

function ApiKeys() {
  const qc = useQueryClient();
  const toast = useUi((s) => s.toast);
  const q = useQuery({ queryKey: ["apikeys"], queryFn: listApiKeys });
  const [name, setName] = useState("");
  const [fresh, setFresh] = useState<string | null>(null);
  const reload = () => qc.invalidateQueries({ queryKey: ["apikeys"] });
  const add = useMutation({
    mutationFn: () => createApiKey(name.trim() || "Untitled"),
    onSuccess: (k) => {
      setFresh(k.api_key);
      setName("");
      void reload();
    },
    onError: (e) => toast("error", errText(e)),
  });
  const del = useMutation({ mutationFn: deleteApiKey, onSuccess: reload, onError: (e) => toast("error", errText(e)) });
  return (
    <section>
      <h2>API keys</h2>
      <p className="muted">Send a key as the <code>x-api-key</code> header. A new key is displayed once; only its hash is stored.</p>
      <form
        className="inline-form"
        onSubmit={(e) => {
          e.preventDefault();
          add.mutate();
        }}
      >
        <input placeholder="Key name" value={name} onChange={(e) => setName(e.target.value)} />
        <button className="btn primary" disabled={add.isPending}>
          Create key
        </button>
      </form>
      {fresh && (
        <div className="fresh-key">
          <strong>Copy this key now. It will not be shown again.</strong>
          <code>{fresh}</code>
          <button
            className="btn sm"
            onClick={() => navigator.clipboard?.writeText(fresh).then(() => toast("success", "Copied"), () => toast("error", "Copy failed"))}
          >
            Copy
          </button>
          <button className="btn sm ghost" onClick={() => setFresh(null)}>
            Dismiss
          </button>
        </div>
      )}
      <table className="grid">
        <thead>
          <tr>
            <th>Name</th>
            <th>Key</th>
            <th>Created</th>
            <th>Last used</th>
            <th>Uses</th>
            <th />
          </tr>
        </thead>
        <tbody>
          {(q.data?.api_keys ?? []).map((k) => (
            <tr key={k.id}>
              <td>{k.name}</td>
              <td>
                <code>{k.api_key}</code>
              </td>
              <td>{k.created_at ? new Date(k.created_at).toLocaleString() : ""}</td>
              <td>{k.last_used_at ? new Date(k.last_used_at).toLocaleString() : "never"}</td>
              <td>{k.total_uses ?? 0}</td>
              <td className="right">
                <button
                  className="link-btn danger"
                  onClick={() => {
                    if (window.confirm(`Delete key ${k.name}?`)) del.mutate(k.id);
                  }}
                >
                  Delete
                </button>
              </td>
            </tr>
          ))}
        </tbody>
      </table>
      {q.error && <p className="error">{errText(q.error)}</p>}
    </section>
  );
}

function bytes(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / 1024 / 1024).toFixed(1)} MB`;
}

function Files() {
  const qc = useQueryClient();
  const toast = useUi((s) => s.toast);
  const q = useQuery({ queryKey: ["files"], queryFn: listFiles });
  const ref = useRef<HTMLInputElement>(null);
  const reload = () => qc.invalidateQueries({ queryKey: ["files"] });
  const up = useMutation({
    mutationFn: async (files: File[]) => {
      for (const f of files) await uploadFile(f);
    },
    onSuccess: () => {
      toast("success", "Uploaded");
      void reload();
    },
    onError: (e) => toast("error", errText(e)),
  });
  const del = useMutation({ mutationFn: deleteFile, onSuccess: reload, onError: (e) => toast("error", errText(e)) });
  const [picked, setPicked] = useState<Set<string>>(new Set());
  const toggle = (id: string) =>
    setPicked((s) => {
      const n = new Set(s);
      if (n.has(id)) n.delete(id);
      else n.add(id);
      return n;
    });
  const batchDelete = useMutation({
    mutationFn: () => deleteFiles([...picked]),
    onSuccess: () => {
      setPicked(new Set());
      void reload();
    },
    onError: (e) => toast("error", errText(e)),
  });
  const batchDownload = useMutation({ mutationFn: () => downloadFilesZip([...picked]), onError: (e) => toast("error", errText(e)) });
  return (
    <section>
      <h2>Files</h2>
      {picked.size > 0 && (
        <div className="row">
          <span>{picked.size} selected</span>
          <button className="btn sm" onClick={() => batchDownload.mutate()} disabled={batchDownload.isPending}>
            Download ZIP
          </button>
          <button className="btn sm danger" onClick={() => window.confirm(`Delete ${picked.size} files?`) && batchDelete.mutate()} disabled={batchDelete.isPending}>
            Delete selected
          </button>
        </div>
      )}
      <input
        ref={ref}
        type="file"
        multiple
        hidden
        onChange={(e) => {
          const f = Array.from(e.target.files ?? []);
          e.target.value = "";
          if (f.length) up.mutate(f);
        }}
      />
      <button className="btn primary" onClick={() => ref.current?.click()} disabled={up.isPending}>
        {up.isPending ? "Uploading..." : "Upload files"}
      </button>
      <table className="grid">
        <thead>
          <tr>
            <th />
            <th>Name</th>
            <th>Size</th>
            <th>Uploaded</th>
            <th />
          </tr>
        </thead>
        <tbody>
          {(q.data ?? []).map((f) => (
            <tr key={f.id}>
              <td>
                <input type="checkbox" checked={picked.has(f.id)} onChange={() => toggle(f.id)} aria-label={`Select ${f.name}`} />
              </td>
              <td>
                <a href={`/api/v2/files/${f.id}`} download={f.name}>
                  {f.name}
                </a>
              </td>
              <td>{bytes(f.size)}</td>
              <td>{f.created_at ? new Date(f.created_at).toLocaleString() : ""}</td>
              <td className="right">
                <button
                  className="link-btn danger"
                  onClick={() => {
                    if (window.confirm(`Delete ${f.name}?`)) del.mutate(f.id);
                  }}
                >
                  Delete
                </button>
              </td>
            </tr>
          ))}
        </tbody>
      </table>
      {q.data?.length === 0 && <p className="muted">No files uploaded.</p>}
      {q.error && <p className="error">{errText(q.error)}</p>}
    </section>
  );
}

export default function SettingsPage() {
  const { tab = "variables" } = useParams();
  return (
    <div className="settings">
      <nav>
        <Link to="/" className="btn ghost">
          &larr; Flows
        </Link>
        <h2>Settings</h2>
        <NavLink to="/settings/account">Account</NavLink>
        <NavLink to="/settings/variables">Variables</NavLink>
        <NavLink to="/settings/api-keys">API keys</NavLink>
        <NavLink to="/settings/files">Files</NavLink>
        <NavLink to="/settings/mcp-servers">MCP servers</NavLink>
        <NavLink to="/knowledge">Knowledge</NavLink>
        <div className="nav-foot">
          <UserMenu />
          <ThemeToggle />
        </div>
      </nav>
      <main>{tab === "account" ? <Account /> : tab === "api-keys" ? <ApiKeys /> : tab === "files" ? <Files /> : tab === "mcp-servers" ? <McpServers /> : <Variables />}</main>
    </div>
  );
}
