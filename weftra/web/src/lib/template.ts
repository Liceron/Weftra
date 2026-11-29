import type { FrontendNode, NodeData, OutputSpec, SourceHandle, TargetHandle, TemplateField } from "./types";

/** Field types that have an inline widget; anything else is handle-only. */
export const SUPPORTED_TYPES = new Set([
  "str", "bool", "float", "int", "code", "prompt", "mustache", "file", "dict", "NestedDict", "table", "link",
  "slider", "tab", "sortableList", "actionPicker", "duration", "connect", "auth", "query", "mcp", "tools", "model",
]);

export type WidgetKind =
  | "text" | "multiline" | "secret" | "int" | "float" | "bool" | "dropdown" | "multiselect" | "dict" | "nested"
  | "table" | "file" | "slider" | "code" | "prompt" | "tab" | "list" | "json" | "tools" | "none";

const SKIP_KEYS = new Set(["_type", "code"]);

export function isField(v: unknown): v is TemplateField {
  return v !== null && typeof v === "object" && !Array.isArray(v) && typeof (v as TemplateField).type === "string";
}

export function isToolMode(node: FrontendNode): boolean {
  return node.tool_mode === true;
}

/** True when any field can be switched to tool mode (the node can be exposed as a tool). */
export function hasToolModeField(node: FrontendNode): boolean {
  return Object.values(node.template).some((f) => isField(f) && f.tool_mode === true);
}

/** Widget the field is edited with, decided purely from the template. */
export function widgetKind(f: TemplateField): WidgetKind {
  const hasOptions = Array.isArray(f.options) && f.options.length > 0;
  switch (f.type) {
    case "str":
      if (f.list || f.is_list) return hasOptions ? "multiselect" : "list";
      if (hasOptions || f.combobox) return "dropdown";
      if (f.password) return "secret";
      if (f.multiline) return "multiline";
      return "text";
    case "int":
      return "int";
    case "float":
      return "float";
    case "bool":
      return "bool";
    case "dict":
      return "dict";
    case "NestedDict":
      return "nested";
    case "table":
      return "table";
    case "file":
      return "file";
    case "slider":
      return "slider";
    case "code":
      return "code";
    case "prompt":
    case "mustache":
      return "prompt";
    case "tab":
      return "tab";
    case "tools":
      return "tools";
    case "model":
      return hasOptions ? "dropdown" : "none";
    case "link":
    case "query":
      return "text";
    default:
      return "none";
  }
}

/** Langflow handle-presence rule (`computeDisplayHandle`). */
export function fieldHasHandle(f: TemplateField, toolMode: boolean): boolean {
  if (f.type === "connection_ref") return false;
  if (toolMode && f.tool_mode) return false;
  if (f.refresh_button) return false;
  if (f.type === "model") return true;
  const hasInputTypes = Array.isArray(f.input_types) && f.input_types.length > 0;
  return !SUPPORTED_TYPES.has(f.type) || hasInputTypes;
}

export interface FieldEntry {
  name: string;
  field: TemplateField;
}

/** Ordered, shown fields split into main and advanced. Hidden / tool-mode fields are removed. */
export function visibleFields(node: FrontendNode): { main: FieldEntry[]; advanced: FieldEntry[] } {
  const tool = isToolMode(node);
  const keys = [
    ...(node.field_order ?? []),
    ...Object.keys(node.template).filter((k) => !(node.field_order ?? []).includes(k)),
  ];
  const seen = new Set<string>();
  const main: FieldEntry[] = [];
  const advanced: FieldEntry[] = [];
  for (const name of keys) {
    if (seen.has(name) || SKIP_KEYS.has(name)) continue;
    seen.add(name);
    const f = node.template[name];
    if (!isField(f) || f.show === false) continue;
    if (tool && f.tool_mode && !fieldHasHandle(f, false)) continue; // tool-mode fields come from the tool call
    (f.advanced ? advanced : main).push({ name, field: f });
  }
  return { main, advanced };
}

export function fieldsOf(node: FrontendNode): FieldEntry[] {
  const v = visibleFields(node);
  return [...v.main, ...v.advanced];
}

/** The target handle object a field would expose, or null when the field does not take a connection. */
export function handleTargetFor(nodeId: string, node: FrontendNode, fieldName: string, toolMode: boolean): TargetHandle | null {
  const f = node.template[fieldName];
  if (!isField(f) || SKIP_KEYS.has(fieldName)) return null;
  if (!fieldHasHandle(f, toolMode)) return null;
  const it = Array.isArray(f.input_types) && f.input_types.length > 0 ? f.input_types : null;
  return { fieldName, id: nodeId, inputTypes: it, type: f.type };
}

/** Types currently exposed by an output (`selected` when chosen, else all). */
export function outputTypes(o: OutputSpec): string[] {
  return o.selected ? [o.selected] : o.types ?? [];
}

export function sourceHandleFor(data: Pick<NodeData, "id" | "type">, o: OutputSpec): SourceHandle {
  return { dataType: data.type, id: data.id, name: o.name, output_types: outputTypes(o) };
}

export function isListField(f: TemplateField | undefined): boolean {
  return !!f && (f.list === true || f.is_list === true);
}

/** Outputs shown on the node: grouped outputs all at once, otherwise every output (hidden ones excluded). */
export function visibleOutputs(node: FrontendNode): OutputSpec[] {
  return (node.outputs ?? []).filter((o) => !o.hidden);
}

/** `<type>-<5 random chars>`, the Langflow node id shape. */
export function makeNodeId(type: string, rand: () => number = Math.random): string {
  const alphabet = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
  let suffix = "";
  for (let i = 0; i < 5; i++) suffix += alphabet[Math.floor(rand() * alphabet.length)];
  return `${type}-${suffix}`;
}

/** Clone a catalog template into a fresh node. */
export function newNodeFromTemplate(type: string, template: FrontendNode, position: { x: number; y: number }, rand: () => number = Math.random) {
  const id = makeNodeId(type, rand);
  const node = JSON.parse(JSON.stringify(template)) as FrontendNode;
  return {
    id,
    type: "genericNode",
    position,
    data: { type, id, node, showNode: !node.minimized } as NodeData,
  };
}

/** Coerce a raw input string to the value type of the field. */
export function coerceValue(kind: WidgetKind, raw: string): unknown {
  if (kind === "int") {
    if (raw.trim() === "") return "";
    const n = parseInt(raw, 10);
    return Number.isNaN(n) ? "" : n;
  }
  if (kind === "float" || kind === "slider") {
    if (raw.trim() === "") return "";
    const n = parseFloat(raw);
    return Number.isNaN(n) ? "" : n;
  }
  return raw;
}

/** Variable names of a prompt template: `{name}` (not `{{literal}}`), in first-seen order. */
export function extractPromptVars(text: string): string[] {
  const out: string[] = [];
  const re = /(?<!\{)\{([A-Za-z_][A-Za-z0-9_]*)\}(?!\})/g;
  for (let m = re.exec(text); m; m = re.exec(text)) if (!out.includes(m[1])) out.push(m[1]);
  return out;
}

/** Label of a dropdown option (string, or object with `name` / `label`). */
export function optionLabel(o: unknown): string {
  if (o !== null && typeof o === "object") {
    const r = o as Record<string, unknown>;
    return String(r.name ?? r.label ?? r.value ?? JSON.stringify(o));
  }
  return String(o);
}

/**
 * Sync the dynamic variable fields of a prompt node with the prompt text: new `{vars}` get a
 * message-accepting text field, dynamic fields whose variable vanished are removed.
 */
export function syncPromptVariables(node: FrontendNode, promptField: string, text: string): FrontendNode {
  const vars = extractPromptVars(text);
  const template: Record<string, unknown> = { ...node.template };
  const order = [...(node.field_order ?? [])];
  for (const [k, f] of Object.entries(template)) {
    if (isField(f) && f.dynamic === true && f._prompt_var === true && !vars.includes(k)) {
      delete template[k];
      const i = order.indexOf(k);
      if (i >= 0) order.splice(i, 1);
    }
  }
  for (const v of vars) {
    if (template[v] !== undefined) continue;
    template[v] = {
      name: v, display_name: v, type: "str", value: "", input_types: ["Message"], required: false, show: true,
      advanced: false, multiline: true, list: false, dynamic: true, _prompt_var: true, placeholder: "", info: "",
    };
    order.push(v);
  }
  const custom = { ...((node.custom_fields as Record<string, unknown>) ?? {}), template: vars };
  void promptField;
  return { ...node, template, field_order: order, custom_fields: custom };
}
