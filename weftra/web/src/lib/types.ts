/** Wire types shared by the whole app (Langflow-compatible flow JSON). */

export interface TemplateField {
  name?: string;
  display_name?: string;
  type: string;
  value?: unknown;
  info?: string;
  required?: boolean;
  show?: boolean;
  advanced?: boolean;
  dynamic?: boolean;
  placeholder?: string;
  input_types?: string[] | null;
  _input_type?: string;
  list?: boolean;
  is_list?: boolean;
  multiline?: boolean;
  password?: boolean;
  load_from_db?: boolean;
  options?: unknown[];
  combobox?: boolean;
  toggle?: boolean;
  range_spec?: { min: number; max: number; step: number; step_type?: string };
  fileTypes?: string[];
  file_types?: string[];
  file_path?: string;
  table_schema?: unknown;
  tool_mode?: boolean;
  refresh_button?: boolean;
  real_time_refresh?: boolean;
  list_add_label?: string;
  [k: string]: unknown;
}

export interface OutputSpec {
  name: string;
  display_name?: string;
  method?: string;
  types: string[];
  selected?: string | null;
  group_outputs?: boolean;
  allows_loop?: boolean;
  loop_types?: string[] | null;
  tool_mode?: boolean;
  hidden?: boolean | null;
  [k: string]: unknown;
}

export interface FrontendNode {
  template: Record<string, TemplateField | string | unknown>;
  outputs?: OutputSpec[];
  base_classes?: string[];
  display_name?: string;
  description?: string;
  documentation?: string;
  icon?: string;
  field_order?: string[];
  beta?: boolean;
  legacy?: boolean;
  frozen?: boolean;
  tool_mode?: boolean;
  minimized?: boolean;
  [k: string]: unknown;
}

export interface NodeData {
  id: string;
  type: string;
  node: FrontendNode;
  selected_output?: string;
  showNode?: boolean;
  buildStatus?: string;
  [k: string]: unknown;
}

export interface SourceHandle {
  dataType: string;
  id: string;
  name: string;
  output_types: string[];
}

export interface TargetHandle {
  fieldName: string;
  id: string;
  inputTypes: string[] | null;
  type: string;
  [k: string]: unknown;
}

/** A loop target handle is built from an output (`name`, `output_types`). */
export interface LoopTargetHandle {
  dataType: string;
  id: string;
  name: string;
  output_types: string[];
}

export type AnyTargetHandle = TargetHandle | LoopTargetHandle;

export interface EdgeData {
  sourceHandle: SourceHandle;
  targetHandle: AnyTargetHandle;
}

export interface FlowViewport {
  x: number;
  y: number;
  zoom: number;
}

export interface FlowGraph {
  nodes: Array<Record<string, unknown>>;
  edges: Array<Record<string, unknown>>;
  viewport?: FlowViewport;
}

export interface FlowRecord {
  id: string;
  name: string;
  description?: string | null;
  data?: FlowGraph | null;
  is_component?: boolean;
  updated_at?: string;
  endpoint_name?: string | null;
  tags?: string[];
  folder_id?: string | null;
  version_token?: string;
  [k: string]: unknown;
}

export interface Folder {
  id: string;
  name: string;
  description?: string | null;
  is_personal?: boolean;
}

/** `/api/v1/all`: `{category: {componentName: FrontendNode}}`. */
export type Catalog = Record<string, Record<string, FrontendNode>>;

export interface ChatMessage {
  id: string;
  flow_id?: string | null;
  session_id: string;
  sender: string;
  sender_name: string;
  text: string;
  error?: boolean;
  properties?: Record<string, unknown>;
  timestamp?: string;
  category?: string | null;
  content_blocks?: unknown[];
}
