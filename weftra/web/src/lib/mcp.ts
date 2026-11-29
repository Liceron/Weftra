/** Parsing of MCP server configurations typed or pasted into the settings page. */

export type McpConfig = Record<string, unknown>;

/** Mask the server puts in place of stored credentials; sending it back keeps the stored value. */
export const SECRET_MASK = "********";

/**
 * Accepts a single server config (`{"url": ...}` or `{"command": ...}`), or a client config with several
 * (`{"mcpServers": {"name": {...}}}`). Returns `(name, config)` pairs; `name` is the fallback for a single one.
 */
export function parseMcpConfig(text: string, name: string): { entries: [string, McpConfig][]; error?: string } {
  let v: unknown;
  try {
    v = JSON.parse(text);
  } catch (e) {
    return { entries: [], error: `Invalid JSON: ${(e as Error).message}` };
  }
  if (!v || typeof v !== "object" || Array.isArray(v)) return { entries: [], error: "The configuration must be a JSON object" };
  const obj = v as Record<string, unknown>;
  const servers = obj.mcpServers;
  if (servers && typeof servers === "object" && !Array.isArray(servers)) {
    const entries = Object.entries(servers as Record<string, unknown>).filter(([, c]) => c && typeof c === "object") as [string, McpConfig][];
    return entries.length ? { entries } : { entries: [], error: "mcpServers is empty" };
  }
  if (!name.trim()) return { entries: [], error: "A server name is required" };
  if (typeof obj.url !== "string" && typeof obj.command !== "string") return { entries: [], error: "A server needs a url (SSE / Streamable HTTP) or a command (stdio)" };
  return { entries: [[name.trim(), obj]] };
}

/** True when a shown configuration still contains masked credentials. */
export const hasMaskedSecrets = (c: McpConfig) => JSON.stringify(c).includes(SECRET_MASK);
