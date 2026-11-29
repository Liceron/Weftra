/**
 * Session handling for every request the UI makes.
 *
 * Tokens live in HttpOnly cookies set by the server (`access_token_lf`, `refresh_token_lf`), so the UI never
 * sees or stores them. When a request answers 401, the wrapper performs one silent `POST /api/v1/refresh`
 * and retries the request once. Refreshes are single-flight: concurrent 401s share one refresh call, because
 * the server rotates the refresh token and treats a second use of the old one as token theft.
 */

export type FetchFn = (url: string, init?: RequestInit) => Promise<Response>;

/** Endpoints whose 401 is an answer, not an expired session. */
const NO_RETRY = ["/api/v1/login", "/api/v1/refresh", "/api/v1/auto_login", "/api/v1/logout", "/api/v1/session"];

/** Wrap a refresh call so that concurrent callers share the same in-flight attempt. */
export function singleFlight(run: () => Promise<boolean>): () => Promise<boolean> {
  let inflight: Promise<boolean> | null = null;
  return () => {
    if (!inflight) {
      inflight = run()
        .catch(() => false)
        .finally(() => {
          inflight = null;
        });
    }
    return inflight;
  };
}

/**
 * A fetch that refreshes the session once on 401 and replays the request. When the refresh fails,
 * `onExpired` is called and the original 401 response is returned.
 */
export function withRefresh(fetchFn: FetchFn, refresh: () => Promise<boolean>, onExpired: () => void): FetchFn {
  return async (url, init) => {
    const res = await fetchFn(url, init);
    if (res.status !== 401 || NO_RETRY.some((p) => url.startsWith(p))) return res;
    // a streamed request body cannot be sent twice
    if (typeof ReadableStream !== "undefined" && init?.body instanceof ReadableStream) return res;
    if (!(await refresh())) {
      onExpired();
      return res;
    }
    return fetchFn(url, init);
  };
}

const expiredListeners = new Set<() => void>();

/** Subscribe to "the session is gone" (refresh failed). Returns the unsubscribe function. */
export function onSessionExpired(cb: () => void): () => void {
  expiredListeners.add(cb);
  return () => expiredListeners.delete(cb);
}

const sameOrigin: FetchFn = (url, init) => fetch(url, { credentials: "same-origin", ...init });

/** `POST /api/v1/refresh` (rotates the refresh cookie). */
export const refreshSession = singleFlight(async () => (await sameOrigin("/api/v1/refresh", { method: "POST" })).ok);

/** The fetch used by the API client and the stream readers. */
export const authFetch: FetchFn = withRefresh(sameOrigin, refreshSession, () => {
  for (const cb of expiredListeners) cb();
});
