# Using ran in a web/backend monorepo

This example runs a polyglot monorepo with one command: two Vite apps, a Node gateway, a Python worker and a Spring Boot API. It uses only the prebuilt `ran` binary and [`ran.toml`](ran.toml); no Rust toolchain is needed.

```
apps/web, apps/admin   Vite dev servers (5173, 5174), /api proxied to the gateway
services/gateway       Node, `node --watch` (3000)
services/worker        Python, `uvicorn --reload` (8000)
servers/api            Spring Boot + devtools (8080)
```

## Run it

You need `ran` (see [Install a Prebuilt Binary](../../README.md#install-a-prebuilt-binary-no-rust-toolchain)), plus Node 20+ with pnpm, uv, and JDK 17+ with Maven.

```bash
cd examples/polyglot-web
make dev        # or: ran
```

ran starts the targets in dependency order, waiting for each one's readiness probe before starting the targets that depend on it:

```
  RAN  v0.1.0  building api · deps · worker-deps · worker · gateway · web · admin...

  ➜  deps       ready  1.2s
  ➜  worker-deps  ready  0.4s
  ➜  worker     running · pid 4120 · ready in 1.4s  1.4s
  ➜  api        running · pid 4118 · ready in 9.7s  14.1s
  ➜  gateway    running · pid 4290 · ready in 0.2s  0.2s
  ➜  web        running · pid 4302 · ready in 0.6s  0.6s
  ➜  admin      running · pid 4303 · ready in 0.6s  0.6s

  ready  in 15.0s
  keys  a api  ·  p worker  ·  g gateway  ·  w web  ·  d admin  ·  f full  ·  o reopen  ·  c clear  ·  q quit
```

Open http://127.0.0.1:5173: the page shows the gateway's view of the API and the worker. Then try:

| Edit | What happens |
|---|---|
| `apps/web/main.js` | Vite hot-reloads the page; ran does nothing |
| `services/worker/app.py` | uvicorn reloads itself; ran does nothing |
| `services/gateway/src/index.js` | `node --watch` restarts the gateway; ran does nothing |
| `servers/api/src/main/java/.../HelloController.java` | ran runs `mvn compile`; devtools restarts the app inside the running JVM |
| `apps/*/package.json` | ran runs `pnpm install` again |
| `services/worker/pyproject.toml` | ran runs `uv sync`; the worker keeps running and imports the new packages on its next reload |
| key `a`, `p`, `g`, `w`, `d` | restarts that service |
| Ctrl+C | stops every service and everything each one started |

## Patterns

Each kind of service maps to a few lines of `ran.toml`.

**A server with its own hot reload** (Vite, `next dev`, `tsx --watch`, `node --watch`, `uvicorn --reload`, `air`): ran supervises it, and the server handles file changes itself.

```toml
[targets.web]
uses = "command"
run = "pnpm --filter web dev"
restart = "never"                         # never restart it because files changed
ready = { http = "http://127.0.0.1:5173/" }
hotkey = "w"
```

**A compiled server that reloads compiled output** (Spring Boot devtools, Quarkus, a Go/Rust binary under a file-watching runner): ran recompiles on change, and the running process picks up the result.

```toml
[targets.api]
uses = "command"
cwd = "servers/api"
watch = ["servers/api/src/main/**"]
build = "mvn -q compile"
run = "mvn -q spring-boot:run"
restart = "never"
ready = { http = "http://127.0.0.1:8080/actuator/health", timeout_ms = 180000 }
```

**A server that must be rebuilt and restarted**: leave out `restart` (it defaults to `on-change`), and a watched change runs `build`, then restarts `run`.

**A one-shot step** (installing dependencies, generating code): `build` with `reload = "none"`; other targets list it in `depends_on`. Give it `watch` on its manifest so it runs again when that changes:

```toml
[targets.worker-deps]
uses = "command"
cwd = "services/worker"
watch = ["services/worker/pyproject.toml"]
build = "uv sync"
reload = "none"
```

**Readiness**: pick the probe that matches what the service exposes:
- `http`: a health URL
- `tcp`: a port, for databases or gRPC
- `log`: a startup line, for workers without a port

## Troubleshooting

- **"port already in use" after a crash of an older tool**: ran stops each service's whole process tree, but something started outside ran can still hold the port. Find it with `lsof -iTCP:5173 -sTCP:LISTEN` (macOS/Linux) or `netstat -ano | findstr :5173` (Windows).
- **A target fails with `not ready after …`**: the probe never passed. Check the URL or port against the service's own output in the console. Raise `timeout_ms` for a slow first start, such as Maven downloading dependencies.
- **A target fails with `the process exited before … was ready`**: the service crashed during startup. Its output just above the error says why.
- **Windows**: scripts run in `cmd` by default. Set `[dev] shell = ["pwsh", "-NoProfile", "-Command"]` to use PowerShell. Commands like `pnpm --filter web dev`, `mvn …` and `uv run …` work unchanged in either shell.
