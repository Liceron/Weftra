import { create } from "zustand";

export type ThemePref = "light" | "dark" | "system";
export type Theme = "light" | "dark";

const KEY = "weftra-theme";

function systemTheme(): Theme {
  return typeof window !== "undefined" && window.matchMedia?.("(prefers-color-scheme: dark)").matches ? "dark" : "light";
}

function readPref(): ThemePref {
  try {
    const v = localStorage.getItem(KEY);
    return v === "light" || v === "dark" || v === "system" ? v : "system";
  } catch {
    return "system";
  }
}

export function resolveTheme(pref: ThemePref): Theme {
  return pref === "system" ? systemTheme() : pref;
}

function apply(theme: Theme) {
  if (typeof document !== "undefined") {
    document.documentElement.dataset.theme = theme;
    document.documentElement.style.colorScheme = theme;
  }
}

interface ThemeState {
  pref: ThemePref;
  theme: Theme;
  setPref(p: ThemePref): void;
  /** light -> dark -> system -> light */
  cycle(): void;
}

export const useTheme = create<ThemeState>((set, get) => {
  const pref = readPref();
  const theme = resolveTheme(pref);
  apply(theme);
  if (typeof window !== "undefined" && window.matchMedia) {
    window.matchMedia("(prefers-color-scheme: dark)").addEventListener?.("change", () => {
      if (get().pref === "system") {
        const t = systemTheme();
        apply(t);
        set({ theme: t });
      }
    });
  }
  return {
    pref,
    theme,
    setPref(p) {
      try {
        localStorage.setItem(KEY, p);
      } catch {
        /* private mode: keep it for this tab only */
      }
      const t = resolveTheme(p);
      apply(t);
      set({ pref: p, theme: t });
    },
    cycle() {
      const order: ThemePref[] = ["light", "dark", "system"];
      get().setPref(order[(order.indexOf(get().pref) + 1) % order.length]);
    },
  };
});
