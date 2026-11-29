import { useQuery } from "@tanstack/react-query";
import { getCatalog } from "../lib/api";
import { ComponentIcon, findCategory, Icon } from "../lib/icons";
import { formatSeconds } from "../lib/nodeView";
import type { NodeData } from "../lib/types";
import { waterfall } from "../lib/waterfall";
import { useEditor } from "../store/editorStore";
import { useUi } from "../store/uiStore";
import { categoryStyle } from "../lib/icons";
import { OutputView } from "./OutputView";

const STATUS_TEXT: Record<string, string> = { TO_BUILD: "queued", BUILDING: "running", ERROR: "error", INACTIVE: "skipped" };

/** Run dock under the canvas: a server-timed waterfall of the last run, the selected component's outputs, and logs. */
export function RunDock() {
  const build = useEditor((s) => s.build);
  const nodes = useEditor((s) => s.nodes);
  const tab = useUi((s) => s.dockTab);
  const setDock = useUi((s) => s.setDock);
  const inspect = useUi((s) => s.inspectNode);
  const setInspect = useUi((s) => s.setInspect);
  const catalog = useQuery({ queryKey: ["catalog"], queryFn: getCatalog, staleTime: Infinity });
  const info = (id: string) => {
    const n = nodes.find((x) => x.id === id);
    const d = n?.data as NodeData | undefined;
    return { name: d?.node?.display_name ?? id, icon: d?.node?.icon, category: d ? findCategory(catalog.data, d.type) : undefined };
  };
  const wf = waterfall(build);
  const ids = Object.keys(build.nodes);
  const sel = inspect && build.nodes[inspect]?.data ? inspect : (ids.find((i) => build.nodes[i].data) ?? null);
  const scale = wf.span > 0 ? wf.span : 1;
  return (
    <section className="dock" data-testid="run-dock">
      <div className="dtabs">
        {(["run", "outputs", "logs"] as const).map((t) => (
          <button key={t} className={tab === t ? "on" : ""} onClick={() => setDock(true, t)}>
            {t === "run" ? "Run" : t === "outputs" ? "Outputs" : `Logs${build.errors.length ? ` (${build.errors.length})` : ""}`}
          </button>
        ))}
        <span className="sum mono">
          {build.running ? (
            <>
              <span className="spin" /> running · <b>{wf.built}</b> of {wf.total} built
            </>
          ) : build.finished ? (
            <>
              {build.errors.length ? <b className="error">failed</b> : <b className="ok-text">finished</b>}
              {build.duration !== undefined && (
                <>
                  {" "}
                  · total <b>{formatSeconds(build.duration)}</b>
                </>
              )}{" "}
              · {wf.built} of {wf.total} built
            </>
          ) : (
            "No run yet. Press Run."
          )}
        </span>
        <button className="btn ghost icon sm" onClick={() => setDock(false)} aria-label="Close run panel">
          <Icon name="x" />
        </button>
      </div>
      <div className="dbody">
        {tab === "run" && (
          <div className="wf">
            {wf.rows.length === 0 && <p className="muted pad">Run the flow to see where the time goes. Timings come from the server.</p>}
            {wf.rows.map((r) => {
              const n = info(r.id);
              const tint = categoryStyle(n.category).tint;
              return (
                <button key={r.id} className={`wrow ${sel === r.id ? "on" : ""}`} onClick={() => setInspect(r.id)} data-testid="wf-row">
                  <ComponentIcon icon={n.icon} category={n.category} size="xs" />
                  <span className="wn">{n.name}</span>
                  <span className="wtrack">
                    {r.start !== null && r.dur !== null ? (
                      <span className={`wbar t-${tint} ${r.status === "ERROR" ? "err" : ""}`} style={{ left: `${(r.start / scale) * 100}%`, width: `max(3px, ${(r.dur / scale) * 100}%)` }} />
                    ) : r.status === "BUILDING" ? (
                      <span className="wbar live" />
                    ) : null}
                  </span>
                  <span className="wv mono">{r.dur !== null ? formatSeconds(r.dur / 1000) : STATUS_TEXT[r.status]}</span>
                </button>
              );
            })}
          </div>
        )}
        {tab === "outputs" &&
          (sel ? (
            <div className="dout">
              <h4>
                <ComponentIcon icon={info(sel).icon} category={info(sel).category} size="xs" /> {info(sel).name}
              </h4>
              <OutputView build={build.nodes[sel]} />
            </div>
          ) : (
            <p className="muted pad">No outputs yet. Run the flow, then pick a component.</p>
          ))}
        {tab === "logs" && (
          <div className="dlogs">
            {build.errors.map((e, i) => (
              <pre key={`e${i}`} className="error">
                {e}
              </pre>
            ))}
            {build.log.length > 0 ? <pre>{build.log.join("\n")}</pre> : build.errors.length === 0 && <p className="muted pad">No log lines.</p>}
          </div>
        )}
      </div>
    </section>
  );
}
