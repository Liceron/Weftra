import { useState } from "react";
import { curlSnippet, jsSnippet, pythonSnippet } from "../lib/snippets";
import { useUi } from "../store/uiStore";
import { Modal } from "./Modal";

const TABS = [
  ["curl", curlSnippet],
  ["Python", pythonSnippet],
  ["JavaScript", jsSnippet],
] as const;

export function ApiDialog({ flowId, endpoint, onClose }: { flowId: string; endpoint?: string | null; onClose: () => void }) {
  const [tab, setTab] = useState(0);
  const [withKey, setWithKey] = useState(false);
  const [useEndpoint, setUseEndpoint] = useState(false);
  const toast = useUi((s) => s.toast);
  const id = useEndpoint && endpoint ? endpoint : flowId;
  const code = TABS[tab][1]({ origin: window.location.origin, flowId: id, withKey });
  return (
    <Modal title="API access" onClose={onClose} wide>
      <div className="tabs-row">
        {TABS.map(([n], i) => (
          <button key={n} className={i === tab ? "on" : ""} onClick={() => setTab(i)}>
            {n}
          </button>
        ))}
      </div>
      <label className="check">
        <input type="checkbox" checked={withKey} onChange={(e) => setWithKey(e.target.checked)} /> include x-api-key header (server started with --require-api-key)
      </label>
      {endpoint && (
        <label className="check">
          <input type="checkbox" checked={useEndpoint} onChange={(e) => setUseEndpoint(e.target.checked)} /> use endpoint name <code>{endpoint}</code>
        </label>
      )}
      <pre className="snippet">{code}</pre>
      <button
        className="btn"
        onClick={() => {
          navigator.clipboard?.writeText(code).then(
            () => toast("success", "Copied"),
            () => toast("error", "Copy failed"),
          );
        }}
      >
        Copy
      </button>
      <p className="muted">
        Add <code>?stream=true</code> to receive server-sent events. Create API keys in Settings.
      </p>
    </Modal>
  );
}
