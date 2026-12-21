import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";

export default defineConfig({
  plugins: [react()],
  server: {
    proxy: { "/api": process.env.BERTHD_URL ?? "http://127.0.0.1:7070" },
  },
  build: { outDir: "dist", emptyOutDir: true },
});
