# ran-dev

**ran** is a live dev orchestrator for polyglot monorepos. It starts your services in
dependency order, waits until each one is ready, rebuilds what changed when you save,
and stops everything when you press Ctrl+C.

This package installs the prebuilt `ran` binary, so you don't need a Rust toolchain.
Pin it per project, like any other dev dependency:

```bash
uv add --dev ran-dev      # or: pip install ran-dev
uv run ran                # reads ran.toml in this directory or a parent
```

```toml
# ran.toml
version = 1

[targets.api]
uses = "command"
run = "uv run uvicorn app:app --reload --port 8000"
restart = "never"                                  # uvicorn reloads itself
ready = { http = "http://127.0.0.1:8000/health" }

[targets.worker]
uses = "command"
depends_on = ["api"]                               # starts once the API is ready
run = "uv run python -m worker"
```

Documentation, examples and other install methods:
https://github.com/nora-release/Ran
