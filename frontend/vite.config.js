/// <reference types="vitest" />
import { defineConfig } from 'vite';
import react from '@vitejs/plugin-react';

// https://vite.dev/config/
export default defineConfig({
  plugins: [react()],
  // Use relative asset URLs so the built app loads its local JS/CSS correctly
  // regardless of which path the server serves it from — and never links a CDN.
  // This is what makes the served application work fully offline.
  base: './',
  // Clean the output directory before each build. The output directory itself
  // is set via the `build`/`preview` npm scripts (this Vite build otherwise
  // defaults to `dist/`).
  emptyOutDir: true,
  // noVNC (the desktop viewer) uses top-level `await`, so the build target has to be one
  // that supports it: transpiling it away is not possible. The app is served to the
  // operator's own browser on the same machine, where these baselines are long met.
  build: {
    target: 'es2022',
    rollupOptions: {
      output: {
        // Split the vendors the app loads on every path out of the entry chunk: react itself,
        // the markdown stack every conversation row renders through, and Prism's grammars the
        // code viewer uses. The entry then carries the app, and a dependency bump only
        // invalidates the vendor chunk it touched.
        //
        // noVNC and xterm are deliberately left to Rollup: the desktop and console views
        // `import()` them, so their own dynamic chunks already keep them off the first load.
        manualChunks(id) {
          if (!id.includes('node_modules')) return undefined;
          if (id.includes('/@novnc/') || id.includes('/@xterm/')) return undefined;
          if (/node_modules\/(react|react-dom|scheduler)\//.test(id)) return 'react-vendor';
          if (/node_modules\/(react-syntax-highlighter|refractor|prismjs)\//.test(id)) return 'syntax-vendor';
          return 'vendor';
        },
      },
    },
  },
  // …and the dev-time dependency optimizer needs the same target for the same reason.
  optimizeDeps: { esbuildOptions: { target: 'es2022' } },
  // Vitest configuration (read by `npm test`). The DOM environment lets us
  // render the React tree and assert on its behavior — the frontend system
  // tests that make sure the app works as intended.
  test: {
    environment: 'happy-dom',
    globals: true,
    setupFiles: './tests/setup.ts',
    include: ['tests/**/*.test.{js,jsx}'],
  },
});
