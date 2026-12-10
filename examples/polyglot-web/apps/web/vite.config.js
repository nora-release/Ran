import { defineConfig } from "vite";

// /api goes to the Node gateway that ran starts before this app.
export default defineConfig({
  server: {
    proxy: { "/api": "http://127.0.0.1:3000" },
  },
});
