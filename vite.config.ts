import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
import tailwindcss from "@tailwindcss/vite";

export default defineConfig({
  plugins: [react(), tailwindcss()],
  build: {
    rollupOptions: {
      input: {
        main: "index.html",
        cursor: "cursor.html",
      },
    },
  },
  server: {
    port: 1420,
    strictPort: true,
  },
});
