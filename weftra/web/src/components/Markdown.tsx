import type { ReactNode } from "react";

function inline(text: string, keyBase: string): ReactNode[] {
  const parts = text.split(/(`[^`\n]+`|\*\*[^*\n]+\*\*)/g);
  return parts.map((p, i) => {
    if (p.startsWith("`") && p.endsWith("`") && p.length > 2) return <code key={`${keyBase}${i}`}>{p.slice(1, -1)}</code>;
    if (p.startsWith("**") && p.endsWith("**") && p.length > 4) return <strong key={`${keyBase}${i}`}>{p.slice(2, -2)}</strong>;
    return p;
  });
}

/** Tiny, safe renderer: fenced code, paragraphs, inline code and bold. No HTML is ever injected. */
export function Markdown({ text }: { text: string }) {
  const blocks = text.split(/```/);
  return (
    <div className="md">
      {blocks.map((b, i) => {
        if (i % 2 === 1) {
          const nl = b.indexOf("\n");
          const body = nl >= 0 && /^[\w+-]*$/.test(b.slice(0, nl).trim()) ? b.slice(nl + 1) : b;
          return <pre key={i}>{body.replace(/\n$/, "")}</pre>;
        }
        return b
          .split(/\n{2,}/)
          .filter((p) => p.trim() !== "")
          .map((p, j) => (
            <p key={`${i}-${j}`}>
              {p.split("\n").map((line, k) => (
                <span key={k}>
                  {k > 0 && <br />}
                  {inline(line, `${i}-${j}-${k}-`)}
                </span>
              ))}
            </p>
          ));
      })}
    </div>
  );
}
