/** Data-type colours are CSS variables (DESIGN.md), so they follow the light / dark theme. */
const KNOWN: Record<string, string> = {
  Message: "var(--ty-Message)",
  Text: "var(--ty-Message)",
  Data: "var(--ty-Data)",
  JSON: "var(--ty-Data)",
  DataFrame: "var(--ty-DataFrame)",
  Table: "var(--ty-DataFrame)",
  LanguageModel: "var(--ty-LanguageModel)",
  Tool: "var(--ty-Tool)",
  Embeddings: "var(--ty-Embeddings)",
  Memory: "var(--ty-Memory)",
  Retriever: "var(--ty-Retriever)",
};

/** Stable colour per type name for handles (known names fixed, others hashed). */
export function typeColor(t: string | undefined): string {
  if (!t) return "var(--ty-other)";
  if (KNOWN[t]) return KNOWN[t];
  let h = 0;
  for (let i = 0; i < t.length; i++) h = (h * 31 + t.charCodeAt(i)) >>> 0;
  return `hsl(${h % 360} 55% 52%)`;
}
