// The gateway the Vite apps proxy /api to. It aggregates the Java API and the Python
// worker. `node --watch` restarts it when this file changes.
import { createServer } from "node:http";

const API = "http://127.0.0.1:8080";
const WORKER = "http://127.0.0.1:8000";

async function fetchJson(url) {
  try {
    const res = await fetch(url);
    return await res.json();
  } catch (error) {
    return { error: String(error) };
  }
}

const server = createServer(async (req, res) => {
  if (req.url === "/health") {
    res.writeHead(200, { "content-type": "text/plain" }).end("ok");
    return;
  }
  if (req.url === "/api/status") {
    const [api, worker] = await Promise.all([
      fetchJson(`${API}/hello`),
      fetchJson(`${WORKER}/jobs`),
    ]);
    res.writeHead(200, { "content-type": "application/json" });
    res.end(JSON.stringify({ gateway: "ok", api, worker }));
    return;
  }
  res.writeHead(404).end();
});

server.listen(3000, "127.0.0.1", () => console.log("gateway listening on :3000"));
