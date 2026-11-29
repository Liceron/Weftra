# weftra-server

The Weftra server: REST API, studio hosting, users and API keys, encrypted variables, run history,
MCP server and client, A2A, webhooks, triggers and the shareable playground. Data is stored in one
SQLite file.

## Run

```bash
cargo run --release -p weftra-server --bin weftra -- \
  --static-dir weftra/web/dist --starters-dir weftra/fixtures/starters
```

Open http://localhost:7860. On a loopback address you are signed in automatically. To listen on a
network address, pass `--allow-network` and create a superuser with `WEFTRA_SUPERUSER` and
`WEFTRA_SUPERUSER_PASSWORD`.

Useful flags:

| Flag | What it does |
|---|---|
| `--host`, `--port` | Address to listen on (default `127.0.0.1:7860`) |
| `--db`, `--data-dir` | SQLite file and data directory |
| `--static-dir` | Serve the built studio from this folder |
| `--starters-dir` | Offer the flows in this folder as templates |
| `--fake-models` | Answer every model call with an offline test model (demos, tests) |
| `--allow-mcp-stdio` | Allow MCP servers that run as local commands |
| `--allow-private-destinations` | Allow outbound calls to private and loopback addresses |

Every flag also has a `WEFTRA_*` environment variable. The full list, with defaults, is in the
[configuration reference](https://weftra.liceron.in/docs/reference/configuration/). The API is in the
[REST API reference](https://weftra.liceron.in/docs/reference/rest-api/).

## Embed

```rust
let registry = std::sync::Arc::new(weftra_components::builtin_registry(weftra_components::BuiltinOptions::new()));
weftra_server::serve(weftra_server::ServerConfig::default(), registry).await?;
```

Build without the `builtin-components` feature to start with an empty catalog and register your own.

## Security

Variables marked as credentials are encrypted (AES-256-GCM) and never returned by the API. Outbound
requests from components are checked against private and metadata addresses unless you allow them.
See [Security notes](https://weftra.liceron.in/docs/operate/security/).

Tests: `cargo test -p weftra-server`.
