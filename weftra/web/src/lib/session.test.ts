import { describe, expect, it, vi } from "vitest";
import { singleFlight, withRefresh, type FetchFn } from "./session";

const res = (status: number) => new Response(status === 204 ? null : "{}", { status });

describe("singleFlight", () => {
  it("shares one in-flight refresh between concurrent callers", async () => {
    let calls = 0;
    let release!: (v: boolean) => void;
    const refresh = singleFlight(() => {
      calls++;
      return new Promise<boolean>((r) => (release = r));
    });
    const all = Promise.all([refresh(), refresh(), refresh()]);
    release(true);
    expect(await all).toEqual([true, true, true]);
    expect(calls).toBe(1);
    // the next refresh after completion is a new attempt
    const again = refresh();
    release(false);
    expect(await again).toBe(false);
    expect(calls).toBe(2);
  });

  it("turns a throwing refresh into false", async () => {
    const refresh = singleFlight(() => Promise.reject(new Error("network")));
    expect(await refresh()).toBe(false);
  });
});

describe("withRefresh", () => {
  it("refreshes once on 401 and retries the request", async () => {
    const seen: string[] = [];
    let first = true;
    const fetchFn: FetchFn = async (url) => {
      seen.push(url);
      if (first) {
        first = false;
        return res(401);
      }
      return res(200);
    };
    const refresh = vi.fn(async () => true);
    const expired = vi.fn();
    const r = await withRefresh(fetchFn, refresh, expired)("/api/v1/flows/");
    expect(r.status).toBe(200);
    expect(seen).toEqual(["/api/v1/flows/", "/api/v1/flows/"]);
    expect(refresh).toHaveBeenCalledTimes(1);
    expect(expired).not.toHaveBeenCalled();
  });

  it("retries at most once and reports an expired session when the refresh fails", async () => {
    const fetchFn = vi.fn(async () => res(401));
    const expired = vi.fn();
    const r = await withRefresh(fetchFn, async () => false, expired)("/api/v1/flows/");
    expect(r.status).toBe(401);
    expect(fetchFn).toHaveBeenCalledTimes(1);
    expect(expired).toHaveBeenCalledTimes(1);
    // a retry that is 401 again is returned as is (no loop)
    const again = vi.fn(async () => res(401));
    const r2 = await withRefresh(again, async () => true, expired)("/api/v1/flows/");
    expect(r2.status).toBe(401);
    expect(again).toHaveBeenCalledTimes(2);
  });

  it("never refreshes for the auth endpoints themselves or for other statuses", async () => {
    const refresh = vi.fn(async () => true);
    const f401 = vi.fn(async () => res(401));
    await withRefresh(f401, refresh, () => {})("/api/v1/login");
    await withRefresh(f401, refresh, () => {})("/api/v1/refresh");
    await withRefresh(vi.fn(async () => res(403)), refresh, () => {})("/api/v1/flows/");
    expect(refresh).not.toHaveBeenCalled();
  });

  it("concurrent 401s trigger a single refresh", async () => {
    let refreshed = false;
    const fetchFn: FetchFn = async () => (refreshed ? res(200) : res(401));
    let calls = 0;
    const refresh = singleFlight(async () => {
      calls++;
      await new Promise((r) => setTimeout(r, 5));
      refreshed = true;
      return true;
    });
    const f = withRefresh(fetchFn, refresh, () => {});
    const out = await Promise.all([f("/a"), f("/b"), f("/c")]);
    expect(out.map((r) => r.status)).toEqual([200, 200, 200]);
    expect(calls).toBe(1);
  });
});
