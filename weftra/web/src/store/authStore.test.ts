import { describe, expect, it, vi } from "vitest";
import type { User } from "../lib/api";
import { resolveInitialSession, type AuthApi } from "./authStore";

const user: User = { id: "u", username: "admin", profile_image: null, is_active: true, is_superuser: true, create_at: "", updated_at: "", last_login_at: null };

function fake(over: Partial<AuthApi>): AuthApi {
  return { getConfig: vi.fn(async () => ({})), autoLogin: vi.fn(async () => ({})), whoami: vi.fn(async () => user), ...over };
}

describe("resolveInitialSession", () => {
  it("uses auto-login when the server allows it", async () => {
    const a = fake({ getConfig: vi.fn(async () => ({ auto_login: true })) });
    const s = await resolveInitialSession(a);
    expect(a.autoLogin).toHaveBeenCalledTimes(1);
    expect(s.user?.username).toBe("admin");
    expect(s.config.auto_login).toBe(true);
  });

  it("does not call auto_login when it is disabled and keeps an existing cookie session", async () => {
    const a = fake({ getConfig: vi.fn(async () => ({ auto_login: false })) });
    const s = await resolveInitialSession(a);
    expect(a.autoLogin).not.toHaveBeenCalled();
    expect(s.user).toEqual(user);
  });

  it("reports an anonymous visitor when whoami fails", async () => {
    const a = fake({ whoami: vi.fn(async () => Promise.reject(new Error("401"))) });
    expect((await resolveInitialSession(a)).user).toBeNull();
  });

  it("survives an unreachable config endpoint and a failing auto-login", async () => {
    const a = fake({ getConfig: vi.fn(async () => Promise.reject(new Error("down"))) });
    expect((await resolveInitialSession(a)).user).toEqual(user);
    const b = fake({ getConfig: vi.fn(async () => ({ auto_login: true })), autoLogin: vi.fn(async () => Promise.reject(new Error("403"))) });
    expect((await resolveInitialSession(b)).user).toEqual(user);
  });
});
