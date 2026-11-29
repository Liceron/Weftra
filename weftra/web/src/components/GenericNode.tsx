import { Handle, NodeToolbar, Position, useUpdateNodeInternals, type NodeProps } from "@xyflow/react";
import { useQuery } from "@tanstack/react-query";
import { memo, useEffect, useState } from "react";
import { getCatalog } from "../lib/api";
import { typeColor } from "../lib/colors";
import { decodeSource, encodeHandle } from "../lib/handles";
import { ComponentIcon, findCategory, Icon } from "../lib/icons";
import { clusterLabel, fieldOnBottom, formatDuration, isAgentLike, isClusterField, portShape, toolPointsUp } from "../lib/nodeView";
import { categoryLabel } from "../lib/palette";
import { runBuild } from "../lib/runBuild";
import { fieldHasHandle, handleTargetFor, hasToolModeField, isToolMode, sourceHandleFor, visibleFields, visibleOutputs } from "../lib/template";
import type { NodeData, TemplateField } from "../lib/types";
import { useEditor } from "../store/editorStore";
import { useUi } from "../store/uiStore";
import { FieldWidget } from "./FieldWidget";
import { OutputView } from "./OutputView";

const hc = (c: string) => ({ ["--hc" as string]: c });

/** "Source name · output" for a connected field, derived from the edge at render time. */
function useConnectedLabel(nodeId: string, field: string): string | null {
  return useEditor((s) => {
    const e = s.edges.find((x) => x.target === nodeId && (x.data?.targetHandle as { fieldName?: string } | undefined)?.fieldName === field);
    if (!e) return null;
    const src = s.nodes.find((n) => n.id === e.source);
    const name = (src?.data as NodeData | undefined)?.node?.display_name ?? e.source;
    const out = typeof e.sourceHandle === "string" ? decodeSource(e.sourceHandle)?.name : undefined;
    return out ? `${name} · ${out}` : name;
  });
}

function FieldRow({ nodeId, name, field, toolMode, connected, inCluster }: { nodeId: string; name: string; field: TemplateField; toolMode: boolean; connected: boolean; inCluster: boolean }) {
  const node = useEditor((s) => (s.nodes.find((n) => n.id === nodeId)?.data as NodeData | undefined)?.node);
  const from = useConnectedLabel(nodeId, name);
  const target = node ? handleTargetFor(nodeId, node, name, toolMode) : null;
  const hasHandle = !!target && fieldHasHandle(field, toolMode) && !inCluster;
  const label = field.display_name ?? name;
  const handleOnly = field.type === "other";
  if (inCluster && (connected || handleOnly)) return null; // shown in the bottom port bar instead
  const types = target?.inputTypes ?? (target ? [target.type] : []);
  return (
    <div className={`field ${connected ? "connected" : ""}`}>
      {hasHandle && target && (
        <Handle type="target" position={Position.Left} id={encodeHandle(target)} className={`handle shape-${portShape(types)}`} style={hc(typeColor(types[0] ?? undefined))} title={types.join(", ")} />
      )}
      <label title={field.info}>
        {label}
        {field.required && <b className="req">*</b>}
      </label>
      {connected ? (
        <span className="conn">
          <Icon name="corner-down-right" size={13} />
          {from ?? "connected"}
        </span>
      ) : handleOnly ? (
        <span className="muted mono small">{(field.input_types ?? []).join(", ")}</span>
      ) : (
        <FieldWidget nodeId={nodeId} name={name} field={field} />
      )}
    </div>
  );
}

const STATUS: Record<string, { cls: string; label: string }> = {
  TO_BUILD: { cls: "idle", label: "queued" },
  BUILDING: { cls: "run", label: "running" },
  BUILT: { cls: "ok", label: "built" },
  ERROR: { cls: "err", label: "error" },
  INACTIVE: { cls: "idle", label: "skipped" },
};

function GenericNodeImpl({ id, data, selected }: NodeProps) {
  const d = data as unknown as NodeData;
  const node = d.node;
  const [showAdvanced, setShowAdvanced] = useState(false);
  const [expanded, setExpanded] = useState(false);
  const status = useEditor((s) => s.build.nodes[id]);
  const running = useEditor((s) => s.build.running);
  const connectedKey = useEditor((s) =>
    s.edges
      .filter((e) => e.target === id)
      .map((e) => (e.data?.targetHandle as { fieldName?: string } | undefined)?.fieldName ?? "")
      .join("|"),
  );
  const patchNode = useEditor((s) => s.patchNodeData);
  const setSelectedOutput = useEditor((s) => s.setSelectedOutput);
  const setToolMode = useEditor((s) => s.setToolMode);
  const inspect = useUi((s) => s.setInspect);
  const inspecting = useUi((s) => s.inspectNode === id);
  const catalog = useQuery({ queryKey: ["catalog"], queryFn: getCatalog, staleTime: Infinity });
  const update = useUpdateNodeInternals();
  const collapsed = d.showNode === false;
  const tool = isToolMode(node);
  const pill = tool && !expanded; // a component used as a tool renders compact until expanded
  const agent = isAgentLike(node);
  const connected = new Set(connectedKey.split("|"));
  const { main, advanced } = visibleFields(node);
  const clusterNames = agent ? [...main, ...advanced].filter(({ field }) => isClusterField(node, field)).map(({ name }) => name) : [];
  // which agent ports sit on the bottom edge, and whether this tool points up; derived from positions at render time
  const bottomKey = useEditor((s) => {
    if (!clusterNames.length) return "";
    const me = s.nodes.find((n) => n.id === id);
    if (!me) return "";
    return clusterNames.filter((f) => fieldOnBottom(me, f, s.nodes, s.edges)).join("|");
  });
  const up = useEditor((s) => tool && toolPointsUp(id, s.nodes, s.edges));
  const bottom = new Set(bottomKey.split("|").filter(Boolean));
  const outputs = visibleOutputs(node);
  const grouped = outputs.some((o) => o.group_outputs);
  const category = findCategory(catalog.data, d.type);
  const layoutKey = `${collapsed}|${showAdvanced}|${tool}|${pill}|${bottomKey}|${up}|${main.length}|${advanced.length}|${outputs.length}|${connectedKey}`;
  useEffect(() => {
    update(id);
  }, [id, layoutKey, update]);

  const catalogTemplate = category ? catalog.data?.[category]?.[d.type] : undefined;
  const shown = showAdvanced ? [...main, ...advanced] : main;
  const cluster = [...main, ...advanced].filter(({ name }) => bottom.has(name));
  const st = status ? STATUS[status.status] : undefined;
  const dur = status?.status === "BUILT" ? formatDuration(status) : null;
  const title = node.display_name ?? d.type;
  const chip = st && (
    <button
      className={`chip ${st.cls} nodrag`}
      title={status?.error ?? (dur ? `Built in ${dur}. Click to see the output.` : st.label)}
      onClick={() => inspect(inspecting ? null : id)}
      data-testid="node-status"
      data-status={status?.status}
    >
      {st.cls === "run" ? <span className="spin" /> : st.cls === "ok" ? <Icon name="check" size={11} /> : st.cls === "err" ? <Icon name="triangle-alert" size={11} /> : null}
      {dur ?? st.label}
    </button>
  );

  const popover = (
    <NodeToolbar isVisible={inspecting && !!status?.data} position={Position.Right} offset={14} align="start" className="ntool nodrag nowheel" data-testid="output-popover">
      <div className="pop-head">
        <ComponentIcon icon={node.icon} category={category} size="xs" />
        <strong>{title}</strong>
        <span className="muted">output</span>
        <span className="spacer" />
        <button className="icon-btn" onClick={() => inspect(null)} aria-label="Close output">
          <Icon name="x" size={14} />
        </button>
      </div>
      <OutputView build={status} />
    </NodeToolbar>
  );

  if (pill) {
    const o = outputs[0];
    const sh = o ? sourceHandleFor(d, o) : null;
    return (
      <div className={`gnode pill ${selected ? "selected" : ""} st-${status?.status ?? "none"}`} data-testid="node" data-type={d.type}>
        {popover}
        {sh && <Handle type="source" position={up ? Position.Top : Position.Right} id={encodeHandle(sh)} className={`handle shape-${portShape(sh.output_types)}`} style={hc(typeColor(sh.output_types[0]))} />}
        <ComponentIcon icon={node.icon} category={category} size="sm" />
        <div className="gtitle">
          <strong title={node.description}>{title}</strong>
          <small>tool</small>
        </div>
        {chip}
        <button className="icon-btn nodrag" title="Show settings" aria-label="Show settings" onClick={() => setExpanded(true)}>
          <Icon name="chevron-down" size={14} />
        </button>
      </div>
    );
  }

  return (
    <div className={`gnode ${selected ? "selected" : ""} st-${status?.status ?? "none"} ${agent ? "agent" : ""}`} data-testid="node" data-type={d.type}>
      {popover}
      <header>
        <ComponentIcon icon={node.icon} category={category} />
        <div className="gtitle">
          <strong title={title}>{title}</strong>
          <small title={node.description}>{category ? categoryLabel(category) : node.description}</small>
        </div>
        {chip}
        {node.beta && <span className="badge">beta</span>}
        {node.legacy && <span className="badge warn">legacy</span>}
        <div className="gactions nodrag">
          <button className="icon-btn" title="Run the flow up to this component" aria-label="Run to here" disabled={running} onClick={() => void runBuild({ stopId: id })} data-testid="node-run">
            <Icon name="play" size={13} />
          </button>
          {(hasToolModeField(node) || tool) && (
            <button className={`icon-btn ${tool ? "on" : ""}`} title={tool ? "Used as a tool (click to use as a component)" : "Use as a tool"} onClick={() => setToolMode(id, !tool, catalogTemplate)}>
              <Icon name="wrench" size={13} />
            </button>
          )}
          {advanced.length > 0 && (
            <button className={`icon-btn ${showAdvanced ? "on" : ""}`} title="Advanced fields" onClick={() => setShowAdvanced((v) => !v)}>
              <Icon name="sliders-horizontal" size={13} />
            </button>
          )}
          <button
            className="icon-btn"
            title={tool ? "Show as a compact tool" : collapsed ? "Expand" : "Collapse"}
            onClick={() => (tool ? setExpanded(false) : patchNode(id, (x) => ({ ...x, showNode: collapsed })))}
          >
            <Icon name={tool || !collapsed ? "chevron-up" : "chevron-down"} size={14} />
          </button>
        </div>
      </header>
      {status?.status === "ERROR" && status.error && <div className="gerror">{status.error}</div>}
      {!collapsed && (
        <section className="gfields">
          {shown.map(({ name, field }) => (
            <FieldRow key={name} nodeId={id} name={name} field={field} toolMode={tool} connected={connected.has(name)} inCluster={bottom.has(name)} />
          ))}
        </section>
      )}
      <section className="gouts">
        {outputs.map((o) => {
          const sh = sourceHandleFor(d, o);
          const multi = !grouped && (o.types?.length ?? 0) > 1;
          const t = o.selected ?? sh.output_types[0];
          return (
            <div className="out" key={o.name} style={hc(typeColor(t))}>
              {multi ? (
                <select className="nodrag" value={o.selected ?? o.types[0]} onChange={(e) => setSelectedOutput(id, o.name, e.target.value)}>
                  {o.types.map((ty) => (
                    <option key={ty}>{ty}</option>
                  ))}
                </select>
              ) : (
                <span className="out-types">{(o.selected ? [o.selected] : o.types).join(" | ")}</span>
              )}
              <span className="out-name">{o.display_name ?? o.name}</span>
              <Handle type="source" position={tool && up ? Position.Top : Position.Right} id={encodeHandle(sh)} className={`handle shape-${portShape(sh.output_types)}`} style={hc(typeColor(sh.output_types[0]))} />
            </div>
          );
        })}
      </section>
      {cluster.length > 0 && (
        <section className="cluster">
          {cluster.map(({ name, field }) => {
            const target = handleTargetFor(id, node, name, tool);
            if (!target) return null;
            const types = target.inputTypes ?? [target.type];
            return (
              <div className={`cport ${connected.has(name) ? "on" : ""}`} key={name}>
                <span>{clusterLabel(name, field)}</span>
                {field.required && <b className="req">*</b>}
                <Handle type="target" position={Position.Bottom} id={encodeHandle(target)} className={`handle shape-${portShape(types)}`} style={hc(typeColor(types[0] ?? undefined))} title={types.join(", ")} />
              </div>
            );
          })}
        </section>
      )}
    </div>
  );
}

export const GenericNode = memo(GenericNodeImpl);

function NoteNodeImpl({ id, data, selected }: NodeProps) {
  const d = data as unknown as NodeData;
  const patch = useEditor((s) => s.patchNodeData);
  return (
    <div className={`note ${selected ? "selected" : ""}`}>
      <textarea
        className="nodrag nowheel"
        value={d.node.description ?? ""}
        placeholder="Note"
        onChange={(e) => patch(id, (x) => ({ ...x, node: { ...x.node, description: e.target.value } }), `note:${id}`)}
      />
    </div>
  );
}
export const NoteNode = memo(NoteNodeImpl);
