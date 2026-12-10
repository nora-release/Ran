// Edit this file while `ran` runs: Vite hot-reloads it, and ran leaves Vite alone.
const status = document.querySelector("#status");
const res = await fetch("/api/status");
status.textContent = JSON.stringify(await res.json(), null, 2);
