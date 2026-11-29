//! GitHub REST connector (PAT, OAuth record or GitHub App installation record).
//!
//! Docs: <https://docs.github.com/en/rest> (issues, pulls, repos) and
//! <https://docs.github.com/en/rest/apps/apps#create-an-installation-access-token-for-an-app>.
//! `Link: rel="next"` pagination is followed only to the same origin and only to this
//! repository's list endpoint (`/repos/{o}/{r}/{kind}` or `/repositories/{id}/{kind}`).

use async_trait::async_trait;
use serde_json::{json, Value};
use url::Url;

use crate::connector::{Call, Connector, OpDef};
use crate::error::{ConnectorError, Result};
use crate::http::{result_data, safe_id, RateProfile};
use crate::pagination::{page_items, partial, resume};
use crate::params::{Field, Item, ParamSpec, Params};
use crate::rest::{api, ApiReq, JwtProvider, RefreshSpec, RestSpec};

/// GitHub connector.
pub struct GitHubConnector {
    ops: Vec<OpDef>,
    app_jwt_provider: Option<JwtProvider>,
}

impl Default for GitHubConnector {
    fn default() -> Self {
        Self::new()
    }
}

fn repo_fields() -> Vec<Field> {
    vec![Field::string("owner").range(1, 100).required(), Field::string("repo").range(1, 100).required()]
}

fn with_repo(mut extra: Vec<Field>) -> ParamSpec {
    let mut f = repo_fields();
    f.append(&mut extra);
    ParamSpec::new(f)
}

fn list_spec() -> ParamSpec {
    with_repo(vec![
        Field::string("state").pattern("^(open|closed|all)$").default(json!("open")),
        Field::integer("per_page").range(1, 100).default(json!(30)),
        Field::string("cursor").max(2048),
        Field::integer("max_items").range(1, 10000),
    ])
}

impl GitHubConnector {
    /// Build the connector.
    pub fn new() -> Self {
        Self {
            ops: vec![
                OpDef::read("get_repo", "Fetch repository metadata", with_repo(vec![])),
                OpDef::read("list_issues", "List issues (Link pagination)", list_spec()),
                OpDef::read("list_pulls", "List pull requests (Link pagination)", list_spec()),
                OpDef::write(
                    "create_issue",
                    "Create an issue",
                    with_repo(vec![
                        Field::string("title").range(1, 256).required(),
                        Field::string("body").max(20000).default(json!("")),
                        Field::array("labels", Item::Str(None)).max(20),
                    ]),
                ),
                OpDef::write(
                    "create_comment",
                    "Comment on an issue or pull request",
                    with_repo(vec![Field::integer("issue_number").min(1).required(), Field::string("body").range(1, 20000).required()]),
                ),
            ],
            app_jwt_provider: None,
        }
    }

    /// Supply GitHub App JWTs from the host (instead of `app_jwt` / `private_key` in the record).
    pub fn with_app_jwt_provider(mut self, p: JwtProvider) -> Self {
        self.app_jwt_provider = Some(p);
        self
    }

    fn repo_path(p: &Params) -> Result<String> {
        Ok(format!("/repos/{}/{}", safe_id(p.req_str("owner")?, "owner")?, safe_id(p.req_str("repo")?, "repo")?))
    }
}

/// The `rel="next"` URL of a `Link` header.
pub fn link_next(header: &str) -> Option<String> {
    header.split(',').find_map(|part| {
        let part = part.trim();
        let url = part.strip_prefix('<')?.split_once('>')?;
        let rel_next = url.1.split(';').any(|p| {
            let p = p.trim();
            p.strip_prefix("rel=").map(|v| v.trim_matches('"').split_whitespace().any(|r| r == "next")).unwrap_or(false)
        });
        rel_next.then(|| url.0.to_string())
    })
}

fn page_key(url: &str, state: &str, size: i64) -> String {
    let Ok(u) = Url::parse(url) else { return url.to_string() };
    let mut q: Vec<(String, String)> = u.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
    for (k, d) in [("page", "1".to_string()), ("state", state.to_string()), ("per_page", size.to_string())] {
        if !q.iter().any(|(ek, _)| ek == k) {
            q.push((k.to_string(), d));
        }
    }
    q.sort();
    let mut base = u.clone();
    base.set_query(None);
    format!("{base}?{}", crate::http::encode_query(&q))
}

impl GitHubConnector {
    async fn list(&self, p: &Params, call: &mut Call, kind: &str) -> Result<Value> {
        let mut items: Vec<Value> = Vec::new();
        match self.list_pages(p, call, kind, &mut items).await {
            Ok(v) => Ok(v),
            Err(e) if !items.is_empty() => Err(e.with_partial(result_data(json!(items), None, true))),
            Err(e) => Err(e),
        }
    }

    async fn list_pages(&self, p: &Params, call: &mut Call, kind: &str, items: &mut Vec<Value>) -> Result<Value> {
        let spec = self.rest();
        let path = format!("{}/{kind}", Self::repo_path(p)?);
        let base = call.base_url(spec.default_base.as_deref())?;
        let state = p.str("state").unwrap_or("open").to_string();
        let max_items = p.int("max_items").map(|m| m as usize);
        let binding = json!({"path": path, "state": state});
        let (mut cursor, mut offset, size) = resume(p.str("cursor"), p.int_or("per_page", 30), 100, Some(&binding))?;
        let prefix = Url::parse(&base).map(|u| u.path().trim_end_matches('/').to_string()).unwrap_or_default();
        let mut seen: Vec<String> = Vec::new();

        let validate = |call: &Call, url: &str, upstream: bool| -> Result<()> {
            let bad = |m: &str| if upstream { ConnectorError::ssrf(m.to_string()) } else { ConnectorError::invalid_params(m.to_string()) };
            let msg = "cursor does not point at this repository's list endpoint";
            let parts = Url::parse(url).map_err(|_| bad(msg))?;
            if !call.http.same_origin(url) || !parts.username().is_empty() || parts.password().is_some() || parts.fragment().is_some() {
                return Err(bad(msg));
            }
            let want = format!("{prefix}{path}");
            let ok = parts.path() == want
                || parts.path().strip_prefix(&format!("{prefix}/repositories/")).and_then(|r| r.split_once('/')).is_some_and(|(id, k)| {
                    !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) && k == kind
                });
            if ok {
                Ok(())
            } else {
                Err(bad(msg))
            }
        };

        if let Some(c) = &cursor {
            validate(call, c, false)?;
        }
        for _ in 0..call.max_pages() {
            let current = cursor.clone();
            let mut req = ApiReq::get(path.clone()).url(current.clone());
            if current.is_none() {
                req = req.query([("state", state.clone()), ("per_page", size.to_string())]);
            }
            let resp = api(call, &spec, req).await?;
            seen.push(page_key(current.as_deref().unwrap_or(&format!("{base}{path}")), &state, size));
            let page = page_items(&resp.json()?, None, offset)?;
            let remaining = match max_items {
                None => page.len(),
                Some(m) => m.saturating_sub(items.len()),
            };
            let end = (offset + remaining).min(page.len());
            items.extend(page[offset..end].iter().cloned());
            if offset + remaining < page.len() {
                return Ok(result_data(json!(items), Some(partial(current.as_deref(), offset + remaining, size, Some(&binding))), true));
            }
            offset = 0;
            cursor = match resp.header("link").and_then(link_next) {
                Some(link) => {
                    let from = current.clone().unwrap_or_else(|| format!("{base}{path}"));
                    let joined = Url::parse(&from).ok().and_then(|b| b.join(&link).ok()).map(|u| u.to_string()).ok_or_else(|| ConnectorError::ssrf("cursor does not point at this repository's list endpoint"))?;
                    validate(call, &joined, true)?;
                    if seen.contains(&page_key(&joined, &state, size)) {
                        let mut out = result_data(json!(items), None, true);
                        out["pagination_loop"] = json!(true);
                        return Ok(out);
                    }
                    Some(joined)
                }
                None => None,
            };
            if cursor.is_none() || max_items.is_some_and(|m| items.len() >= m) {
                break;
            }
        }
        let truncated = cursor.is_some();
        Ok(result_data(json!(items), cursor, truncated))
    }
}

#[async_trait]
impl Connector for GitHubConnector {
    fn module_id(&self) -> &str {
        "nexura.connectors.github"
    }
    fn title(&self) -> &str {
        "GitHub"
    }
    fn description(&self) -> &str {
        "GitHub REST API with a personal or app token."
    }
    fn credential_type(&self) -> &str {
        "github_token"
    }
    fn ops(&self) -> &[OpDef] {
        &self.ops
    }
    fn default_base_url(&self) -> Option<&str> {
        Some("https://api.github.com")
    }
    fn rate_profile(&self) -> Option<RateProfile> {
        Some(RateProfile::Github)
    }
    fn indeterminate_status(&self) -> bool {
        true
    }
    fn rest(&self) -> RestSpec {
        RestSpec::bearer(self.default_base_url())
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .refreshing(RefreshSpec {
                family: "github",
                token_url: "https://github.com/login/oauth/access_token",
                github_app: true,
                app_jwt_provider: self.app_jwt_provider.clone(),
            })
    }

    async fn run(&self, op: &OpDef, p: Params, call: &mut Call) -> Result<Value> {
        let spec = self.rest();
        match op.name {
            "get_repo" => {
                let r = api(call, &spec, ApiReq::get(Self::repo_path(&p)?)).await?;
                Ok(result_data(r.json()?, None, false))
            }
            "list_issues" => self.list(&p, call, "issues").await,
            "list_pulls" => self.list(&p, call, "pulls").await,
            "create_issue" => {
                let mut body = json!({"title": p.req_str("title")?, "body": p.str("body").unwrap_or("")});
                if let Some(l) = p.arr("labels").filter(|l| !l.is_empty()) {
                    body["labels"] = json!(l);
                }
                let r = api(call, &spec, ApiReq::post_write(format!("{}/issues", Self::repo_path(&p)?)).json(body)).await?.json()?;
                Ok(result_data(json!({"number": r.get("number"), "html_url": r.get("html_url")}), None, false))
            }
            _ => {
                let n = p.int("issue_number").unwrap_or(0);
                let r = api(call, &spec, ApiReq::post_write(format!("{}/issues/{n}/comments", Self::repo_path(&p)?)).json(json!({"body": p.req_str("body")?}))).await?.json()?;
                Ok(result_data(json!({"id": r.get("id"), "html_url": r.get("html_url")}), None, false))
            }
        }
    }
}

#[cfg(test)]
mod unit {
    use super::*;

    #[test]
    fn link_header_next() {
        let h = r#"<https://api.github.com/repositories/1/issues?page=2>; rel="next", <https://api.github.com/repositories/1/issues?page=9>; rel="last""#;
        assert_eq!(link_next(h).as_deref(), Some("https://api.github.com/repositories/1/issues?page=2"));
        assert_eq!(link_next(r#"<https://x/?page=1>; rel="prev""#), None);
        assert_eq!(link_next(""), None);
    }
}
