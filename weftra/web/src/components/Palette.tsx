import { forwardRef, useMemo, useState } from "react";
import { categoryStyle, ComponentIcon, Icon } from "../lib/icons";
import { categoryLabel, filterCatalog, isCoreCategory } from "../lib/palette";
import type { Catalog, FrontendNode } from "../lib/types";

export const DRAG_MIME = "application/x-weftra-component";

/** A bundle's header shows the brand mark of its first component when it has one, else the category glyph. */
function bundleIcon(items: Array<{ node: FrontendNode }>): string | undefined {
  return items.find((i) => i.node.icon)?.node.icon ?? undefined;
}

export const Palette = forwardRef<HTMLInputElement, { catalog: Catalog | undefined; loading: boolean; error?: string; onAdd(type: string, node: FrontendNode): void }>(function Palette(
  { catalog, loading, error, onAdd },
  searchRef,
) {
  const [q, setQ] = useState("");
  // core categories start open, provider bundles start closed; a click flips one
  const [toggled, setToggled] = useState<Record<string, boolean>>({});
  const groups = useMemo(() => (catalog ? filterCatalog(catalog, q) : []), [catalog, q]);
  const searching = q.trim() !== "";
  const firstBundle = groups.findIndex(([cat]) => !isCoreCategory(cat));
  return (
    <aside className="palette" data-testid="palette">
      <div className="search-box">
        <Icon name="search" size={15} />
        <input ref={searchRef} className="search" placeholder="Search components" value={q} onChange={(e) => setQ(e.target.value)} aria-label="Search components" />
        {!searching && <span className="kbd">Ctrl K</span>}
      </div>
      <div className="palette-list">
        {loading && <p className="muted pad">Loading components...</p>}
        {error && <p className="error pad">{error}</p>}
        {!loading && !error && groups.length === 0 && <p className="muted pad">{catalog && Object.keys(catalog).length === 0 ? "The server has no components registered." : "No match."}</p>}
        {groups.map(([cat, items], gi) => {
          const core = isCoreCategory(cat);
          const open = searching || (toggled[cat] ?? core);
          const st = categoryStyle(cat);
          return (
            <div key={cat} className="cat">
              {gi === firstBundle && !searching && <div className="cat-group">Bundles</div>}
              <button className="cat-head" onClick={() => setToggled({ ...toggled, [cat]: !open })} aria-expanded={open}>
                {core ? (
                  <span className={`tile sm t-${st.tint}`}>
                    <Icon name={st.icon} size={14} />
                  </span>
                ) : (
                  <ComponentIcon icon={bundleIcon(items)} category={cat} size="sm" />
                )}
                <span className="cat-name">{categoryLabel(cat)}</span>
                <em>{items.length}</em>
                <Icon name={open ? "chevron-down" : "chevron-right"} size={14} className="chev" />
              </button>
              {open &&
                items.map(({ type, node }) => (
                  <div
                    key={type}
                    className="pitem"
                    draggable
                    title={node.description}
                    data-testid={`palette-item-${type}`}
                    onDragStart={(e) => {
                      e.dataTransfer.setData(DRAG_MIME, JSON.stringify({ type, category: cat }));
                      e.dataTransfer.effectAllowed = "move";
                    }}
                    onDoubleClick={() => onAdd(type, node)}
                  >
                    <ComponentIcon icon={node.icon} category={cat} size="xs" />
                    <span className="pname">{node.display_name ?? type}</span>
                    <button className="icon-btn" title="Add to canvas" aria-label={`Add ${node.display_name ?? type}`} onClick={() => onAdd(type, node)}>
                      <Icon name="plus" size={14} />
                    </button>
                  </div>
                ))}
            </div>
          );
        })}
      </div>
    </aside>
  );
});
