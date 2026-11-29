import { useCallback, useEffect, useRef, useState } from "react";
import { deleteSession, listMessages, listSessions, resumeJob } from "../lib/api";
import { reduceChatEvent, type ChatMsg } from "../lib/buildEvents";
import { saveNow } from "../lib/autosave";
import { cardFromEvent, cardsFromMessage, isOpen, markAnswered, markFailed, markPending, upsertCard, type HitlCard } from "../lib/hitl";
import { streamEvents, type WireEvent } from "../lib/stream";
import { useEditor } from "../store/editorStore";
import { errText, useUi } from "../store/uiStore";
import { Icon } from "../lib/icons";
import { Markdown } from "./Markdown";

const newSessionId = () => `session-${Math.random().toString(36).slice(2, 8)}`;

/** A chat row: a message, or the human-input card of a paused run. */
type Row = ChatMsg & { card?: string };

/** Chat panel: runs the flow through `POST /api/v2/workflows` (stream mode), renders human-input cards
 * (`human_input_required`) and resumes the paused job with the chosen action. */
export function Playground() {
  const flowId = useEditor((s) => s.flowId) as string;
  const toast = useUi((s) => s.toast);
  const [sessions, setSessions] = useState<string[]>([]);
  const [session, setSession] = useState<string>(flowId);
  const [msgs, setMsgs] = useState<Row[]>([]);
  const [cards, setCards] = useState<HitlCard[]>([]);
  const [text, setText] = useState("");
  const [busy, setBusy] = useState(false);
  const abortRef = useRef<AbortController | null>(null);
  const endRef = useRef<HTMLDivElement>(null);
  const lastId = useRef<Record<string, number>>({});

  const refreshSessions = useCallback(async () => {
    try {
      const l = await listSessions(flowId);
      setSessions((cur) => Array.from(new Set([...l, ...cur.filter((c) => c === session)])));
    } catch (e) {
      toast("error", `Could not load sessions: ${errText(e)}`);
    }
  }, [flowId, session, toast]);

  useEffect(() => {
    void refreshSessions();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [flowId]);

  useEffect(() => {
    let live = true;
    setMsgs([]);
    setCards([]);
    listMessages(flowId, session)
      .then((rows) => {
        if (!live) return;
        let found: HitlCard[] = [];
        const list: Row[] = [];
        for (const m of rows) {
          const cs = cardsFromMessage(m);
          if (cs.length) {
            for (const c of cs) {
              found = upsertCard(found, c);
              list.push({ id: m.id, sender: "Machine", sender_name: "Human input", text: "", state: "complete", card: c.request_id });
            }
          } else {
            list.push({ id: m.id, sender: m.sender, sender_name: m.sender_name, text: m.text, state: "complete", error: !!m.error });
          }
        }
        setCards(found);
        setMsgs(list);
      })
      .catch(() => undefined);
    return () => {
      live = false;
    };
  }, [flowId, session]);

  useEffect(() => {
    endRef.current?.scrollIntoView({ block: "end" });
  }, [msgs, cards]);

  /** Fold one v2 stream event into the chat. */
  const onEvent = useCallback((jobRef: { current: string | null }) => (e: WireEvent) => {
    if (jobRef.current && typeof e.id === "number") lastId.current[jobRef.current] = e.id;
    if (e.event === "error") {
      const t = e.data?.text ?? e.data?.error ?? e.data?.message ?? JSON.stringify(e.data);
      setMsgs((m) => [...m, { id: `err-${Date.now()}-${m.length}`, sender: "Machine", sender_name: "Error", text: String(t), state: "complete", error: true }]);
      return;
    }
    const card = cardFromEvent(e, jobRef.current);
    if (card) {
      setCards((c) => upsertCard(c, card));
      setMsgs((m) => (m.some((x) => x.card === card.request_id) ? m : [...m, { id: `card-${card.request_id}`, sender: "Machine", sender_name: "Human input", text: "", state: "complete", card: card.request_id }]));
      return;
    }
    setMsgs((m) => reduceChatEvent(m, e) as Row[]);
  }, []);

  const finish = () => {
    abortRef.current = null;
    setBusy(false);
    setMsgs((m) => m.map((x) => (x.state === "partial" ? { ...x, state: "complete" } : x)));
    void refreshSessions();
  };

  const send = async () => {
    const value = text.trim();
    if (!value || busy) return;
    setText("");
    setBusy(true);
    setMsgs((m) => [...m, { id: `local-${Date.now()}`, sender: "User", sender_name: "You", text: value, state: "complete", local: true }]);
    const ac = new AbortController();
    abortRef.current = ac;
    const job = { current: null as string | null };
    try {
      await saveNow();
      await streamEvents(
        "/api/v2/workflows",
        {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ flow_id: flowId, input_value: value, session_id: session, mode: "stream" }),
          signal: ac.signal,
        },
        onEvent(job),
        (res) => {
          job.current = res.headers.get("x-job-id");
        },
      );
    } catch (e) {
      if ((e as Error).name !== "AbortError") toast("error", `Run failed: ${errText(e)}`);
    } finally {
      finish();
    }
  };

  /** Answer a card: resume the job, then follow its event log after the pause. */
  const decide = async (card: HitlCard, action: string) => {
    if (!card.job_id || busy) return;
    setCards((c) => markPending(c, card.request_id, action));
    try {
      await resumeJob(card.job_id, card.request_id, action);
      setCards((c) => markAnswered(c, card.request_id));
    } catch (e) {
      setCards((c) => markFailed(c, card.request_id));
      toast("error", `Could not resume: ${errText(e)}`);
      return;
    }
    setBusy(true);
    const ac = new AbortController();
    abortRef.current = ac;
    const job = { current: card.job_id as string | null };
    const after = lastId.current[card.job_id] ?? 0;
    try {
      await streamEvents(`/api/v2/workflows/${card.job_id}/events?last_event_id=${after}`, { signal: ac.signal }, onEvent(job));
    } catch (e) {
      if ((e as Error).name !== "AbortError") toast("error", `Could not follow the run: ${errText(e)}`);
    } finally {
      finish();
    }
  };

  const addSession = () => {
    const id = newSessionId();
    setSessions((s) => [...s, id]);
    setSession(id);
  };

  const dropSession = async () => {
    if (!window.confirm(`Delete session "${session}" and its messages?`)) return;
    try {
      await deleteSession(session);
    } catch (e) {
      toast("error", errText(e));
    }
    setSessions((s) => s.filter((x) => x !== session));
    setSession(flowId);
  };

  const all = Array.from(new Set([flowId, ...sessions, session]));
  return (
    <div className="playground">
      <div className="pg-bar">
        <Icon name="history" size={15} className="muted" />
        <select value={session} onChange={(e) => setSession(e.target.value)} disabled={busy} aria-label="Session">
          {all.map((s) => (
            <option key={s} value={s}>
              {s === flowId ? "Default session" : s}
            </option>
          ))}
        </select>
        <button className="btn ghost icon sm" onClick={addSession} disabled={busy} title="New session" aria-label="New session">
          <Icon name="plus" />
        </button>
        <button className="btn ghost icon sm" onClick={dropSession} disabled={busy || msgs.length === 0} title="Delete this session" aria-label="Delete this session">
          <Icon name="trash-2" />
        </button>
      </div>
      <div className="pg-msgs" data-testid="chat">
        {msgs.length === 0 && (
          <div className="pg-empty">
            <span className="tile md t-indigo">
              <Icon name="messages-square" size={17} />
            </span>
            <strong>Chat with this flow</strong>
            <span className="muted">Messages go to the flow's Chat Input; replies stream back here. The flow needs a Chat Input component.</span>
          </div>
        )}
        {msgs.map((m) => {
          const card = m.card ? cards.find((c) => c.request_id === m.card) : undefined;
          if (card) return <HumanInputCard key={m.id} card={card} disabled={busy} onDecide={(a) => void decide(card, a)} />;
          const user = m.sender === "User";
          return (
            <div key={m.id} className={`msg ${user ? "user" : "bot av"} ${m.error ? "err" : ""}`} data-testid={user ? "msg-user" : "msg-bot"}>
              {!user && (
                <span className={`tile sm ${m.error ? "t-rose" : "t-violet"}`}>
                  <Icon name={m.error ? "triangle-alert" : "bot"} size={14} />
                </span>
              )}
              <div className="msg-body">
                {!user && <div className="who">{m.sender_name || m.sender}</div>}
                <Markdown text={m.text || (m.state === "partial" ? "" : "")} />
                {m.state === "partial" && <span className="caret" />}
              </div>
            </div>
          );
        })}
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
          placeholder="Message the flow"
          aria-label="Message"
          data-testid="chat-input"
          onChange={(e) => setText(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter" && !e.shiftKey) {
              e.preventDefault();
              void send();
            }
          }}
        />
        <div className="pg-actions">
          <span className="kbd">↵ send · ⇧↵ newline</span>
          {busy ? (
            <button type="button" className="btn sm" onClick={() => abortRef.current?.abort()}>
              <Icon name="square" size={13} />
              Stop
            </button>
          ) : (
            <button className="btn primary icon sm" disabled={!text.trim()} aria-label="Send" data-testid="chat-send">
              <Icon name="arrow-up" size={15} />
            </button>
          )}
        </div>
      </form>
    </div>
  );
}

/** A paused run waiting for a decision (buttons per option), or its recorded answer. */
function HumanInputCard({ card, disabled, onDecide }: { card: HitlCard; disabled: boolean; onDecide: (action: string) => void }) {
  const open = isOpen(card);
  const chosen = card.options.find((o) => o.action_id === card.submitted_action);
  return (
    <div className="msg bot hitl-card" role="group" aria-label="Human input required">
      <div className="who">{card.kind === "tool_approval" ? "Tool approval" : "Human input required"}</div>
      {card.prompt && <Markdown text={card.prompt} />}
      <div className="hitl-actions">
        {open || card.pending
          ? card.options.map((o) => (
              <button key={o.action_id} className="btn sm" disabled={disabled || !!card.pending} onClick={() => onDecide(o.action_id)}>
                {card.pending && card.submitted_action === o.action_id ? "Sending..." : o.label}
              </button>
            ))
          : null}
        {!open && !card.pending && card.submitted_action && <span className="muted">Answered: {chosen?.label ?? card.submitted_action}</span>}
        {card.superseded && !card.submitted_action && <span className="muted">The run was stopped before an answer.</span>}
      </div>
    </div>
  );
}
