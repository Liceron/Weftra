import { useState } from "react";
import type { NodeBuild } from "../lib/buildEvents";
import { formatDuration } from "../lib/nodeView";

function pretty(v: unknown): string {
  if (typeof v === "string") return v;
  try {
    return JSON.stringify(v, null, 2);
  } catch {
    return String(v);
  }
}

/** Readable text of an output message, when it has one (a Message's `text`, a plain string). */
export function outputText(message: unknown): string | null {
  if (typeof message === "string") return message;
  if (message && typeof message === "object") {
    const t = (message as { text?: unknown }).text;
    if (typeof t === "string") return t;
  }
  return null;
}

/** A component's outputs from its last build: text when there is one, JSON otherwise, plus its logs. */
export function OutputView({ build }: { build: NodeBuild | undefined }) {
  const [mode, setMode] = useState<"text" | "json">("text");
  const outs = Object.entries(build?.data?.outputs ?? {});
  const logs = build?.data?.logs ?? {};
  const dur = formatDuration(build);
  if (!build?.data) return <p className="muted pad">Not built yet.</p>;
  return (
    <div className="outview">
      <div className="ov-bar">
        <div className="seg">
          <button className={mode === "text" ? "on" : ""} onClick={() => setMode("text")}>
            Text
          </button>
          <button className={mode === "json" ? "on" : ""} onClick={() => setMode("json")}>
            JSON
          </button>
        </div>
        {dur && <span className="mono muted">built in {dur}</span>}
      </div>
      {build.error && <pre className="error">{build.error}</pre>}
      {outs.length === 0 && <p className="muted">This component has no outputs.</p>}
      {outs.map(([name, o]) => {
        const text = outputText(o.message);
        return (
          <div key={name} className="ov-out">
            <div className="ov-head">
              <strong>{name}</strong> <span className="mono muted">{o.type}</span>
            </div>
            {mode === "text" && text !== null ? <div className="ov-text">{text || <em className="muted">empty</em>}</div> : <pre>{pretty(o.message)}</pre>}
          </div>
        );
      })}
      {Object.keys(logs).length > 0 && Object.values(logs).some((l) => Array.isArray(l) && l.length > 0) && (
        <details>
          <summary className="muted">Logs</summary>
          <pre>{pretty(logs)}</pre>
        </details>
      )}
    </div>
  );
}
