# weftra-components

The built-in component catalog of Weftra: about 265 components across inputs and outputs, models and
agents, prompts, processing, flow controls, data sources, files and knowledge, embeddings, vector stores,
tools and integrations.

```rust
use std::sync::Arc;
use weftra_components::{builtin_registry, BuiltinOptions};

let registry = Arc::new(builtin_registry(BuiltinOptions::new()));
```

`BuiltinOptions` lets the host supply services the components need: model registry, knowledge bases,
memory, files, MCP servers and more. The Weftra server wires these to its own storage; an embedded
application can pass its own.

Every component lists its fields, outputs and types through the catalog, which the studio uses to draw
nodes. The full list, by category, is on the website:
[weftra.liceron.in/docs/reference/components](https://weftra.liceron.in/docs/reference/components/).

To add your own components (compiled Rust, external worker processes, or opt-in Python), see
[Custom components](https://weftra.liceron.in/docs/reference/custom-components/).

Tests: `cargo test -p weftra-components`. Calls to external services are tested against local mocks.
