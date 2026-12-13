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

Use `wish-core = { path = "../wish-core" }` with adjacent checkouts. The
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
