/// <reference types="vitest" />
import { fileURLToPath } from "node:url";
import { defineConfig } from "vite";
import solidPlugin from "vite-plugin-solid";
import { katexWoff2Fonts } from "./vite.katex-fonts.ts";

const host = process.env.TAURI_DEV_HOST;
const devPort = Number(process.env.JOTRA_DEV_PORT) || 1420;

const SHARED_EXCLUDE = ["**/node_modules/**", "**/dist/**", "**/.claude/**", "**/.status/**", "site/**"];
// Files that mount a component or an editor view, wherever they live.
const MOUNT_TESTS = [
  "src/__tests__/components/**/*.{test,spec}.{ts,tsx}",
  "src/__tests__/editor/**/*.{test,spec}.{ts,tsx}",
  "src/__tests__/integration/**/*.{test,spec}.{ts,tsx}",
  "src/components/**/__tests__/**/*.{test,spec}.{ts,tsx}",
];

// A release build serves the preview's diagrams this file, found by its name
// (src-tauri/src/preview/mermaid_copies.rs).
const MERMAID_RUNTIME = /\/mermaid\/dist\/mermaid\.min\.js$/;

export default defineConfig({
  plugins: [solidPlugin(), katexWoff2Fonts()],
  clearScreen: false,
  // Pinned to the webviews Jotra ships against: tauri.conf.json sets
  // minimumSystemVersion 12.0, whose WKWebView predates Vite's default
  // baseline target.
  build: {
    target: ["es2020", "edge88", "firefox78", "chrome87", "safari14"],
    // The polyfill preloads with fetch(), which the app CSP's connect-src refuses.
    modulePreload: { polyfill: false },
    // The quick capture window loads a page of its own (ADR-055).
    rolldownOptions: {
      input: {
        main: fileURLToPath(new URL("./index.html", import.meta.url)),
        capture: fileURLToPath(new URL("./capture.html", import.meta.url)),
      },
      output: {
        assetFileNames: ({ originalFileNames }) =>
          originalFileNames.some((file) => MERMAID_RUNTIME.test(file))
            ? "assets/mermaid.min.js"
            : "assets/[name]-[hash].[ext]",
      },
    },
  },
  server: {
    port: devPort,
    strictPort: true,
    host: host || false,
    hmr: host ? { protocol: "ws", host, port: devPort + 1 } : undefined,
  },
  test: {
    environment: "jsdom",
    globals: true,
    setupFiles: ["./src/test-setup.ts"],
    exclude: SHARED_EXCLUDE,
    projects: [
      {
        extends: true,
        test: {
          name: "unit",
          exclude: [...SHARED_EXCLUDE, ...MOUNT_TESTS],
        },
      },
      {
        // Mounting a component or an editor view can take longer than the 5s
        // default when the machine is busy; only these files get the longer
        // budget.
        extends: true,
        test: {
          name: "mount",
          include: MOUNT_TESTS,
          testTimeout: 15_000,
        },
      },
    ],
  },
});
