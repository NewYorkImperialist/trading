import { defineConfig } from "vite";
import { svelte } from "@sveltejs/vite-plugin-svelte";
import { resolve } from "node:path";

// Two pages: the terminal (/) for the main monitor and the aux view (/aux) for a second monitor.
export default defineConfig({
  plugins: [svelte()],
  build: {
    rollupOptions: { input: { main: resolve(__dirname, "index.html"), aux: resolve(__dirname, "aux.html") } },
  },
});
