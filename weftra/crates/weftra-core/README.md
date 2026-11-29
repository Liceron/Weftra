# weftra-core

The Weftra flow engine. It reads flow JSON, validates and sorts the graph, runs components (in parallel
where the graph allows), streams build events, and pauses and resumes runs that wait for a person.

It has no HTTP layer and no built-in components: you give it a `ComponentRegistry`
(see [`weftra-components`](../weftra-components)) and a flow.

```rust
use std::sync::Arc;
use weftra_components::{builtin_registry, BuiltinOptions};
use weftra_core::{FlowDoc, FlowEngine, RunRequest};

let opts = BuiltinOptions::new();
let engine = Arc::new(FlowEngine::new(Arc::new(builtin_registry(opts.clone()))));
opts.engine.bind(&engine); // lets Run Flow / Sub Flow components run other flows

let flow = FlowDoc::from_json_str(&std::fs::read_to_string("my-flow.json")?)?;
let response = engine.run(&flow.data, RunRequest::with_input("What is Rust?")).await?;
println!("{}", response.text());
```

What it covers:

- Flow JSON in and out without loss (unknown keys are kept), groups, notes and handles.
- Graph validation, cycle detection, layered scheduling, conditional branches, loops.
- Typed values between components (messages, data, tables, tools, models, embeddings, vector stores).
- Components used as tools by agents, and flows used as tools.
- Build events as NDJSON or server-sent events.
- Human-in-the-loop pauses with resumable state.

Tests: `cargo test -p weftra-core`.
