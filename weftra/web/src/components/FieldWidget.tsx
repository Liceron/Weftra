import { useQuery } from "@tanstack/react-query";
import { useRef, useState } from "react";
import { listVariables, uploadFlowFile } from "../lib/api";
import { coerceValue, optionLabel, syncPromptVariables, widgetKind } from "../lib/template";
import { mergeRefreshed, refreshNode } from "../lib/refresh";
import type { NodeData, TemplateField } from "../lib/types";
import { useEditor } from "../store/editorStore";
import { errText, useUi } from "../store/uiStore";
import { Modal } from "./Modal";

interface Props {
  nodeId: string;
  name: string;
  field: TemplateField;
}

/** Variable name picker for `load_from_db` / secret fields: value becomes the variable's name. */
function VariablePicker({ nodeId, name, field }: Props) {
  const patch = useEditor((s) => s.patchField);
  const vars = useQuery({ queryKey: ["variables"], queryFn: listVariables, staleTime: 15000 });
  const list = vars.data ?? [];
  return (
    <select
      className="nodrag var-pick"
      title="Use a global variable"
      value={field.load_from_db ? String(field.value ?? "") : ""}
      onChange={(e) => {
        if (e.target.value === "") patch(nodeId, name, { load_from_db: false, value: "" });
        else patch(nodeId, name, { load_from_db: true, value: e.target.value });
      }}
    >
      <option value="">literal value</option>
      {list.map((v) => (
        <option key={v.id} value={v.name}>
          {v.name}
        </option>
      ))}
    </select>
  );
}

function DictEditor({ nodeId, name, field }: Props) {
  const patch = useEditor((s) => s.patchField);
  const obj = (field.value && typeof field.value === "object" && !Array.isArray(field.value) ? field.value : {}) as Record<string, unknown>;
  const rows = Object.entries(obj);
  const set = (entries: Array<[string, unknown]>) => patch(nodeId, name, { value: Object.fromEntries(entries) });
  return (
    <div className="dict nodrag">
      {rows.map(([k, v], i) => (
        <div className="dict-row" key={i}>
          <input value={k} placeholder="key" onChange={(e) => set(rows.map((r, j) => (j === i ? [e.target.value, r[1]] : r)))} />
          <input value={String(v ?? "")} placeholder="value" onChange={(e) => set(rows.map((r, j) => (j === i ? [r[0], e.target.value] : r)))} />
          <button className="icon-btn" title="Remove" onClick={() => set(rows.filter((_, j) => j !== i))}>
            x
          </button>
        </div>
      ))}
      <button className="link-btn" onClick={() => set([...rows, [`key${rows.length + 1}`, ""]])}>
        + add
      </button>
    </div>
  );
}

function TableEditor({ nodeId, name, field }: Props) {
  const patch = useEditor((s) => s.patchField);
  const rows = (Array.isArray(field.value) ? field.value : []) as Array<Record<string, unknown>>;
  const schema = Array.isArray(field.table_schema) ? (field.table_schema as Array<Record<string, unknown>>) : [];
  const cols = schema.length ? schema.map((c) => String(c.name ?? c.display_name)) : Object.keys(rows[0] ?? {});
  const set = (r: Array<Record<string, unknown>>) => patch(nodeId, name, { value: r });
  if (!cols.length) {
    return (
      <button className="link-btn nodrag" onClick={() => set([{ column: "" }])}>
        + add row
      </button>
    );
  }
  return (
    <div className="table-ed nodrag">
      <table>
        <thead>
          <tr>
            {cols.map((c) => (
              <th key={c}>{c}</th>
            ))}
            <th />
          </tr>
        </thead>
        <tbody>
          {rows.map((r, i) => (
            <tr key={i}>
              {cols.map((c) => (
                <td key={c}>
                  <input value={String(r[c] ?? "")} onChange={(e) => set(rows.map((x, j) => (j === i ? { ...x, [c]: e.target.value } : x)))} />
                </td>
              ))}
              <td>
                <button className="icon-btn" onClick={() => set(rows.filter((_, j) => j !== i))}>
                  x
                </button>
              </td>
            </tr>
          ))}
        </tbody>
      </table>
      <button className="link-btn" onClick={() => set([...rows, Object.fromEntries(cols.map((c) => [c, ""]))])}>
        + add row
      </button>
    </div>
  );
}

function FileEditor({ nodeId, name, field }: Props) {
  const patch = useEditor((s) => s.patchField);
  const flowId = useEditor((s) => s.flowId);
  const toast = useUi((s) => s.toast);
  const ref = useRef<HTMLInputElement>(null);
  const [busy, setBusy] = useState(false);
  const types = (field.fileTypes ?? field.file_types ?? []) as string[];
  const accept = types.map((t) => (t.startsWith(".") ? t : `.${t}`)).join(",");
  return (
    <div className="file-ed nodrag">
      <span className="file-name">{field.file_path ? String(field.file_path).split("/").pop() : "no file"}</span>
      <button
        className="link-btn"
        disabled={busy}
        onClick={() => ref.current?.click()}
      >
        {busy ? "uploading..." : "choose"}
      </button>
      <input
        ref={ref}
        type="file"
        hidden
        accept={accept || undefined}
        onChange={async (e) => {
          const f = e.target.files?.[0];
          e.target.value = "";
          if (!f || !flowId) return;
          setBusy(true);
          try {
            const r = await uploadFlowFile(flowId, f);
            patch(nodeId, name, { file_path: r.file_path, value: f.name });
          } catch (err) {
            toast("error", `Upload failed: ${errText(err)}`);
          } finally {
            setBusy(false);
          }
        }}
      />
    </div>
  );
}

function CodeEditor({ nodeId, name, field }: Props) {
  const patch = useEditor((s) => s.patchField);
  const [open, setOpen] = useState(false);
  const text = String(field.value ?? "");
  return (
    <>
      <button className="link-btn nodrag" onClick={() => setOpen(true)}>
        edit code ({text.split("\n").length} lines)
      </button>
      {open && (
        <Modal title={`${field.display_name ?? name}`} onClose={() => setOpen(false)} wide>
          <textarea className="code-area" spellCheck={false} value={text} onChange={(e) => patch(nodeId, name, { value: e.target.value })} />
        </Modal>
      )}
    </>
  );
}

function PromptEditor({ nodeId, name, field }: Props) {
  const patchData = useEditor((s) => s.patchNodeData);
  const [open, setOpen] = useState(false);
  const text = String(field.value ?? "");
  const change = (v: string) =>
    patchData(
      nodeId,
      (d) => {
        const withValue = { ...d.node, template: { ...d.node.template, [name]: { ...(d.node.template[name] as TemplateField), value: v } } };
        return { ...d, node: syncPromptVariables(withValue, name, v) };
      },
      `field:${nodeId}:${name}`,
    );
  return (
    <>
      <textarea className="nodrag nowheel" rows={3} value={text} placeholder="Write a prompt, use {variable}" onChange={(e) => change(e.target.value)} />
      <button className="link-btn nodrag" onClick={() => setOpen(true)}>
        expand
      </button>
      {open && (
        <Modal title={`${field.display_name ?? name}`} onClose={() => setOpen(false)} wide>
          <textarea className="code-area" value={text} onChange={(e) => change(e.target.value)} />
        </Modal>
      )}
    </>
  );
}

const refreshTimers = new Map<string, ReturnType<typeof setTimeout>>();

/** `real_time_refresh` fields: let the component rebuild its node (`/custom_component/update`), debounced. */
function scheduleRefresh(nodeId: string, field: string, value: unknown) {
  const key = `${nodeId}:${field}`;
  clearTimeout(refreshTimers.get(key));
  refreshTimers.set(
    key,
    setTimeout(async () => {
      refreshTimers.delete(key);
      const st = useEditor.getState();
      const d = st.nodes.find((n) => n.id === nodeId)?.data as NodeData | undefined;
      if (!d?.type) return;
      const sent = d.node;
      try {
        const refreshed = await refreshNode(d.type, sent, field, value, st.flowId);
        const cur = (useEditor.getState().nodes.find((n) => n.id === nodeId)?.data as NodeData | undefined)?.node;
        if (!cur) return;
        useEditor.getState().patchNodeData(nodeId, (dd) => ({ ...dd, node: mergeRefreshed(cur, sent, refreshed, field) }), `refresh:${nodeId}`);
      } catch (e) {
        useUi.getState().toast("error", `Could not refresh the component: ${errText(e)}`);
      }
    }, 300),
  );
}

/** The inline editor of a template field, chosen only from the template. */
export function FieldWidget(props: Props) {
  const { nodeId, name, field } = props;
  const patch = useEditor((s) => s.patchField);
  const kind = widgetKind(field);
  const set = (value: unknown) => {
    patch(nodeId, name, { value });
    if (field.real_time_refresh) scheduleRefresh(nodeId, name, value);
  };
  const options = (Array.isArray(field.options) ? field.options : []) as unknown[];

  switch (kind) {
    case "text":
      return (
        <div className="row-inline">
          <input className="nodrag" value={String(field.value ?? "")} placeholder={field.placeholder} onChange={(e) => set(e.target.value)} />
          {field.load_from_db ? <VariablePicker {...props} /> : null}
        </div>
      );
    case "secret":
      return (
        <div className="row-inline">
          <input
            className="nodrag"
            type="password"
            autoComplete="off"
            disabled={!!field.load_from_db}
            value={String(field.value ?? "")}
            placeholder={field.load_from_db ? "from variable" : field.placeholder}
            onChange={(e) => set(e.target.value)}
          />
          <VariablePicker {...props} />
        </div>
      );
    case "multiline":
      return <textarea className="nodrag nowheel" rows={3} value={String(field.value ?? "")} placeholder={field.placeholder} onChange={(e) => set(e.target.value)} />;
    case "int":
    case "float":
      return (
        <input
          className="nodrag"
          type="number"
          step={kind === "int" ? 1 : (field.range_spec?.step ?? "any")}
          min={field.range_spec?.min}
          max={field.range_spec?.max}
          value={field.value === "" || field.value === null || field.value === undefined ? "" : String(field.value)}
          onChange={(e) => set(coerceValue(kind, e.target.value))}
        />
      );
    case "bool":
      return (
        <label className="switch nodrag">
          <input type="checkbox" checked={!!field.value} onChange={(e) => set(e.target.checked)} />
          <span />
        </label>
      );
    case "dropdown": {
      if (field.combobox) {
        const id = `dl-${nodeId}-${name}`;
        return (
          <>
            <input className="nodrag" list={id} value={String(field.value ?? "")} onChange={(e) => set(e.target.value)} />
            <datalist id={id}>
              {options.map((o) => (
                <option key={optionLabel(o)} value={optionLabel(o)} />
              ))}
            </datalist>
          </>
        );
      }
      return (
        <select className="nodrag" value={String(field.value ?? "")} onChange={(e) => set(e.target.value)}>
          {!options.map(optionLabel).includes(String(field.value ?? "")) && <option value={String(field.value ?? "")}>{String(field.value ?? "") || "select..."}</option>}
          {options.map((o) => (
            <option key={optionLabel(o)} value={optionLabel(o)}>
              {optionLabel(o)}
            </option>
          ))}
        </select>
      );
    }
    case "multiselect": {
      const cur = (Array.isArray(field.value) ? field.value : []) as string[];
      return (
        <div className="multi nodrag">
          {options.map((o) => {
            const l = optionLabel(o);
            return (
              <label key={l}>
                <input type="checkbox" checked={cur.includes(l)} onChange={(e) => set(e.target.checked ? [...cur, l] : cur.filter((x) => x !== l))} /> {l}
              </label>
            );
          })}
        </div>
      );
    }
    case "list": {
      const cur = (Array.isArray(field.value) ? field.value : field.value ? [field.value] : []) as string[];
      return (
        <textarea className="nodrag nowheel" rows={2} placeholder="one item per line" value={cur.join("\n")} onChange={(e) => set(e.target.value === "" ? [] : e.target.value.split("\n"))} />
      );
    }
    case "dict":
      return <DictEditor {...props} />;
    case "nested":
      return <JsonArea {...props} />;
    case "table":
      return <TableEditor {...props} />;
    case "file":
      return <FileEditor {...props} />;
    case "slider": {
      const r = field.range_spec ?? { min: 0, max: 1, step: 0.01 };
      const v = typeof field.value === "number" ? field.value : Number(field.value ?? r.min);
      return (
        <div className="slider nodrag">
          <input type="range" min={r.min} max={r.max} step={r.step} value={v} onChange={(e) => set(parseFloat(e.target.value))} />
          <span>{v}</span>
        </div>
      );
    }
    case "code":
      return <CodeEditor {...props} />;
    case "prompt":
      return <PromptEditor {...props} />;
    case "tab":
      return (
        <div className="tabs-mini nodrag">
          {options.map((o) => {
            const l = optionLabel(o);
            return (
              <button key={l} className={String(field.value) === l ? "on" : ""} onClick={() => set(l)}>
                {l}
              </button>
            );
          })}
        </div>
      );
    case "tools": {
      const rows = (Array.isArray(field.value) ? field.value : []) as Array<Record<string, unknown>>;
      if (!rows.length) return <span className="muted">no actions</span>;
      return (
        <div className="tools-list nodrag">
          {rows.map((r, i) => (
            <label key={i} title={String(r.description ?? "")}>
              <input
                type="checkbox"
                checked={r.status !== false}
                onChange={(e) => set(rows.map((x, j) => (j === i ? { ...x, status: e.target.checked } : x)))}
              />{" "}
              {String(r.name ?? r.display_name ?? `tool ${i + 1}`)}
            </label>
          ))}
        </div>
      );
    }
    default:
      return null;
  }
}

function JsonArea({ nodeId, name, field }: Props) {
  const patch = useEditor((s) => s.patchField);
  const [text, setText] = useState(() => JSON.stringify(field.value ?? {}, null, 1));
  const [bad, setBad] = useState(false);
  return (
    <textarea
      className={`nodrag nowheel code-mini ${bad ? "bad" : ""}`}
      rows={3}
      value={text}
      onChange={(e) => {
        setText(e.target.value);
        try {
          patch(nodeId, name, { value: JSON.parse(e.target.value) });
          setBad(false);
        } catch {
          setBad(true);
        }
      }}
    />
  );
}
