# nexura-a2a

Agent2Agent (A2A) protocol **1.0** client and server for Nexura agents (JSON-RPC binding, SSE
streaming) with the **0.3** method names and payload shapes accepted/spoken for compatibility, and
Ed25519-signed agent cards. Ported from the Python `nexura_agents.a2a` package; wire details were
checked against <https://a2a-protocol.org/latest/specification/> (data model section 4, error codes
section 5.4, JSON-RPC binding section 9, card signatures section 8.4).

All client I/O goes through `nexura_core::http::HttpTransport`; the server is an `axum::Router`.
Tests wire the two together in process (a transport that calls the router with tower `oneshot`), so
nothing touches the network.

## Server

```rust
use nexura_a2a::A2aServer;

let server = A2aServer::builder(agent, "https://agents.example.com/support")
    .bearer_token("secret")                       // optional; advertised in the card
    .signing_key(ed25519_signing_key, "key-1")    // optional; signs the card
    .build()?;
let router = server.router();                     // GET /.well-known/agent-card.json, POST /
server.serve("127.0.0.1:8200".parse()?).await?;   // or mount `router` in your own axum app
```

* Methods: `SendMessage`, `SendStreamingMessage`, `GetTask`, `ListTasks`, `CancelTask`,
  `SubscribeToTask`; 0.3 names `message/send`, `message/stream`, `tasks/get`, `tasks/cancel`,
  `tasks/resubscribe` (responses converted to the 0.3 shapes). Push-notification methods answer
  `-32003`, extended-card methods `-32007`, unknown methods `-32601`; `A2A-Version` other than
  `1.x`/`0.3.x` answers `-32009`.
* Lifecycle from the runner's event stream: `submitted` -> `working` (plus a `working` status
  message when a tool starts) -> artifact `output` + `completed`; `failed` carries the fixed text
  "The agent run failed."; `canceled` through the run's `ExecutionContext` cancel token.
* Approvals and questions: a paused run becomes `input-required`. The agent message holds a text
  explanation and a data part `{"pendingApprovals":[{key, tool, arguments, digest, kind, question?}]}`.
  The client replies on the same task with a data part
  `{"approve": true | [keys] | {key: digest}, "reject": {key: reason}, "answers": {key: text}}`.
  Digest maps are compared in constant time and are always forwarded to the runner as digest
  decisions, so an approval is bound to the exact reviewed action; unknown keys, wrong digests and
  missing/duplicate decisions are `-32602` and the task stays paused. A plain text reply answers a
  lone `ask_user` question.
* Contexts: runs in one `contextId` are serialized and share a session (`SessionStore`, in memory
  by default), so follow-up tasks see the conversation.
* Storage: `TaskStore` trait + bounded `InMemoryTaskStore` (LRU + idle TTL; running tasks are never
  evicted; when every slot is running new tasks are refused).
* Security: loopback-only by default (`serve` refuses a non-loopback address unless a bearer token
  or `allow_remote(true)` is set), bearer token compared in constant time, `Origin` header refused
  unless allow-listed, request bodies capped (4 MiB), internal errors never include details.

## Client

```rust
use nexura_a2a::{A2aClient, ClientDecision, SendOptions};

let client = A2aClient::builder("https://agents.example.com/support", transport)
    .bearer("secret")
    .card_keys(trusted_keys)          // optional: require a valid card signature
    .build()?;
let task = client.send_text("Where is order A1?", &SendOptions::default()).await?;
if task.is_input_required() {
    let task = client.decide(task.id.as_deref().unwrap(), &ClientDecision::approve_reviewed(&task)).await?;
}
let mut events = client.stream(vec![Part::text("hi")], &SendOptions::default()).await?;
let tool = client.as_tool(None, None, false);   // a nexura_core::Tool for any Agent
```

`get_card`, `send`, `send_text`, `stream`, `subscribe`, `get_task`, `list_tasks`, `cancel`,
`decide`, `as_tool`. The client speaks 1.0 when the card offers a 1.0 JSON-RPC interface and the 0.3
names and shapes for 0.3 cards (`url` / `preferredTransport`). Responses and stream events are
capped at 8 MiB; a card pointing at another origin is refused unless `allow_host` was used; `https`
never downgrades to `http`; transport errors are redacted with `safe_error_snippet`.

## Signed agent cards

`sign_agent_card` / `verify_agent_card`: detached JWS (`alg: EdDSA`, `typ: JOSE`, `kid`, optional
`jku`) over the RFC 8785 canonical form of the card without `signatures`, with default-valued
(empty string/list/object) members removed. This is the same canonicalization as the Python
`a2a/signing.py`. Keys come only from the caller (`kid` -> `VerifyingKey`, or a JWK via
`public_key_from_jwk`); `jku` is never fetched; headers with `crit` are skipped.

## Verified vs not

Verified by `cargo test -p nexura-a2a` (offline): client <-> server round trip, streaming event
order, 0.3 names/shapes both directions, card signing / tamper / wrong key / unsigned / disallowed
algorithm, approval round trip (digest binding, wrong digest, unknown key, missing decision,
`approve: true`, reject), `ask_user` answers, cancel (running and paused), error codes, bearer auth,
origin and body limit, bind policy, pagination and store eviction, `as_tool` (mock request
assertions and a remote agent used as a tool of another agent), JCS vectors.
Not verified: interoperability with third-party A2A implementations (no live calls were made).

## Not implemented

* Push notifications (answered `-32003`), OAuth/OIDC/mTLS security flows (only an HTTP bearer scheme
  is advertised/enforced), gRPC and HTTP+JSON bindings, extended agent card
  (`GetExtendedAgentCard` answers `-32007`), extensions negotiation, `acceptedOutputModes`,
  multi-tenant paths, `referenceTaskIds`.
* Card signature algorithms other than EdDSA (ES256/ES384/RS256/PS256); JWKS fetching.
* Serving teams (only a single `Agent`); streaming of partial text (`text_delta`) as artifact
  chunks (the output arrives as one artifact after the run's checks pass).
* JCS of integers beyond 64 bits.
* A paused task's interruption lives in the `TaskStore` record; the default store is in memory, so
  pauses do not survive a restart. Another task running in the same context between a pause and its
  resume makes the resume fail with a session conflict.
