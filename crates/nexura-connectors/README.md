# nexura-connectors

Rust port of the Python `nexura-connectors` pack: SaaS, storage, database and mail connectors for
Nexura workflows and agents, with SSRF protection, approval-gated writes, idempotency keys and
secret redaction. All HTTP goes through `nexura_core::http::HttpTransport` (tests use
`MockTransport`); no test reaches beyond loopback (the IMAP/SMTP TLS tests bind `127.0.0.1` listeners).

```rust
use std::sync::Arc;
use nexura_connectors::{as_tools, ConnectorConfig, ConnectorEnv, SlackConnector, StaticCredentials};

let creds = Arc::new(StaticCredentials::new().with("slack-prod", "slack_bot_token", "xoxb-..."));
let env = ConnectorEnv::new(creds); // production: SSRF-pinned reqwest transport
let tools = as_tools(Arc::new(SlackConnector::new()), env, ConnectorConfig::with_ref("slack-prod"));
// slack_post_message: requires_approval() == true, effect NonIdempotent
// slack_list_channels / slack_read_history: read-only, effect Pure
```

Direct invocation (no agent), as the workflow engine does:

```rust,ignore
let out = nexura_connectors::invoke(&connector, &env, &cfg, &ctx, &json!({"operation": "list_channels", "params": {}})).await;
// Outcome::Success{outputs,..} | Outcome::Failure{code,message,retryable,..} | Outcome::Indeterminate{message}
```

## Connectors

| Module id | Credential type | Operations (W = write, needs approval) |
|---|---|---|
| `nexura.connectors.slack` | `slack_bot_token` | `post_message` (W), `list_channels`, `read_history` |
| `nexura.connectors.github` | `github_token` (PAT, OAuth record, GitHub App record) | `get_repo`, `list_issues`, `list_pulls`, `create_issue` (W), `create_comment` (W) |
| `nexura.connectors.jira` | `jira_basic` (`email:token`) | `search`, `get_issue`, `create_issue` (W, ADF), `add_comment` (W, ADF) |
| `nexura.connectors.notion` | `notion_token` | `query_database`, `get_page`, `create_page` (W), `append_blocks` (W) |
| `nexura.connectors.gdrive` | `google_oauth_token` | `list_files`, `get_file`, `download_file`, `upload_text` (W, multipart/related) |
| `nexura.connectors.gsheets` | `google_oauth_token` | `read_range`, `append_rows` (W), `update_range` (W) |
| `nexura.connectors.airtable` | `airtable_token` | `list_records`, `get_record`, `create_records` (W), `update_records` (W) |
| `nexura.connectors.s3` | `s3_access_key` (`id:secret`) | `list_objects`, `get_object`, `put_object` (W, idempotent), `delete_object` (W, idempotent); SigV4 |
| `nexura.connectors.webhook` | `webhook_url` (optional) | `send` (W) |
| `nexura.connectors.discord` | `discord_webhook_url` | `send_message` (W) |
| `nexura.connectors.teams` | `teams_webhook_url` | `send_message` (W) |
| `nexura.connectors.postgres` (`sql`) | `database_dsn` | `query` (READ ONLY, row cap), `execute` (W, one statement) |
| `nexura.connectors.mysql` (`sql`) | `database_dsn` | same ops; bundled sqlx driver with feature `mysql` (`SqlConnector::mysql_sqlx()`), else a host-supplied `SqlDriverFactory` |
| `nexura.connectors.smtp` (`mail`) | `smtp_login` (`user:password`) | `send_message` (W) |
| `nexura.connectors.imap` (`mail`) | `imap_login` (`user:password`) | `list_messages` (`mailbox`, `criteria` ALL/UNSEEN/SEEN/RECENT/FLAGGED/ANSWERED, `limit` 1..=50; headers `uid`/`from`/`to`/`subject`/`date`, newest first) |

Limits (field lengths, list sizes, page sizes) are declared once per operation in a field table
that drives validation (`loc: msg` errors, unknown keys rejected), defaults and the tool JSON Schema.
`build_manifest(&connector)` returns the Python `build_manifest` JSON (input/output/config schema,
`effect_policy`, `write_operations`, `capabilities.requires_approval`, ...).

## Safety model

* **Approval.** Writes need `InvokeContext::approval_granted` (set only by the engine/operator);
  the `approved` input is ignored. Write tools return `requires_approval() == true` and also
  refuse to run without `ToolContext::approval_granted`.
* **Config is not model input.** `credential_ref`, `base_url`, limits and the allow-list are bound
  when the tools are built; tool arguments are operation params only (unknown keys are rejected).
  Credentials are references into a `CredentialResolver`; literal-token-looking refs and a wrong
  stored credential type are refused.
* **SSRF** (`security`): https only; private, loopback, link-local, CGNAT, multicast, reserved and
  cloud-metadata destinations blocked, wrapped IPv6 forms (IPv4-mapped, NAT64, 6to4, Teredo,
  v4-compatible) unwrapped and classified. Operator allow-list from the `ConnectorEnv`, the
  execution context (`connector_allowed_hosts` metadata) and `NEXURA_CONNECTOR_ALLOWED_HOSTS`
  (never from flow config) opens *internal* ranges for named hosts and permits non-default
  `base_url` hosts; metadata/always-blocked ranges are never allow-listable and IP literals in the
  list are ignored. `base_url` must be the connector's default host or allow-listed.
* **DNS pinning.** The production transport (`PinnedTransport`) resolves each host once (injectable
  `Resolver`, default `tokio::net::lookup_host`), validates every address and pins the connection
  with reqwest `resolve_to_addrs`; TLS still verifies the original host name. Redirects and proxies
  are disabled (3xx -> `UPSTREAM_ERROR "redirect refused"`). Credentials are only sent to the base
  origin; webhook origins are pinned to the URL.
* **Bounded I/O.** Response cap 2 MB (hard 10 MB) enforced while streaming and via
  `Content-Length`; request JSON cap 262 144 B; timeout 0.1..120 s; page cap 3 (hard 10).
* **Writes.** Never retried; `Idempotency-Key` header (the step key; SigV4 S3 opts out). A transport
  error/timeout during a write, or (Slack/GitHub/Google) HTTP >= 500 / 408, is
  `Outcome::Indeterminate` ("write outcome unknown ... reconcile before retrying"); as a tool it is
  `Err(ToolExecution "INDETERMINATE_EFFECT: ...")` so the runtime can pause for `effect_unknown`.
  Tools derive the key from run id, node, tool name and `tool_call_id` (or the canonical arguments).
  Slack `client_msg_id` is a UUIDv5 of the key.
* **Reads** retry on 5xx/429/transport errors up to `max_retries` (default 2, max 3) with
  `Retry-After` (cap 5 s; vendor profiles for GitHub/Google/Slack use the longer rules, with a
  shared 30 s budget; waits that do not fit are returned as `RATE_LIMITED` + `retry_after_seconds`).
* **Redaction.** Every secret form (value, base64, parts of `user:pass`, URL path segments,
  auth-record fields) plus token-shaped strings is scrubbed from errors and outputs.
* **OAuth refresh.** Google/GitHub/Slack credentials may be plain tokens or JSON auth records
  (`access_token`, `expires_at`, `refresh_token`, `client_id`, `client_secret`, `token_url?`).
  Tokens are reused until 30 s before expiry; refresh is single-flight per
  (resolver, workspace, credential, family): concurrent invocations perform exactly one exchange
  and the rotated record is persisted with `CredentialResolver::update_secret` (refresh fails
  *before* consuming a refresh token when the resolver cannot persist). A 401 on a read triggers
  one forced refresh and retry; writes are never replayed. GitHub App records
  (`auth_type: "github_app"`, `installation_id`, and `private_key` + `app_id` | `app_jwt` | a host
  JWT provider) exchange an RS256 JWT for an installation token.

## Features

| Feature | Default | Adds |
|---|---|---|
| (none) | yes | the 11 pure-HTTP connectors, security, framework |
| `sql` | no | `SqlConnector::postgres()` (sqlx, read-only cursor, `max_rows + 1`), `SqlConnector::mysql(factory)` (host-supplied driver), `InMemorySqlDriver` |
| `mysql` | no | implies `sql`; enables sqlx's `mysql` backend on this crate's sqlx dependency only (`sqlx/mysql`); `SqlConnector::mysql_sqlx()` / `SqlxMysqlFactory`: `START TRANSACTION READ ONLY`, bound `?` parameters, at most `max_rows + 1` rows read, always `ROLLBACK`, DSN host pinned to the validated IP (`ssl-mode=verify_identity` uses the host name instead, a documented narrow rebinding window; add `?ssl-mode=required` to refuse plaintext), decoded ints/unsigned/bool/float/exact `DECIMAL` text/text/JSON/dates/times; binary columns as hex (as text in `SHOW`/`EXPLAIN`/`DESCRIBE` results, where MySQL reports names with the binary charset) |
| `mail` | no | `SmtpConnector` (own SMTP client on tokio + rustls/ring, implicit TLS or STARTTLS, AUTH PLAIN/LOGIN) and `ImapConnector` (own minimal IMAP4rev1 client: implicit TLS only, `LOGIN`, `EXAMINE` (read-only), `UID SEARCH`, `UID FETCH ... BODY.PEEK[HEADER.FIELDS (FROM TO SUBJECT DATE)]`, `LOGOUT`; non-ASCII credentials as literals, modified UTF-7 mailbox names, RFC 2047 header decoding for UTF-8 / ASCII / Latin-1 (other charsets decode as lossy UTF-8), 1 MB header budget, 4 MiB per line / 1 MB per literal / 10 000 untagged responses per command / 16 MiB per session, read retries on transport errors/timeouts with 0.25 s * 2^n backoff; auth failures are not retried). `TlsSmtpClient` / `TlsImapClient::with_extra_roots_der` add a private CA or a pinned certificate to the public roots. |

The SQL read-only gate (`sqlgate`, hand-written tokenizer, per-dialect function allow-list) is
always compiled and tested.

## Verified vs not

Verified by tests with `MockTransport` / in-memory pipes (no network): every HTTP operation's exact
URL, method, headers and body; pagination (Slack/Drive/Notion/Airtable/S3 cursors, GitHub `Link`
rules and loop detection, resume cursors); error mapping; limits; SSRF classification; approval
and idempotency; OAuth refresh incl. single-flight; GitHub App exchange with an in-test RSA key
whose JWT signature is verified; S3 SigV4 against vectors from an independent implementation; the
SQL gate; the SMTP dialogue (including STARTTLS ordering).

The IMAP client is driven through an in-memory duplex pipe by a scripted server (exact command lines, literals,
UTF-7, decoded headers, byte budget, LOGIN/EXAMINE/BYE/oversized-literal/dropped-connection failures, PREAUTH) and
over **real TLS handshakes** on a loopback socket with a test-only self-signed certificate
(`tests/fixtures/tls`): a trusted anchor with a matching name succeeds, the public roots alone and a wrong host name
are refused, for IMAP and for the SMTP client (implicit TLS).

**Live loopback verification** (`tests/live_loopback.rs`, `#[ignore]`, containers started and stopped by hand, see the
file header): `mysql:8` on 127.0.0.1 (`mysql_read_only_row_cap_types_and_writes`: DDL/DML through `execute`, row cap +
`truncated`, every decoded type, bound arguments, the server itself refuses a write inside the READ ONLY transaction,
wrong password maps to `AUTH_FAILED` without echoing it) and `greenmail/standalone` with the test certificate as its
keystore (`smtp_send_then_imap_list_roundtrip`: SMTP over implicit TLS, then IMAPS listing returns the message, a
listing leaves it `UNSEEN`, wrong password / unknown mailbox / untrusted certificate map to typed errors). Both passed. The MySQL run exercised `SELECT` (plus `CREATE`/`INSERT`/`DROP` through `execute`); `SHOW TABLES`, `SHOW VARIABLES` and `EXPLAIN` through the prepared-statement protocol were exercised too (the first run caught `SHOW TABLES` names arriving with the binary charset and being hex-encoded, which a printable-UTF-8 heuristic then broke for genuine `VARBINARY`; fixed by decoding binary columns as text only for `SHOW`/`EXPLAIN`/`DESCRIBE`). `tests/fixtures/tls/key.pem` is a committed **test-only** private key (EC P-256, `CN=localhost`), never used outside these tests.

Not verified against live services: real vendor endpoints, the sqlx Postgres driver (no database in the test
environment; only its helpers are unit-tested), SMTP STARTTLS against a real server (greenmail's plain port offers
none, so the client's refusal to send credentials is what was exercised), and `PinnedTransport` beyond its refusal
paths.

## Known gaps

* IMAP is read-only and implicit-TLS only (no STARTTLS, no plaintext port, no `AUTHENTICATE`/OAuth); only the five
  header fields are returned, no bodies or attachments. `LOGIN` errors are `AUTH_FAILED`; other failures (unknown
  mailbox, search/fetch refused) are `UPSTREAM_ERROR` (the Python pack reports every IMAP error as an auth failure).
  Address headers are decoded and unfolded but not re-parsed into display-name/addr-spec like Python's `email` policy.
* The bundled MySQL driver has no server-side cursor (MySQL's plain protocol has none): rows beyond `max_rows + 1`
  are not buffered but the server still streams them and the client discards the rest before `ROLLBACK`; the connector
  timeout bounds that. Types without a mapping (`GEOMETRY`/`BIT` decode as hex; other statements keep hex for binary columns) fall back to text, then to
  `"<unsupported type X>"`.
* No HMAC-signed webhook and no generic "http request" connector: neither exists in the Python
  source or the spec table, so they were not invented.
* `sslmode=verify-full` Postgres connections use the validated host name (sqlx cannot verify a
  name while connecting to a pinned IP), leaving a narrow re-resolution window; other modes pin.
* Auth headers are not refreshed between retry attempts of one request (refresh happens before
  each API call and once after a 401).
