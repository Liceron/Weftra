---
title: Status and roadmap
description: What works in Weftra today, what is not done, and what is planned.
---

Weftra is **pre-alpha**. There is no release yet. You build it from source.

## What is verified

- The latest recorded CI run (2026-11-28) passed the whole test suite. It includes all 27 starter flows end to end, through the engine and through the server's `/api/v2/workflows` with fake models.
- The server has 215 tests: auth, per-user scoping, flows, runs, builds, durable jobs, human in the loop, MCP, A2A, triggers, component workers, and more.
- The studio passes typecheck, its unit tests and a production build. It has been exercised in headless Chromium: editor, run, playground, human-input card, public playground, login and settings.
- The Docker image was built and checked: superuser bootstrap, login, the component catalog, a starter run with fake models, the web studio, data surviving a restart, and a non-root user.
- No Weftra model component has been run against a live provider. The underlying provider clients were run live only against a local Ollama server.

## Known gaps

### Not yet supported

- the store, voice mode, vendor push triggers, and the deployments, RBAC and audit surfaces
- Postgres as the database (SQLite only)
- creating stored variables from environment variables at startup
- MCP resources and prompts, and the MCP install and composer routes
- live model discovery for Ollama and OpenAI-compatible servers; `POST /models/validate-provider`
- AG-UI replay of jobs that are no longer in memory
- spilling unwritten telemetry rows to disk on a crash

### Components

- Composio components, vendor push triggers, and components that need a Python runtime or native drivers are not supported.
- About 20 vendor components were left out because their APIs could not be verified.
- Live vendor calls are untested. Request paths are checked against mocks.
- Knowledge bases use a local in-memory index rebuilt from stored documents. There are no remote backends, connectors or folder ingest.

### Studio

Not built yet: tool-call chips, freezing components from the UI, chat attachments, a command palette, auto-layout, creating groups, an icon rail, an MCP sidebar and a publish dialog.

### Engine

- A human-in-the-loop pause inside a loop body is not supported.
- A pause inside a cyclic graph is untested.

### Security

- The Python bridge is opt-in and not a sandbox.
- The inbound webhook trigger route has no rate limit yet.
- DNS rebinding is not covered by the outbound destination policy.

## Roadmap

Planned, in no particular order and without dates:

- a credentials hub
- an MCP sidebar and Publish dialog in the studio (today you choose MCP tools through the [project API](/docs/reference/mcp/#choosing-which-flows-are-tools))
- Warpra Studio
- release packages: Docker images and prebuilt binaries, so you no longer need to build from source
