<div align="center">

# Weftra

**Build AI agents and RAG flows by connecting the pieces.**

Drag models, agents, tools and data sources onto a canvas, wire them up, chat with the result,
and call it from your app. Weftra runs your flows on a fast Rust engine, in one binary with one SQLite file.

[Website](https://weftra.liceron.in) ·
[Documentation](https://weftra.liceron.in/docs/getting-started/) ·
[Quickstart](#quickstart) ·
[License](#license)

![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-3a3dd6)
![Rust 1.85+](https://img.shields.io/badge/rust-1.85%2B-3a3dd6)
![Status: pre-release](https://img.shields.io/badge/status-pre--release-c2412d)

</div>

---

## Why Weftra

- **Visual, but not a toy.** A canvas editor with typed connections, about 265 built-in components,
  agents that use other components as tools, loops, conditions and human approval steps.
- **See where the time goes.** Every run shows how long each component took, measured on the server,
  with a timeline of the whole run and the output of every step one click away.
- **Every flow is an API.** Call any flow over REST, stream its events, expose it as MCP tools, trigger
  it from a webhook or a schedule, or share a public chat link.
- **Small to run.** One Rust binary and one SQLite file. No Python required.
- **Bring your flows.** Import flows saved as Langflow JSON, or ZIP exports, and they open as they are.

## Quickstart

You need Rust 1.85 or newer, Node.js 22 and npm.

```bash
git clone https://github.com/Liceron/Weftra.git weftra && cd weftra

# build the studio (the web interface)
(cd weftra/web && npm ci && npm run build)

# run the server with the studio and the 27 starter templates
cargo run --release -p weftra-server --bin weftra -- \
  --static-dir weftra/web/dist --starters-dir weftra/fixtures/starters
```

Open **http://localhost:7860**. On your own machine you are signed in automatically.

No model keys yet? Add `--fake-models` to try every flow with an offline test model.

### With Docker

```bash
cp deploy/weftra/.env.example deploy/weftra/.env   # set WEFTRA_SUPERUSER_PASSWORD and WEFTRA_SECRET_KEY
docker compose -f deploy/weftra/compose.yaml up -d --build
```

The compose file publishes the port on `127.0.0.1` only. Put a TLS reverse proxy in front of it for
public access.

## How you use it

1. **Make a flow.** Start from a template, drag components from the palette, or import a flow file.
2. **Run it.** Each component shows its status and time; the run log shows the whole run.
3. **Chat with it.** The Playground keeps one session per conversation.
4. **Call it from your app.** The API button gives you a ready snippet:

```bash
curl -X POST 'http://localhost:7860/api/v1/run/<flow id>' \
  -H 'Content-Type: application/json' \
  -d '{"input_value": "Hello", "session_id": "my-session"}'
```

## What's inside

| Area | Highlights |
|---|---|
| **Studio** | Canvas editor with undo and redo, component search, typed and shaped ports, tool mode, notes, run log with server timings, output inspector, playground, light and dark themes |
| **Components** | Inputs and outputs, prompts, models and agents, memory, processing, flow controls (if/else, loops, sub-flows, human input), data sources, files, knowledge bases, embeddings, vector stores, web search and scraping, MCP and A2A, and many service integrations |
| **Models** | OpenAI, Anthropic, Google Gemini and Vertex AI, Amazon Bedrock, Azure OpenAI, Mistral, Groq, Ollama, Cohere, IBM watsonx, NVIDIA and other OpenAI-compatible providers |
| **Vector stores** | Qdrant, pgvector, Chroma, Pinecone, Weaviate, Milvus, Elasticsearch, OpenSearch, Redis, MongoDB Atlas, Astra DB, Cassandra, Supabase, FAISS and an in-memory store |
| **Server** | REST API with streaming, users and API keys, encrypted variables, flow versions, import and export, webhooks, schedules, MCP server per project, A2A, shareable public playground |
| **Extending** | Compiled Rust components, external component workers over a JSON-lines protocol, and opt-in Python custom components |

## Repository layout

```
weftra/
  crates/
    weftra-core/        flow engine: graph, scheduling, typed values, events, human-in-the-loop
    weftra-components/  the built-in component catalog
    weftra-server/      REST API, auth, storage (SQLite), MCP, triggers; the `weftra` binary
  web/                  the studio (React + TypeScript)
  site/                 the website and documentation (Astro)
  fixtures/starters/    the 27 starter templates
crates/                 shared Nexura libraries: models, tools, vector stores, MCP, agents, text
deploy/                 Dockerfile and compose setup
```

## Configuration

Every flag has an environment variable (`WEFTRA_*`). The most used:

| Variable | Default | Purpose |
|---|---|---|
| `WEFTRA_HOST`, `WEFTRA_PORT` | `127.0.0.1`, `7860` | Listen address. A non-loopback host also needs `--allow-network` |
| `WEFTRA_DB` | `<data dir>/weftra.db` | SQLite database file |
| `WEFTRA_SECRET_KEY` | key file in the data dir | Encrypts stored credentials and signs sessions |
| `WEFTRA_SUPERUSER`, `WEFTRA_SUPERUSER_PASSWORD` | `admin` | First admin account when auto-login is off |
| `WEFTRA_AUTO_LOGIN` | on for loopback | Sign in automatically on your own machine |

The full list is in the [configuration reference](https://weftra.liceron.in/docs/reference/configuration/).

## Development

```bash
cargo test -p weftra-core -p weftra-components -p weftra-server   # Rust tests
cargo clippy --workspace --all-targets -- -D warnings
(cd weftra/web && npm test && npm run typecheck)                    # studio tests
(cd weftra/site && npm ci && npm run dev)                           # website and docs on :4321
```

Build commands use `CARGO_BUILD_JOBS` if you want to limit memory use on small machines.

## Status

Weftra is **pre-release**. The engine, server and studio are tested, but there are no release
packages yet and APIs may still change. Integrations with external services are tested against local
mocks; try them with your own accounts before relying on them. See
[Status and roadmap](https://weftra.liceron.in/docs/project/status/).

## Security

Credentials are encrypted at rest (AES-256-GCM) and never returned by the API. Outbound requests from
components cannot reach private or metadata addresses unless you allow them. MCP servers that run as
local commands and Python custom components are off by default; Python components are not sandboxed.

Please report vulnerabilities privately through GitHub's **Report a vulnerability** button on the
Security tab of this repository, not in public issues.

## Contributing

Issues and pull requests are welcome. For larger changes, open an issue first to agree on the
approach. Please run the tests and `cargo clippy` before sending a pull request.

## License

Weftra is licensed under the [Apache License 2.0](LICENSE). Third-party material included in this
repository is listed in [THIRD_PARTY.md](THIRD_PARTY.md).

Made by [Liceron](https://liceron.in).
