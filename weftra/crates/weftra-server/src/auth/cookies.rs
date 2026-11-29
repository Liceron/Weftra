//! Session cookies: `refresh_token_lf`, `access_token_lf` (both HttpOnly) and the empty
//! `apikey_tkn_lflw` store cookie Langflow's frontend expects. Several `Set-Cookie` headers are appended,
//! never inserted (insert would keep only the last one).

use axum::http::header::{COOKIE, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue};

use crate::config::{AuthSettings, SameSite};

/// Refresh-token cookie name.
pub const REFRESH_COOKIE: &str = "refresh_token_lf";
/// Access-token cookie name.
pub const ACCESS_COOKIE: &str = "access_token_lf";
/// Store API key cookie name (always empty here: the Langflow Store is out of scope).
pub const STORE_COOKIE: &str = "apikey_tkn_lflw";

/// One cookie value from the request's `Cookie` headers.
pub fn read(headers: &HeaderMap, name: &str) -> Option<String> {
    headers.get_all(COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';')).find_map(|pair| {
        let (k, v) = pair.trim().split_once('=')?;
        (k == name && !v.is_empty()).then(|| v.trim_matches('"').to_owned())
    })
}

struct Attrs<'a> {
    http_only: bool,
    secure: bool,
    same_site: SameSite,
    domain: Option<&'a str>,
}

fn cookie(name: &str, value: &str, max_age: Option<i64>, a: &Attrs<'_>) -> String {
    let mut s = format!("{name}={value}; Path=/; SameSite={}", a.same_site.as_str());
    if let Some(age) = max_age {
        s.push_str(&format!("; Max-Age={age}"));
        if age == 0 {
            s.push_str("; Expires=Thu, 01 Jan 1970 00:00:00 GMT");
        }
    }
    if a.http_only {
        s.push_str("; HttpOnly");
    }
    if a.secure {
        s.push_str("; Secure");
    }
    if let Some(d) = a.domain {
        s.push_str(&format!("; Domain={d}"));
    }
    s
}

fn append(headers: &mut HeaderMap, value: String) {
    if let Ok(v) = HeaderValue::from_str(&value) {
        headers.append(SET_COOKIE, v);
    }
}

fn attrs(cfg: &AuthSettings, refresh: bool) -> Attrs<'_> {
    let (secure, same_site) = if refresh { (cfg.refresh_secure, cfg.refresh_same_site) } else { (cfg.access_secure, cfg.access_same_site) };
    // browsers drop `SameSite=None` cookies without `Secure`
    Attrs { http_only: true, secure: secure || same_site == SameSite::None, same_site, domain: cfg.cookie_domain.as_deref() }
}

/// Set the three session cookies.
pub fn set_session(headers: &mut HeaderMap, cfg: &AuthSettings, access: &str, refresh: &str) {
    append(headers, cookie(REFRESH_COOKIE, refresh, Some(cfg.refresh_token_ttl), &attrs(cfg, true)));
    append(headers, cookie(ACCESS_COOKIE, access, Some(cfg.access_token_ttl), &attrs(cfg, false)));
    let store = Attrs { http_only: false, secure: cfg.access_secure, same_site: cfg.access_same_site, domain: cfg.cookie_domain.as_deref() };
    append(headers, cookie(STORE_COOKIE, "", None, &store));
}

/// Expire the three session cookies.
pub fn clear_session(headers: &mut HeaderMap, cfg: &AuthSettings) {
    append(headers, cookie(REFRESH_COOKIE, "", Some(0), &attrs(cfg, true)));
    append(headers, cookie(ACCESS_COOKIE, "", Some(0), &attrs(cfg, false)));
    let store = Attrs { http_only: false, secure: cfg.access_secure, same_site: cfg.access_same_site, domain: cfg.cookie_domain.as_deref() };
    append(headers, cookie(STORE_COOKIE, "", Some(0), &store));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_cookies_are_http_only_same_site_and_appended() {
        let cfg = AuthSettings::default();
        let mut h = HeaderMap::new();
        set_session(&mut h, &cfg, "AAA", "RRR");
        let all: Vec<&str> = h.get_all(SET_COOKIE).iter().map(|v| v.to_str().unwrap()).collect();
        assert_eq!(all.len(), 3);
        assert!(all[0].starts_with("refresh_token_lf=RRR; Path=/; SameSite=Lax; Max-Age=604800; HttpOnly"));
        assert!(all[1].starts_with("access_token_lf=AAA; Path=/; SameSite=Lax; Max-Age=3600; HttpOnly"));
        assert!(!all[0].contains("Secure"));
        assert!(all[2].starts_with("apikey_tkn_lflw=;") && !all[2].contains("HttpOnly"));
        let secure = AuthSettings { refresh_secure: true, cookie_domain: Some("example.org".into()), ..AuthSettings::default() };
        let mut h = HeaderMap::new();
        set_session(&mut h, &secure, "a", "r");
        let r = h.get_all(SET_COOKIE).iter().next().unwrap().to_str().unwrap().to_owned();
        assert!(r.contains("; Secure") && r.contains("; Domain=example.org"));
        let mut h = HeaderMap::new();
        clear_session(&mut h, &cfg);
        assert!(h.get_all(SET_COOKIE).iter().all(|v| v.to_str().unwrap().contains("Max-Age=0")));
    }

    #[test]
    fn cookies_are_read_from_any_cookie_header() {
        let mut h = HeaderMap::new();
        h.append(COOKIE, "a=1; access_token_lf=tok".parse().unwrap());
        h.append(COOKIE, "refresh_token_lf=\"r\"".parse().unwrap());
        assert_eq!(read(&h, ACCESS_COOKIE).as_deref(), Some("tok"));
        assert_eq!(read(&h, REFRESH_COOKIE).as_deref(), Some("r"));
        assert_eq!(read(&h, "missing"), None);
    }
}
