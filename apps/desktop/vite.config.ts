import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";
import { fileURLToPath } from "node:url";

const desktopRoot = fileURLToPath(new URL(".", import.meta.url));
const voiceLockGuideRoot = fileURLToPath(new URL("../../docs/", import.meta.url));

export default defineConfig({
  plugins: [react()],
  clearScreen: false,
  server: {
    strictPort: true,
    host: "127.0.0.1",
    port: 1420,
    // Preserve normal desktop-package serving while permitting only the
    // checked-in offline guide outside the package. fileURLToPath also keeps
    // Windows drive letters and percent-escaped paths valid.
    fs: { allow: [desktopRoot, voiceLockGuideRoot] },
  },
  envPrefix: ["VITE_", "TAURI_ENV_*"],
  build: {
    target: "safari13",
    minify: process.env.TAURI_ENV_DEBUG ? false : "oxc",
    sourcemap: Boolean(process.env.TAURI_ENV_DEBUG),
  },
});
