import { Icon } from "../lib/icons";
import { useTheme } from "../store/themeStore";

const NEXT_LABEL = { light: "Switch to dark theme", dark: "Use the system theme", system: "Switch to light theme" } as const;
const ICON = { light: "sun", dark: "moon", system: "monitor" } as const;

/** Cycles light, dark, system. */
export function ThemeToggle() {
  const pref = useTheme((s) => s.pref);
  const cycle = useTheme((s) => s.cycle);
  return (
    <button className="btn ghost icon" onClick={cycle} title={`${NEXT_LABEL[pref]} (now: ${pref})`} aria-label={NEXT_LABEL[pref]} data-testid="theme-toggle">
      <Icon name={ICON[pref]} />
    </button>
  );
}
