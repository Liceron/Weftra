import { create } from "zustand";
import * as api from "../lib/api";
import type { ServerConfigInfo, User } from "../lib/api";
import { onSessionExpired } from "../lib/session";

export type AuthStatus = "loading" | "authenticated" | "anonymous";

/** The calls the session bootstrap needs (injected in tests). */
export interface AuthApi {
  getConfig(): Promise<ServerConfigInfo>;
  autoLogin(): Promise<unknown>;
  whoami(): Promise<User>;
}

export interface InitialSession {
  config: ServerConfigInfo;
  user: User | null;
}

/**
 * App start: read `/config`; with auto-login ask `/auto_login` for a session cookie; then `/users/whoami`
 * (which the API client silently refreshes once on 401). A failure means "show the login screen".
 */
export async function resolveInitialSession(a: AuthApi): Promise<InitialSession> {
  let config: ServerConfigInfo = {};
  try {
    config = await a.getConfig();
  } catch {
    /* an unreachable /config is treated like "auth on" */
  }
  if (config.auto_login) {
    try {
      await a.autoLogin();
    } catch {
      /* fall through: an existing session may still be valid */
    }
  }
  try {
    return { config, user: await a.whoami() };
  } catch {
    return { config, user: null };
  }
}

interface AuthState {
  status: AuthStatus;
  user: User | null;
  config: ServerConfigInfo;
  bootstrap(): Promise<void>;
  login(username: string, password: string): Promise<void>;
  logout(): Promise<void>;
  setUser(u: User): void;
  expire(): void;
}

export const useAuth = create<AuthState>((set, get) => ({
  status: "loading",
  user: null,
  config: {},
  async bootstrap() {
    const s = await resolveInitialSession(api);
    set({ config: s.config, user: s.user, status: s.user ? "authenticated" : "anonymous" });
  },
  async login(username, password) {
    await api.login(username, password);
    const user = await api.whoami();
    set({ user, status: "authenticated" });
  },
  async logout() {
    try {
      await api.logout();
    } finally {
      set({ user: null, status: "anonymous" });
    }
  },
  setUser(user) {
    set({ user });
  },
  expire() {
    if (get().status !== "authenticated") return;
    // with auto-login there is no password to type: ask the server for a new session instead
    if (get().config.auto_login) void get().bootstrap();
    else set({ user: null, status: "anonymous" });
  },
}));

onSessionExpired(() => useAuth.getState().expire());
