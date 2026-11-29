import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { Link, Navigate } from "react-router-dom";
import { ThemeToggle } from "../components/ThemeToggle";
import UserMenu from "../components/UserMenu";
import { createUser, deleteUser, listUsers, updateUser, type User } from "../lib/api";
import { useAuth } from "../store/authStore";
import { errText, useUi } from "../store/uiStore";

const PAGE = 10;

function fmt(ts?: string | null): string {
  if (!ts) return "never";
  const d = new Date(ts);
  return Number.isNaN(d.getTime()) ? ts : d.toLocaleString();
}

/** Superuser page: list, search and manage user accounts. */
export default function AdminPage() {
  const me = useAuth((s) => s.user);
  const qc = useQueryClient();
  const toast = useUi((s) => s.toast);
  const [page, setPage] = useState(0);
  const [search, setSearch] = useState("");
  const [username, setUsername] = useState("");
  const [password, setPassword] = useState("");
  const [makeSuper, setMakeSuper] = useState(false);
  const q = useQuery({ queryKey: ["users", page, search], queryFn: () => listUsers(page * PAGE, PAGE, search), enabled: !!me?.is_superuser });
  const reload = () => qc.invalidateQueries({ queryKey: ["users"] });
  const fail = (e: unknown) => toast("error", errText(e));
  const add = useMutation({
    mutationFn: () => createUser({ username: username.trim(), password, is_active: true, is_superuser: makeSuper }),
    onSuccess: (u) => {
      toast("success", `Created ${u.username}`);
      setUsername("");
      setPassword("");
      setMakeSuper(false);
      void reload();
    },
    onError: fail,
  });
  const patch = useMutation({
    mutationFn: ({ id, body }: { id: string; body: Parameters<typeof updateUser>[1] }) => updateUser(id, body),
    onSuccess: reload,
    onError: fail,
  });
  const remove = useMutation({ mutationFn: deleteUser, onSuccess: reload, onError: fail });

  if (me && !me.is_superuser) return <Navigate to="/" replace />;
  const total = q.data?.total_count ?? 0;
  const pages = Math.max(1, Math.ceil(total / PAGE));
  const self = (u: User) => u.id === me?.id;

  return (
    <div className="settings">
      <nav>
        <Link to="/" className="btn ghost">
          &larr; Flows
        </Link>
        <h2>Admin</h2>
        <span className="muted">Users</span>
        <div className="nav-foot">
          <UserMenu />
          <ThemeToggle />
        </div>
      </nav>
      <main>
        <section>
          <h2>Users</h2>
          <form
            className="inline-form"
            onSubmit={(e) => {
              e.preventDefault();
              if (username.trim() && password) add.mutate();
            }}
          >
            <input placeholder="username" autoComplete="off" value={username} onChange={(e) => setUsername(e.target.value)} />
            <input placeholder="initial password" type="password" autoComplete="new-password" value={password} onChange={(e) => setPassword(e.target.value)} />
            <label className="check">
              <input type="checkbox" checked={makeSuper} onChange={(e) => setMakeSuper(e.target.checked)} /> superuser
            </label>
            <button className="btn primary" disabled={!username.trim() || !password || add.isPending}>
              Create user
            </button>
          </form>
          <input
            className="search"
            placeholder="Search users"
            value={search}
            onChange={(e) => {
              setSearch(e.target.value);
              setPage(0);
            }}
          />
          <table className="grid">
            <thead>
              <tr>
                <th>Username</th>
                <th>Active</th>
                <th>Superuser</th>
                <th>Created</th>
                <th>Last login</th>
                <th />
              </tr>
            </thead>
            <tbody>
              {(q.data?.users ?? []).map((u) => (
                <tr key={u.id}>
                  <td>
                    {u.username}
                    {self(u) && <span className="muted"> (you)</span>}
                  </td>
                  <td>
                    <input type="checkbox" aria-label={`${u.username} active`} checked={u.is_active} disabled={self(u)} onChange={(e) => patch.mutate({ id: u.id, body: { is_active: e.target.checked } })} />
                  </td>
                  <td>
                    <input
                      type="checkbox"
                      aria-label={`${u.username} superuser`}
                      checked={u.is_superuser}
                      disabled={self(u)}
                      onChange={(e) => patch.mutate({ id: u.id, body: { is_superuser: e.target.checked } })}
                    />
                  </td>
                  <td>{fmt(u.create_at)}</td>
                  <td>{fmt(u.last_login_at)}</td>
                  <td className="right">
                    <button
                      className="link-btn"
                      onClick={() => {
                        const pw = window.prompt(`New password for ${u.username} (signs them out everywhere)`);
                        if (pw) patch.mutate({ id: u.id, body: { password: pw } }, { onSuccess: () => toast("success", "Password changed") });
                      }}
                    >
                      Set password
                    </button>
                    {!self(u) && (
                      <button
                        className="link-btn danger"
                        onClick={() => {
                          if (window.confirm(`Delete ${u.username} and everything they own?`)) remove.mutate(u.id);
                        }}
                      >
                        Delete
                      </button>
                    )}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
          <div className="pager">
            <button className="btn sm" disabled={page === 0} onClick={() => setPage(page - 1)}>
              Previous
            </button>
            <span className="muted">
              Page {page + 1} of {pages} ({total} users)
            </span>
            <button className="btn sm" disabled={page + 1 >= pages} onClick={() => setPage(page + 1)}>
              Next
            </button>
          </div>
          {q.error && <p className="error">{errText(q.error)}</p>}
        </section>
      </main>
    </div>
  );
}
