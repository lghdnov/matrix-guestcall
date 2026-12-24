import { defineConfig } from 'vitest/config';
import react from '@vitejs/plugin-react';

export default defineConfig({
  plugins: [react()],
  // Emit relative asset URLs (Element Call forbids absolute /assets paths);
  // index.html pins them to the origin root with <base href="/">.
  base: './',
  build: {
    // Element Call's CSS and asset references expect real files: never inline
    // emitted assets as data URLs.
    assetsInlineLimit: 0,
  },
  server: {
    proxy: {
      '/api': {
        target: 'http://localhost:8080',
        changeOrigin: true,
      },
    },
  },
  test: {
    environment: 'node',
  },
});
