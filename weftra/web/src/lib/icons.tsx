import { memo } from "react";
import { ICONS, type IconDef } from "./icons.gen";

/** Lookup key shared with scripts/gen-icons.mjs: lower case, alphanumerics only. */
export const normKey = (n: string) => n.toLowerCase().replace(/[^a-z0-9]/g, "");

export function iconDef(name: string | undefined | null): IconDef | undefined {
  return name ? ICONS[normKey(name)] : undefined;
}

/** A UI glyph (Lucide) by name; renders nothing for an unknown name. */
export const Icon = memo(function Icon({ name, size = 16, className = "" }: { name: string; size?: number; className?: string }) {
  const d = iconDef(name);
  if (!d) return null;
  if ("g" in d)
    return (
      <svg className={`ic ${className}`} width={size} height={size} viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth={2} strokeLinecap="round" strokeLinejoin="round" aria-hidden="true" dangerouslySetInnerHTML={{ __html: d.g }} />
    );
  return (
    <svg className={`ic ${className}`} width={size} height={size} viewBox="0 0 24 24" fill="currentColor" aria-hidden="true">
      <path d={d.b} />
    </svg>
  );
});

export type Tint = "indigo" | "violet" | "teal" | "amber" | "blue" | "emerald" | "cyan" | "rose" | "sky" | "slate" | "orange";

/** Core categories: label order is the palette order; icon and tint are used for category headers and fallbacks. */
export const CATEGORY_STYLE: Record<string, { icon: string; tint: Tint }> = {
  input_output: { icon: "message-square-text", tint: "indigo" },
  models_and_agents: { icon: "bot", tint: "violet" },
  processing: { icon: "workflow", tint: "teal" },
  flow_controls: { icon: "git-branch", tint: "amber" },
  data_source: { icon: "database", tint: "blue" },
  files_and_knowledge: { icon: "library", tint: "emerald" },
  files_ingestion: { icon: "upload", tint: "emerald" },
  embeddings: { icon: "binary", tint: "cyan" },
  llm_operations: { icon: "sparkles", tint: "rose" },
  tools: { icon: "wrench", tint: "sky" },
  utilities: { icon: "settings-2", tint: "slate" },
  langchain_utilities: { icon: "link", tint: "slate" },
  triggers: { icon: "zap", tint: "orange" },
};

export function categoryStyle(cat: string | undefined): { icon: string; tint: Tint } {
  return (cat && CATEGORY_STYLE[cat]) || { icon: "package", tint: "slate" };
}

/**
 * Icon tile for a component: its own icon (glyph tinted by category, or a brand mark in brand colour), else the category
 * icon, else a generic box. `icon` is the node's own `icon` field, so imported flows keep icons the catalog lacks.
 */
export const ComponentIcon = memo(function ComponentIcon({ icon, category, size = "md" }: { icon?: string | null; category?: string; size?: "xs" | "sm" | "md" }) {
  const st = categoryStyle(category);
  const own = iconDef(icon);
  const px = size === "md" ? 17 : size === "sm" ? 14 : 12;
  if (own && "b" in own)
    return (
      <span className={`tile ${size} brand`} style={{ ["--b" as string]: own.c }}>
        <Icon name={icon as string} size={px} />
      </span>
    );
  return (
    <span className={`tile ${size} t-${st.tint}`}>
      <Icon name={own ? (icon as string) : iconDef(st.icon) ? st.icon : "box"} size={px} />
    </span>
  );
});

/** Category of a component type in the catalog, for nodes that do not carry one. */
export function findCategory(catalog: Record<string, Record<string, unknown>> | undefined, type: string): string | undefined {
  if (!catalog) return undefined;
  for (const [cat, comps] of Object.entries(catalog)) if (type in comps) return cat;
  return undefined;
}
