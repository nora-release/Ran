# ran

> Save, and it already **ran**.

**ran** is a fast, plugin-driven live dev orchestrator for native polyglot apps (macOS Swift/Xcode + Rust + SwiftPM CLI + custom daemons), inspired by Vite's plugin architecture.

## Why ran?

Native multi-language desktop repos don't have a `pnpm dev` equivalent. Every save tends to trigger a slow full rebuild, clobber `.app` code signatures (resetting macOS TCC permissions like Screen Recording and Accessibility), or hit Apple Silicon's inode code-signature cache (`SIGKILL`).

`ran` solves this with:

- **DAG-based parallel build waves & path routing** — only rebuild what actually changed.
- **Zero-restart Rust runtime hot-swap (`rust-hotswap`)** — builds `dylib` + thin launcher outside `.app` into atomic `gen-<id>/` directories (`ln -s` + `mv -hf`), signs fresh inodes, and cycles only the helper subprocess while your macOS app stays open.
- **TCC-safe incremental Xcode reloads (`xcode-macos`)** — caches your Apple Development signing identity once per session, stops the running app before mutating its bundle, and injects artifact env vars (like `NORA_DEV_RUNTIME_HOST`) on launch.
- **Fast incremental SwiftPM CLI builds (`swift-cli`)** — debug builds with inode-safe staging and shared runtime host symlinking (zero duplicate Cargo builds).
- **Vite-style plugin system** — built-in Rust plugins (`command`, `rust-hotswap`, `xcode-macos`, `swift-cli`) plus language-agnostic **external plugins over stdio JSON-RPC** (`ran-plugin-sdk`, or write a plugin in Swift, TypeScript, Python, or Shell).

## Quick Start (Project-Local Dependency — Recommended)

Like Vite in `devDependencies`, `ran` is designed to be installed **with your project** rather than globally on every developer's machine. Add a small dev crate (e.g. `tools/dev` or `xtask`) in your Cargo workspace:

```toml
# tools/dev/Cargo.toml
[package]
name = "my-dev"
version = "0.1.0"
edition = "2021"

[dependencies]
ran-dev = "0.1" # or git / path dependency
tokio = { version = "1", features = ["rt-multi-thread", "macros"] }
```

```rust
// tools/dev/src/main.rs
use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    ran_dev::App::new()
        // Optionally register project-local Rust plugins just like vite.config.ts:
        // .plugin(MyCustomPlugin)
        .run_cli()
        .await
}
```

Then run via `cargo run -p my-dev` (or wire `make dev` to it):

```bash
# Inspect resolved build waves
cargo run -p my-dev -- graph

# List registered and external plugins
cargo run -p my-dev -- plugins

# Start live dev mode
cargo run -p my-dev

# Run only a subset of targets (transitive dependencies included)
cargo run -p my-dev -- --only cli

# Run initial build once without watching
cargo run -p my-dev -- --once --no-launch
```

## Example `ran.toml`

See [examples/nora/ran.toml](examples/nora/ran.toml) for a complete macOS App + Rust Runtime + Swift CLI configuration.

## Writing an External Plugin

Declare any executable under `[plugins.<name>]` in `ran.toml`:

```toml
[plugins.swift-injection]
command = "python3"
args = ["scripts/ran-plugin-injection.py"]

[targets.ui]
uses = "swift-injection"
watch = ["macos/App/**"]
```

`ran` invokes your plugin with one JSON request line (`hook`: `resolve_config`, `before_build`, `build`, `reload`, `teardown`) on `stdin` and reads one JSON response line (`{ "ok": true, "payload": ... }`) from `stdout`. Rust authors can use the [`ran-plugin-sdk`](crates/ran-plugin-sdk) crate.

## License

MIT
