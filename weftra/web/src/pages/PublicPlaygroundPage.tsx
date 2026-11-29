import { useQuery } from "@tanstack/react-query";
import { useCallback, useEffect, useRef, useState } from "react";
import { useParams } from "react-router-dom";
import { Markdown } from "../components/Markdown";
import { ApiError, deleteSharedSession, getPublicFlow, listSharedMessages, listSharedSessions, publicBuildEventsUrl, startPublicBuild } from "../lib/api";
import { newPublicSession, reducePublicEvent, rowsFromStored, settleRows, startErrorText, type PublicRow } from "../lib/publicPlayground";
import { streamEvents } from "../lib/stream";
import { errText } from "../store/uiStore";

/**
 * `/playground/:flowId`: the shareable playground of a PUBLIC flow. Works without a login: each message
 * starts an anonymous build of the stored flow (`/build_public_tmp`), whose events stream into the chat.
 * The server's `client_id` cookie keeps this browser's chats apart from everyone else's.
 */
export default function PublicPlaygroundPage() {
  const { flowId = "" } = useParams();
  const flow = useQuery({ queryKey: ["public-flow", flowId], queryFn: () => getPublicFlow(flowId), retry: false, enabled: !!flowId });

  useEffect(() => {
    document.title = flow.data?.name ? `${flow.data.name} - playground` : "Playground";
  }, [flow.data?.name]);

  if (flow.isLoading) return <div className="boot">Loading...</div>;
  if (flow.error || !flow.data) {
    const gone = flow.error instanceof ApiError && flow.error.status === 404;
    return (
      <div className="center-msg">
        <p className={gone ? "muted" : "error"}>{gone ? "This flow does not exist or is not shared." : `Could not load the flow: ${errText(flow.error)}`}</p>
      </div>
    );
  }
  const canRun = flow.data.public_access?.can_execute !== false;
  return (
    <div className="public-pg">
      <header className="public-pg-head">
        <div>
          <h1>{flow.data.name}</h1>
          {flow.data.description && <p className="muted">{flow.data.description}</p>}
        </div>
        <span className="muted small">Shared playground</span>
      </header>
      <PublicChat flowId={flow.data.id} canRun={canRun} />
    </div>
  );
}

function PublicChat({ flowId, canRun }: { flowId: string; canRun: boolean }) {
  const [sessions, setSessions] = useState<string[]>([]);
  const [session, setSession] = useState<string>(flowId);
  const [rows, setRows] = useState<PublicRow[]>([]);
  const [text, setText] = useState("");
  const [busy, setBusy] = useState(false);
  const abortRef = useRef<AbortController | null>(null);
  const endRef = useRef<HTMLDivElement>(null);
  const addError = (t: string) => setRows((r) => [...r, { id: `err-${Date.now()}-${r.length}`, sender: "Machine", sender_name: "Error", text: t, state: "complete", error: true, notice: true }]);

  const refreshSessions = useCallback(async () => {
    try {
      const list = await listSharedSessions(flowId);
      setSessions((cur) => Array.from(new Set([...list, ...cur])));
    } catch {
      /* the list is a convenience; the chat still works */
    }
  }, [flowId]);

  useEffect(() => {
    void refreshSessions();
  }, [refreshSessions]);

  useEffect(() => {
    let live = true;
    setRows([]);
    listSharedMessages(flowId, session)
      .then((m) => live && setRows(rowsFromStored(m)))
      .catch(() => undefined);
    return () => {
      live = false;
    };
  }, [flowId, session]);

  useEffect(() => {
    endRef.current?.scrollIntoView({ block: "end" });
  }, [rows]);

  useEffect(() => () => abortRef.current?.abort(), []);

  const send = async () => {
    const value = text.trim();
    if (!value || busy || !canRun) return;
    setText("");
    setBusy(true);
    setRows((r) => [...r, { id: `local-${Date.now()}`, sender: "User", sender_name: "You", text: value, state: "complete", local: true }]);
    const ac = new AbortController();
    abortRef.current = ac;
    try {
      const { job_id } = await startPublicBuild(flowId, value, session);
      await streamEvents(publicBuildEventsUrl(job_id), { signal: ac.signal }, (e) => setRows((r) => reducePublicEvent(r, e)));
    } catch (e) {
      if ((e as Error).name !== "AbortError") addError(startErrorText(e));
    } finally {
      abortRef.current = null;
      setBusy(false);
      setRows(settleRows);
      void refreshSessions();
    }
  };

  const newChat = () => {
    const id = newPublicSession();
    setSessions((s) => [...s, id]);
    setSession(id);
  };

  const clearChat = async () => {
    if (!window.confirm("Delete this chat and its messages?")) return;
    try {
      await deleteSharedSession(flowId, session);
    } catch (e) {
      if (!(e instanceof ApiError && e.status === 404)) {
        addError(`Could not delete the chat: ${errText(e)}`);
        return;
      }
    }
    setSessions((s) => s.filter((x) => x !== session));
    if (session === flowId) setRows([]);
    else setSession(flowId);
  };

  const all = Array.from(new Set([flowId, ...sessions, session]));
  return (
    <div className="playground public-chat">
      <div className="pg-bar">
        <select value={session} onChange={(e) => setSession(e.target.value)} disabled={busy} aria-label="Chat">
          {all.map((s) => (
            <option key={s} value={s}>
              {s === flowId ? "Default chat" : s}
            </option>
          ))}
        </select>
        <button className="btn sm" onClick={newChat} disabled={busy}>
          New chat
        </button>
        <button className="btn sm ghost" onClick={() => void clearChat()} disabled={busy || rows.length === 0}>
          Clear
        </button>
      </div>
      <div className="pg-msgs" aria-live="polite">
        {rows.length === 0 && <p className="muted pad">{canRun ? "Send a message to start." : "Running this flow is not allowed from its shared link."}</p>}
        {rows.map((m) => (
          <div key={m.id} className={`msg ${m.sender === "User" ? "user" : "bot"} ${m.error ? "err" : ""} ${m.notice ? "notice" : ""}`}>
            <div className="who">{m.sender_name || m.sender}</div>
            <Markdown text={m.text || (m.state === "partial" ? "..." : "")} />
          </div>
        ))}
        <div ref={endRef} />
      </div>
      <form
        className="pg-input"
        onSubmit={(e) => {
          e.preventDefault();
          void send();
        }}
      >
        <textarea
          value={text}
          disabled={!canRun}
          placeholder="Type a message (Enter to send, Shift+Enter for a new line)"
          aria-label="Message"
          onChange={(e) => setText(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter" && !e.shiftKey) {
              e.preventDefault();
              void send();
            }
          }}
        />
        {busy ? (
          <button type="button" className="btn" onClick={() => abortRef.current?.abort()} title="Stop showing this reply. The run itself finishes on the server.">
            Stop following
          </button>
        ) : (
          <button className="btn primary" disabled={!text.trim() || !canRun}>
            Send
          </button>
        )}
      </form>
    </div>
  );
}
