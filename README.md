# ran

> Save, and it already **ran**.

**ran** is a fast, Vite-inspired live dev orchestrator for native polyglot apps.

Like Vite, **`ran` core stays language-agnostic** — it ships only the DAG scheduler, FSEvents watcher, debounced rebuild queue, process supervisor, Vite-style console UI, plugin contract (`DevPlugin` + stdio JSON-RPC), and the minimal `command` plugin. Ecosystem toolchains are **opt-in plugin crates** composed right in your project's dev entrypoint.

## Architecture

- **Core crates**
  - `ran-core` — config (`ran.toml`), DAG parallel waves, watcher, process supervisor, `DevPlugin` trait, external JSON-RPC plugin host, and `CommandPlugin`
  - `ran-dev` — embeddable `App` builder + CLI (zero ecosystem plugins bundled)
  - `ran-plugin-sdk` — lightweight stdio JSON-RPC SDK for external plugins in any language
- **Official plugin crates** (opt-in, zero forced dependencies)
  - `ran-plugin-rust` (`plugins/rust`) — Cargo dylib + launcher atomic `gen-<id>/` hot-swap without restarting the host app
  - `ran-plugin-xcode` (`plugins/xcode`) — incremental macOS `xcodebuild`, cached Apple Development signing, TCC-safe app restart, env injection
  - `ran-plugin-swift` (`plugins/swift`) — incremental SwiftPM CLI builds with inode-safe staging and shared runtime symlink

## Quick Start (Project-Local Dependency — Recommended)

Add `ran-dev` and only the plugins your project uses to a small dev crate (e.g. `tools/dev` or `xtask`) in your Cargo workspace:

```toml
# tools/dev/Cargo.toml
[package]
name = "my-dev"
version = "0.1.0"
edition = "2021"

[dependencies]
ran-dev = { git = "https://github.com/nora-release/Ran.git" }
ran-plugin-rust = { git = "https://github.com/nora-release/Ran.git" }
ran-plugin-xcode = { git = "https://github.com/nora-release/Ran.git" }
ran-plugin-swift = { git = "https://github.com/nora-release/Ran.git" }
tokio = { version = "1", features = ["rt-multi-thread", "macros"] }
```

Compose plugins in `tools/dev/src/main.rs` just like `vite.config.ts`:

```rust
use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    ran_dev::App::new()
        .plugin(ran_plugin_rust::rust_hotswap())
        .plugin(ran_plugin_xcode::xcode_macos())
        .plugin(ran_plugin_swift::swift_cli())
        // Add project-private plugins directly in Rust:
        // .plugin(MyProjectPlugin)
        .run_cli()
        .await
}
```

Then run via `cargo run -p my-dev` (or wire `make dev` to it):

```bash
cargo run -p my-dev -- plugins
cargo run -p my-dev -- graph
cargo run -p my-dev
cargo run -p my-dev -- --only cli
cargo run -p my-dev -- --once --no-launch
cargo run -p my-dev -- -v
```

## Example `ran.toml`

See [examples/nora/ran.toml](examples/nora/ran.toml) for a complete macOS App + Rust Runtime + Swift CLI configuration.

## Long-Running Servers

A `command` target with `run` is supervised: ran starts it, shows its output, restarts it from its hotkey, and stops it, with everything it started, on Ctrl+C.

By default (`restart = "on-change"`) a change to its watched files rebuilds and restarts it. Servers that reload themselves should keep running instead, so set `restart = "never"`. A change then runs `build` only; the server is started again only if it is no longer running, and its hotkey still restarts it.

```toml
# Vite / tsx --watch / uvicorn --reload: ran only supervises; no watch needed.
[targets.web]
uses = "command"
run = "pnpm --filter web dev"
restart = "never"
hotkey = "w"

# Spring Boot devtools: recompile on change, devtools reloads the running JVM.
[targets.api]
uses = "command"
watch = ["servers/api/src/**"]
build = "mvn -q -f servers/api compile"
run = "mvn -f servers/api spring-boot:run"
restart = "never"
hotkey = "a"
```

A failed incremental build leaves the running server untouched.

## Writing an External Plugin (Any Language)

Declare any executable under `[plugins.<name>]` in `ran.toml`:

```toml
[plugins.swift-injection]
command = "python3"
args = ["scripts/ran-plugin-injection.py"]

[targets.ui]
uses = "swift-injection"
watch = ["macos/App/**"]
```

`ran` invokes your plugin with one JSON request line (`hook`: `resolve_config`, `before_build`, `build`, `reload`, `teardown`) on `stdin` and reads one JSON response line (`{ "ok": true, "payload": ... }`) from `stdout`.

## License

MIT
