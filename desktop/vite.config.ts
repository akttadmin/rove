import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";

// Tauri serves the built files from disk; the dev server is only for `tauri dev`
// and for browser previews of the UI.
export default defineConfig({
  plugins: [react()],
  clearScreen: false,
  server: { port: 1420, strictPort: true },
  envPrefix: ["VITE_", "TAURI_ENV_"],
  build: {
    target: "safari16",
    outDir: "dist",
    chunkSizeWarningLimit: 4096,
    sourcemap: false,
  },
});
