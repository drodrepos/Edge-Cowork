import { fileURLToPath, URL } from "node:url";
import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";

// Tauri serves the frontend from a fixed port in dev and expects a static
// build in `dist/` for release.
export default defineConfig({
  plugins: [react()],
  resolve: {
    alias: {
      "@": fileURLToPath(new URL("./src", import.meta.url)),
      // The library's own browser build, in the window and in tests alike,
      // so what the tests exercise is what ships.
      exceljs: fileURLToPath(
        new URL("./node_modules/exceljs/dist/exceljs.min.js", import.meta.url),
      ),
    },
  },
  clearScreen: false,
  server: {
    port: 1420,
    strictPort: true,
    watch: { ignored: ["**/src-tauri/**", "**/target/**"] },
  },
  build: {
    target: "safari15",
    sourcemap: true,
    rollupOptions: {
      input: {
        main: fileURLToPath(new URL("./index.html", import.meta.url)),
        docengine: fileURLToPath(new URL("./docengine.html", import.meta.url)),
        help: fileURLToPath(new URL("./help.html", import.meta.url)),
      },
    },
  },
});
