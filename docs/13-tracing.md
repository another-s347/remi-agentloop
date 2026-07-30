# Tracing

`remi-agentloop` exposes a backend-neutral `Tracer` trait covering run, model, tool,
interrupt, resume, and span lifecycle events. `StdoutTracer` and `CompositeTracer`
are always available. Enable the optional `tracing-sentry` feature to use
`SentryTracer`.

## Sentry Agent Tracing

`SentryTracer` emits the manual span semantics used by Sentry Agent Monitoring:

- root and nested agents: `gen_ai.invoke_agent`
- model calls: `gen_ai.chat`
- tool calls: `gen_ai.execute_tool`

The host application must initialize the Sentry Rust SDK and configure trace
sampling. The tracer does not own a DSN or initialize a second Sentry client.

```rust
use remi_agentloop::prelude::{AgentBuilder, SentryTracer};

let tracer = SentryTracer::new("assistant")
    .with_provider_name("openai");

let agent = AgentBuilder::new()
    .model(model)
    .tracer(tracer)
    .build_loop();
```

Content capture is off by default. Metadata such as model, provider, token usage,
tool name, status, and anonymous run/thread correlation remains available.

```rust
use std::sync::Arc;
use remi_agentloop::prelude::SentryTracer;

let tracer = SentryTracer::new("assistant")
    .with_content_capture(true)
    .with_content_redactor(Arc::new(|text| redact_secrets(text)));
```

Captured content is limited to 32 KiB per item. Truncated values set
`remi.content_truncated=true`. Applications should always supply a secret redactor
when enabling content capture.

## Lifecycle behavior

The tracer keys active Sentry transactions and spans by `SpanNode.span_id`.
Interrupt and resume update structured attributes on the existing run. Completing
a run finishes and removes any unfinished descendants, so missing or out-of-order
end events cannot leak active spans.

Status mapping:

| Agent status | Sentry status |
|---|---|
| completed | `Ok` |
| cancelled or interrupted | `Cancelled` |
| model or tool error | `InternalError` |
| maximum turns exceeded | `ResourceExhausted` |

Errors on trace spans contain only their type. Error messages remain the
responsibility of the host application's Sentry Issue reporting.

## Custom and composite tracers

Implement `Tracer` to send events elsewhere or use `CompositeTracer` to fan out:

```rust
use remi_agentloop::tracing::{CompositeTracer, SentryTracer, StdoutTracer};

let tracer = CompositeTracer::new()
    .add(SentryTracer::new("assistant"))
    .add(StdoutTracer::new());
```

The tracing feature is declared as:

```toml
remi-agentloop = { version = "...", features = ["tracing-sentry"] }
```
