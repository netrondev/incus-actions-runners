import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

// The build goes to dist/, which the Rust binary embeds. Fixed names keep its diffs readable;
// fonts stay files because the page's CSP has no data: fonts.
export default defineConfig({
  plugins: [react()],
  build: {
    assetsInlineLimit: 0,
    rollupOptions: { output: { entryFileNames: "assets/[name].js", chunkFileNames: "assets/[name].js", assetFileNames: "assets/[name][extname]" } },
  },
  server: { proxy: { "/api": { target: "http://127.0.0.1:7070", changeOrigin: true } } },
});
