# Wish Core

Embeddable Rust agent runtime. **This library does not install a server.** For the
`wish` command, Web UI, HTTP/SSE API, installation and historical releases see
[Wish App](https://github.com/WindustH/wish-app).

From this checkout, without any other Wish repository or provider credentials:

```sh
cargo run --locked --example offline
cargo test --locked --workspace
```

[The offline adapter](examples/offline.rs) runs a model → tool → model loop,
closes SQLite, then reopens the session and checks the stored answer. It uses no
network. Cargo needs the dependencies cached to build with `--offline`.

## Embed

Install with `cargo add wish-core --git https://github.com/WindustH/wish-core.git --rev <commit>`. The
`wish-protocol` crate is included here and re-exported as `wish_core::protocol`.
It contains request/response types, codecs, and protocol helpers, not an HTTP
client. Implement `executor::model::ModelCaller` and `contract::ToolExecutor`
for your own provider and tools. Register their schemas in `session::SessionConfig`.

* Create or load a `session::Session` with `storage::Storage`; use one owner per ID.
* Enqueue inputs with `Session::create_sender`, observe progress with `executor::run`
  and read committed data through `Session::reader`. Use Tokio's blocking pool
  for synchronous storage work on latency-sensitive paths.
* Cancel through `executor::ExecutionControl` and await the run. Do not retry a
  dropped tool future as if it had no external effects.
* A host may atomically settle a run with its own `storage::RunProjection`.
  The host owns delivery policy; the database checks sequence and revision.
  Session type names and the schema are persistence contracts, not Rust paths.

The library does not depend on Wish App, HTTP routing, Web assets, SSH, PTYs,
MCP services, Chromium, a product catalog or built-in tool implementations.
Applications own credentials, transport, permission checks, migrations from
historical application formats, and presentation. The Rust API is pre-1.0; pin
an exact revision when integrating.

## Host-controlled context

`executor::run` does not summarize, trim or retry an oversized context, **even if a
loaded session contains legacy compaction budgets**. Rust integrations formerly
using `executor::compaction` must supply a policy. Existing storage, budget fields,
call purposes, generation cursors and history records are still supported. Wish
App owns that policy; other hosts need not implement it.

For example, retain the pinned prefix and up to 20 recent complete replay units:

```rust
use wish_core::session::{CommitMode, Session};

fn window(session: &mut Session) -> Result<(), Box<dyn std::error::Error>> {
    let snapshot = session.snapshot()?;
    let cuts = snapshot.context().replay_boundaries()?; // includes zero and the end
    let fixed = snapshot.fixed_prefix_len();
    let start = cuts[cuts.len().saturating_sub(21)];
    if start <= fixed { return Ok(()); }
    let mut candidate = snapshot.slice(0..fixed)?;
    candidate.extend(start..snapshot.entries().len())?;
    candidate.validate()?;
    // In a provider integration, also validate candidate.request() with the renderer.
    session.commit_context(candidate, CommitMode::Exact)?;
    Ok(())
}
```

* A snapshot reads the committed entries once. It owns the projection without
  holding a session borrow or SQLite transaction. Views share message bodies;
  `push` inserts an inline message, `extend` uses original coordinates. Request
  materialization is a separate cost. A request-only instruction is not an entry.
* `SessionSender::snapshot` excludes an unfinished tool turn. In-flight captures
  and `Session::project` selections are read-only. Publication requires the same
  owner, active generation, settings and original prefix. `AppendOnly` additionally
  allows a new suffix and preserves it. Neither mode consumes the input queue.
  A conflict requires a new snapshot; sealed generations and history remain intact.
* For independent inference use `executor::model::stateless::{measure, call_once}`
  or `execute_model` with a bounded continuation budget. See the [second-model
  example](tests/host_policy.rs). A side request does not run tools or mutate the
  session. The host chooses which result, if any, to publish.
* For a custom loop, `executor::Steps` separates input collection from one model
  call or tool batch. `StepOutcome::ContextRejected` is already recorded; decide
  whether to replace context and resume. `Companion` permits side work without
  abandoning the primary action. Never cancel by dropping a running step.

Run `cargo run --release --example context_cost -- 1000 10000 100000` for a local
comparison of capture, full requests, 100 simultaneous candidate views and commit.
