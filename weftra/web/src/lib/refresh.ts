/** Real-time refresh of a node (`POST /api/v1/custom_component/update`) and merging the answer back. */

import { request } from "./api";
import type { FrontendNode, TemplateField } from "./types";

/** Ask the server to run the component's build-config refresh after `field` changed to `value`. */
export function refreshNode(type: string, node: FrontendNode, field: string, value: unknown, flowId?: string | null): Promise<FrontendNode> {
  return request<FrontendNode>("/api/v1/custom_component/update", {
    method: "POST",
    json: { code: "", type, frontend_node: node, field, field_value: value, template: node.template, flow_id: flowId ?? undefined },
  });
}

/**
 * Merge a refreshed node into the current one: the server's template entries and outputs win (new options,
 * shown / hidden fields, dynamic outputs), except values the user changed while the request was in flight
 * (any field other than `field` whose value differs from what was sent).
 */
export function mergeRefreshed(current: FrontendNode, sent: FrontendNode, refreshed: FrontendNode, field: string): FrontendNode {
  const template: Record<string, TemplateField> = { ...(refreshed.template as Record<string, TemplateField>) };
  for (const [k, cur] of Object.entries(current.template ?? {}) as [string, TemplateField][]) {
    if (k === field || !template[k] || !cur || typeof cur !== "object") continue;
    const before = (sent.template?.[k] as TemplateField | undefined)?.value;
    if (JSON.stringify(cur.value) !== JSON.stringify(before)) template[k] = { ...template[k], value: cur.value };
  }
  return { ...current, ...refreshed, template };
}
