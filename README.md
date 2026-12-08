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

## Quick Start

```bash
# Install from source
cargo install --path crates/ran-cli

# Create a starter ran.toml
ran init

# Inspect resolved build waves
ran graph

# List built-in and configured plugins
ran plugins

# Start live dev mode
ran

# Run only a subset of targets (transitive dependencies included)
ran --only cli

# Run initial build once without watching
ran --once --no-launch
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
