import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useMemo, useRef, useState } from "react";
import { Link, NavLink, useNavigate } from "react-router-dom";
import { BrandMark } from "../components/BrandMark";
import { ThemeToggle } from "../components/ThemeToggle";
import UserMenu from "../components/UserMenu";
import { createFlow, createFolder, deleteFlow, deleteFolder, downloadFlows, getCatalog, listFlows, listFolders, listStarters, patchFlow, recentTraces, renameFolder, saveJson, uploadFlows } from "../lib/api";
import { flowIcons, flowStats, formatMs, timeAgo } from "../lib/home";
import { ComponentIcon, findCategory, Icon } from "../lib/icons";
import type { FlowRecord } from "../lib/types";
import { errText, useUi } from "../store/uiStore";

/** Left navigation shared by the home, knowledge and settings pages. */
export function HomeNav({ children }: { children?: React.ReactNode }) {
  return (
    <aside className="projects">
      <Link to="/" className="brand-mark home-brand">
        <BrandMark size={22} />
        Weftra
      </Link>
      <nav className="home-nav">
        <NavLink to="/" end className={({ isActive }) => `nav-item ${isActive ? "on" : ""}`}>
          <Icon name="layout-grid" /> Flows
        </NavLink>
        <NavLink to="/knowledge" className={({ isActive }) => `nav-item ${isActive ? "on" : ""}`}>
          <Icon name="library" /> Knowledge
        </NavLink>
        <NavLink to="/settings/mcp-servers" className={({ isActive }) => `nav-item ${isActive ? "on" : ""}`}>
          <Icon name="plug" /> MCP servers
        </NavLink>
        <NavLink to="/settings/variables" className={({ isActive }) => `nav-item ${isActive ? "on" : ""}`}>
          <Icon name="key-round" /> Variables & API keys
        </NavLink>
      </nav>
      {children}
      <div className="nav-foot">
        <UserMenu />
        <span className="spacer" />
        <ThemeToggle />
      </div>
    </aside>
  );
}

const TEMPLATE_PREVIEW = 8;

export default function FlowsPage() {
  const qc = useQueryClient();
  const nav = useNavigate();
  const toast = useUi((s) => s.toast);
  const [folder, setFolder] = useState<string | null>(null);
  const [search, setSearch] = useState("");
  const [allTemplates, setAllTemplates] = useState(false);
  const fileRef = useRef<HTMLInputElement>(null);

  const folders = useQuery({ queryKey: ["folders"], queryFn: listFolders });
  const flows = useQuery({ queryKey: ["flows", folder], queryFn: () => listFlows(folder) });
  const starters = useQuery({ queryKey: ["starters"], queryFn: listStarters, staleTime: Infinity });
  const traces = useQuery({ queryKey: ["recent-traces"], queryFn: () => recentTraces(200) });
  const catalog = useQuery({ queryKey: ["catalog"], queryFn: getCatalog, staleTime: Infinity });
  const stats = useMemo(() => flowStats(traces.data?.traces ?? []), [traces.data]);
  const fail = (e: unknown) => toast("error", errText(e));
  const refresh = () => qc.invalidateQueries({ queryKey: ["flows"] });

  const create = useMutation({
    mutationFn: (from?: { name: string; description?: string | null; data?: FlowRecord["data"] }) =>
      createFlow({
        name: from?.name ?? "Untitled flow",
        ...(from?.description ? { description: from.description } : {}),
        data: from?.data ?? { nodes: [], edges: [], viewport: { x: 0, y: 0, zoom: 1 } },
        ...(folder ? { folder_id: folder } : {}),
      }),
    onSuccess: (f) => nav(`/flow/${f.id}`),
    onError: fail,
  });
  const rename = useMutation({
    mutationFn: ({ id, name }: { id: string; name: string }) => patchFlow(id, { name }),
    onSuccess: refresh,
    onError: fail,
  });
  const remove = useMutation({ mutationFn: (id: string) => deleteFlow(id), onSuccess: refresh, onError: fail });
  const importFiles = useMutation({
    mutationFn: async (files: File[]) => {
      const out: FlowRecord[] = [];
      for (const f of files) out.push(...(await uploadFlows(f, folder)));
      return out;
    },
    onSuccess: (r) => {
      toast("success", `Imported ${r.length} flow${r.length === 1 ? "" : "s"}`);
      void refresh();
    },
    onError: fail,
  });

  const exportFlow = async (f: FlowRecord) => {
    try {
      saveJson(`${f.name}.json`, await downloadFlows([f.id]));
    } catch (e) {
      fail(e);
    }
  };

  const visible = (flows.data ?? []).filter((f) => !f.is_component && f.name.toLowerCase().includes(search.toLowerCase()));
  const tpl = starters.data ?? [];
  const shownTpl = allTemplates ? tpl : tpl.slice(0, TEMPLATE_PREVIEW);
  const title = folder ? (folders.data ?? []).find((f) => f.id === folder)?.name : "All flows";

  return (
    <div className="home">
      <HomeNav>
        <div className="proj-head">
          <span>Projects</span>
          <button
            className="icon-btn"
            title="New project"
            aria-label="New project"
            onClick={async () => {
              const name = window.prompt("Project name");
              if (!name?.trim()) return;
              try {
                await createFolder(name.trim());
                void qc.invalidateQueries({ queryKey: ["folders"] });
              } catch (e) {
                fail(e);
              }
            }}
          >
            <Icon name="plus" size={14} />
          </button>
        </div>
        <ul>
          <li className={folder === null ? "on" : ""} onClick={() => setFolder(null)}>
            <span className="li-name">
              <Icon name="layers" size={15} /> All flows
            </span>
          </li>
          {(folders.data ?? []).map((p) => (
            <li key={p.id} className={folder === p.id ? "on" : ""} onClick={() => setFolder(p.id)}>
              <span className="li-name">
                <Icon name="folder" size={15} /> {p.name}
              </span>
              {!p.is_personal && (
                <span className="row-actions">
                  <button
                    className="icon-btn"
                    title="Rename project"
                    aria-label="Rename project"
                    onClick={async (e) => {
                      e.stopPropagation();
                      const name = window.prompt("Rename project", p.name);
                      if (!name?.trim() || name === p.name) return;
                      try {
                        await renameFolder(p.id, name.trim());
                        void qc.invalidateQueries({ queryKey: ["folders"] });
                      } catch (er) {
                        fail(er);
                      }
                    }}
                  >
                    <Icon name="pencil" size={13} />
                  </button>
                  <button
                    className="icon-btn"
                    title="Delete project"
                    aria-label="Delete project"
                    onClick={async (e) => {
                      e.stopPropagation();
                      if (!window.confirm(`Delete project "${p.name}" and its flows?`)) return;
                      try {
                        await deleteFolder(p.id);
                        if (folder === p.id) setFolder(null);
                        void qc.invalidateQueries({ queryKey: ["folders"] });
                        void refresh();
                      } catch (er) {
                        fail(er);
                      }
                    }}
                  >
                    <Icon name="trash-2" size={13} />
                  </button>
                </span>
              )}
            </li>
          ))}
        </ul>
      </HomeNav>
      <main className="flows">
        <div className="flows-bar">
          <h1>Start something new</h1>
          <span className="spacer" />
          <input
            ref={fileRef}
            type="file"
            accept=".json,application/json,.zip,application/zip"
            multiple
            hidden
            data-testid="import-file"
            onChange={(e) => {
              const files = Array.from(e.target.files ?? []);
              e.target.value = "";
              if (files.length) importFiles.mutate(files);
            }}
          />
          <button className="btn" onClick={() => fileRef.current?.click()} disabled={importFiles.isPending} data-testid="import-flow">
            <Icon name="upload" />
            Import Langflow JSON
          </button>
          <button className="btn primary" onClick={() => create.mutate(undefined)} disabled={create.isPending} data-testid="new-flow">
            <Icon name="plus" />
            Blank flow
          </button>
        </div>
        {tpl.length > 0 ? (
          <>
            <div className="tgrid" data-testid="templates">
              {shownTpl.map((t) => (
                <button key={t.name} className="tcard" onClick={() => create.mutate({ name: t.name, description: t.description, data: t.data })} disabled={create.isPending} data-testid="template">
                  <span className="tstack">
                    {flowIcons(t.data).map((ic, i) => (
                      <ComponentIcon key={i} icon={ic.icon} category={findCategory(catalog.data, ic.type)} size="sm" />
                    ))}
                  </span>
                  <strong>{t.name}</strong>
                  <span className="tdesc">{t.description}</span>
                </button>
              ))}
            </div>
            {tpl.length > TEMPLATE_PREVIEW && (
              <button className="btn ghost sm more" onClick={() => setAllTemplates(!allTemplates)}>
                {allTemplates ? "Show fewer templates" : `Show all ${tpl.length} templates`}
                <Icon name={allTemplates ? "chevron-up" : "chevron-down"} size={14} />
              </button>
            )}
          </>
        ) : (
          !starters.isLoading && (
            <div className="tempty">
              <Icon name="layout-template" />
              <span>
                No templates on this server. Start it with <code>--starters-dir weftra/fixtures/starters</code> to offer the 27 Langflow starters, or import a Langflow JSON export.
              </span>
            </div>
          )
        )}

        <div className="flows-bar sub">
          <h2>{title}</h2>
          <div className="search-inline">
            <Icon name="search" size={15} />
            <input placeholder="Search flows" value={search} onChange={(e) => setSearch(e.target.value)} aria-label="Search flows" />
          </div>
        </div>
        {flows.isLoading && <p className="muted pad">Loading...</p>}
        {flows.error && <p className="error pad">{errText(flows.error)}</p>}
        {!flows.isLoading && visible.length === 0 && !flows.error && <p className="muted pad">No flows yet. Start from a template, a blank flow or a Langflow JSON export.</p>}
        {visible.length > 0 && (
          <div className="ftable" data-testid="flow-list">
            <div className="frow head">
              <span />
              <span>Name</span>
              <span title="Runs of this flow among the latest 200 traced runs">Recent runs</span>
              <span title="Median run time over those runs (server traces)">p50</span>
              <span>Last run</span>
              <span>Edited</span>
              <span />
            </div>
            {visible.map((f) => {
              const st = stats.get(f.id);
              return (
                <div key={f.id} className="frow">
                  <span className="tile sm t-indigo">
                    <Icon name="workflow" size={14} />
                  </span>
                  <Link to={`/flow/${f.id}`} className="fname" data-testid="flow-link">
                    <strong>{f.name}</strong>
                    {f.description && <small>{f.description}</small>}
                  </Link>
                  <span className="mono">{st?.runs ?? "–"}</span>
                  <span className="mono">{st ? formatMs(st.p50Ms) : "–"}</span>
                  <span className="mono">
                    {st?.lastRun ? (
                      <>
                        <i className={`sdot ${st.lastOk ? "ok" : "err"}`} />
                        {timeAgo(st.lastRun)}
                      </>
                    ) : (
                      "never"
                    )}
                  </span>
                  <span className="mono muted">{timeAgo(f.updated_at)}</span>
                  <span className="factions">
                    <button
                      className="icon-btn"
                      title="Rename"
                      aria-label="Rename flow"
                      onClick={() => {
                        const name = window.prompt("Rename flow", f.name);
                        if (name?.trim() && name !== f.name) rename.mutate({ id: f.id, name: name.trim() });
                      }}
                    >
                      <Icon name="pencil" size={14} />
                    </button>
                    <button className="icon-btn" title="Export as Langflow JSON" aria-label="Export flow" onClick={() => void exportFlow(f)}>
                      <Icon name="download" size={14} />
                    </button>
                    <button
                      className="icon-btn danger"
                      title="Delete"
                      aria-label="Delete flow"
                      onClick={() => {
                        if (window.confirm(`Delete flow "${f.name}"?`)) remove.mutate(f.id);
                      }}
                    >
                      <Icon name="trash-2" size={14} />
                    </button>
                  </span>
                </div>
              );
            })}
          </div>
        )}
      </main>
    </div>
  );
}
