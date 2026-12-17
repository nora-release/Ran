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

## Install

`ran` is meant to be pinned per project, like any other dev dependency, so everyone on the team and CI run the same version. None of these options needs a Rust toolchain unless you build from source.

### Python projects (PyPI)

```bash
uv add --dev ran-dev       # or: pip install ran-dev
uv run ran
```

The `ran-dev` wheel holds only the prebuilt `ran` binary (macOS arm64 / x64, Linux x64 / arm64 glibc and musl, Windows x64). The version is pinned in `uv.lock` like any other dependency.

### Rust projects (crates.io)

```bash
cargo install ran-dev      # the standalone CLI
```

To use the Rust plugins (`ran-plugin-rust`, `ran-plugin-xcode`, `ran-plugin-swift`), which are compiled in, add the crates to a dev crate in your workspace instead: see the Quick Start below.

### Any project (standalone binary)

For projects that only use `command` targets and external plugins (Node, Java, Go…), install the standalone `ran` on macOS (arm64 / x64) or Linux (x64 / arm64):

```bash
curl -fsSL https://github.com/nora-release/Ran/releases/latest/download/install.sh | sh
```

It installs to `~/.local/bin` (set `RAN_INSTALL_DIR` to change it, `RAN_VERSION=v0.0.1` to pin a release) and checks the download against the release's `SHA256SUMS`. Then describe your services in `ran.toml` and run `ran`, or wire `make dev` to it.

On Windows (x64), download `ran-<version>-x86_64-pc-windows-msvc.zip` from the [latest release](https://github.com/nora-release/Ran/releases/latest), check it against `SHA256SUMS`, and put `ran.exe` on your `PATH`.

The prebuilt binary (from PyPI, `cargo install` or the release) bundles the built-in `command` plugin and the external JSON-RPC plugin host. Rust plugins are compiled in, so they need the project-local setup below.

## Quick Start (Project-Local Dependency — Rust Plugins)

Add `ran-dev` and only the plugins your project uses to a small dev crate (e.g. `tools/dev` or `xtask`) in your Cargo workspace:

```toml
# tools/dev/Cargo.toml
[package]
name = "my-dev"
version = "0.1.0"
edition = "2021"

[dependencies]
ran-dev = "0.0.5"
ran-plugin-rust = "0.0.5"
ran-plugin-xcode = "0.0.5"
ran-plugin-swift = "0.0.5"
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

## Examples

- [examples/polyglot-web](examples/polyglot-web): a web/backend monorepo with Vite, Node, Python and Spring Boot, plus a guide to the patterns it uses. It needs only the prebuilt binary.
- [examples/log-tabs](examples/log-tabs): three fake backends (plain `sh`, no toolchain) to try the log viewer: run `ran` there and switch between their tabs.
- [examples/nora/ran.toml](examples/nora/ran.toml): a complete macOS app + Rust runtime + Swift CLI configuration.

## Long-Running Servers

A `command` target with `run` is supervised: ran starts it, shows its output, restarts it when you press `r` in its tab, and stops it, with everything it started, on Ctrl+C.

By default (`restart = "on-change"`) a change to its watched files rebuilds and restarts it. Servers that reload themselves should keep running instead, so set `restart = "never"`. A change then runs `build` only; the server is started again only if it is no longer running, and pressing `r` in its tab still restarts it.

```toml
# Vite / tsx --watch / uvicorn --reload: ran only supervises; no watch needed.
[targets.web]
uses = "command"
run = "pnpm --filter web dev"
restart = "never"

# Spring Boot devtools: recompile on change, devtools reloads the running JVM.
[targets.api]
uses = "command"
watch = ["servers/api/src/**"]
build = "mvn -q -f servers/api compile"
run = "mvn -f servers/api spring-boot:run"
restart = "never"
```

A failed incremental build leaves the running server untouched.

### Log Viewer

In an interactive terminal, ran opens a full-screen log viewer with a sidebar of tabs on the left. The `all` tab shows every line, each tagged with its target in its own color; the other tabs show one target each, so the output of several servers never mixes. When there are more targets than rows, the sidebar scrolls to keep the selected tab in view; in a terminal narrower than 50 columns the sidebar folds into a one-line header.

| Key | Action |
| --- | --- |
| `←` / `→`, `Tab` / `Shift+Tab`, `0`–`9` | switch tab |
| `↑` / `↓`, `PgUp` / `PgDn`, `Home` / `End` | scroll back; `End` follows new output again |
| `r` | reload: rebuild and restart the target of the current tab, or every target from `all` |
| `o`, `c`, `q` | reopen apps, clear, quit |
| mouse: click a tab, wheel over the sidebar | switch tab |
| mouse: wheel over the logs | scroll back |
| mouse: drag over the logs | select text and copy it to the clipboard |

A dot next to a tab marks new lines since you last looked at it, a red dot an error. If the first build fails, the viewer closes and its latest lines are printed to the terminal. Pass `--no-tui` (or pipe the output) to print logs inline instead. Without the viewer there are no tabs: `f` rebuilds every target, and `o`, `c`, `q` work as above. Dragging over the logs selects only log text, never the sidebar; the view holds still while you drag, and the selection is copied when you let go. After that the logs keep coming in and the selection moves along with its text, until you click, press `Esc` (or any key), scroll or switch tabs (with `pbcopy`, `wl-copy`, `xclip` or `xsel` on the local machine, or OSC 52 over SSH). To use the terminal's own selection instead, hold `Shift` while dragging (`Option` in iTerm2).

### Readiness

`depends_on` waits for a target to be built and started. For a server, give it a `ready` probe so its dependents wait until it actually serves:

```toml
[targets.api]
uses = "command"
run = "mvn -f servers/api spring-boot:run"
ready = { http = "http://localhost:8080/actuator/health", timeout_ms = 120000 }

[targets.db]
uses = "command"
run = "docker compose up postgres"
ready = { tcp = "127.0.0.1:5432" }

[targets.worker]
uses = "command"
run = "uv run python -m worker"
ready = { log = "Application startup complete" }

[targets.web]
uses = "command"
depends_on = ["api", "db"]
run = "pnpm --filter web dev"
restart = "never"
```

Each probe sets exactly one of:

- `http`: an `http://` URL that answers `GET` with a 2xx status
- `tcp`: a `host:port` that accepts connections
- `log`: text that appears in the target's output

`timeout_ms` (default 60000) bounds the wait and `interval_ms` (default 250) spaces the attempts. When the probe times out, or the process exits before it passes, the target fails and its dependents are not started. A manual reload or a watched change runs the probe again.

### Shell and Platforms

`build` and `run` scripts run in `/bin/sh -c` on macOS and Linux and in `cmd /D /S /C` on Windows. Scripts are passed to `cmd` exactly as written, quotes included. To use another shell, set it once for the whole config: the program and its arguments, with the script appended last.

```toml
[dev]
shell = ["pwsh", "-NoProfile", "-Command"]   # or ["bash", "-c"]
```

Each command runs in a process group of its own on Unix, or a Job Object on Windows. Stopping a target, reloading it with `r`, or quitting ran (Ctrl+C, closing the terminal, `SIGTERM`/`SIGHUP`) stops everything the command started, not just the shell in front of it. On Windows, the Job Object also takes the processes down if ran itself is killed.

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

## Releasing

Versions are bumped with [bumpr](https://github.com/elonehoo/bumpr) (`cargo install --git https://github.com/elonehoo/bumpr --locked`):

```bash
bumpr patch --dry-run       # preview: Cargo.toml, Cargo.lock and the README versions
make release                # checks, asks which version, then commits, tags v<version> and pushes
make release VERSION=patch  # skip the question: patch, minor, major or an exact version like 0.1.0
```

`make release` runs fmt, clippy and the tests first, and only releases from a clean `main` that matches `origin/main`.

The pushed tag triggers `.github/workflows/release.yml`, which builds the binaries and publishes them to GitHub Releases, PyPI (`ran-dev`) and crates.io.

## License

MIT
