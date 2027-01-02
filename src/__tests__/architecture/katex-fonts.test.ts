// @vitest-environment node
import { readFileSync, readdirSync } from "node:fs";
import { basename, join, relative, resolve } from "node:path";
import { build, loadConfigFromFile, normalizePath } from "vite";
import { describe, expect, it } from "vitest";
import { KatexFontSourceError, keepWoff2Sources } from "../../../vite.katex-fonts";

// KaTeX names each of its fonts in three formats. Every webview Jotra runs in
// and every browser its demo is built for reads woff2, the first one named, so
// the other two would ship and never load.

const ROOT = process.cwd();
const STYLESHEET = resolve(ROOT, "node_modules/katex/dist/katex.min.css");
const PACKAGE_FONTS = resolve(ROOT, "node_modules/katex/dist/fonts");
const BUILD_TIMEOUT = 60_000;

function packagedWoff2(): string[] {
  return readdirSync(PACKAGE_FONTS).filter((name) => name.endsWith(".woff2")).sort();
}

function namedFonts(css: string): string[] {
  return [...css.matchAll(/url\(([^)]+)\)/g)].map((match) => basename(match[1])).sort();
}

/** Every file a build configuration, the app's own unless named, emits for `input`. */
async function emittedFiles(
  input: string,
  config = "vite.config.ts",
): Promise<{ fileName: string; source: Uint8Array | string }[]> {
  const built = await build({
    configFile: join(ROOT, config),
    root: ROOT,
    logLevel: "error",
    // A string replaces the app's page map.
    build: { write: false, rolldownOptions: { input } },
  });
  if (!("output" in built)) throw new Error("the build answered something other than its files");
  return built.output.map((file) => ({
    fileName: file.fileName,
    source: file.type === "asset" ? file.source : file.code,
  }));
}

describe("KaTeX's fonts", () => {
  const original = readFileSync(STYLESHEET, "utf8");

  it("are named as their woff2 files alone", () => {
    expect(packagedWoff2()).toHaveLength(20);
    expect(namedFonts(keepWoff2Sources(original))).toEqual(packagedWoff2());
  });

  it("leave the rest of the stylesheet as the package ships it", () => {
    const withoutSources = (css: string) => css.replace(/src:[^;}]+/g, "src:");
    expect(withoutSources(keepWoff2Sources(original))).toBe(withoutSources(original));
  });

  it("fail the build when one has no woff2 file", () => {
    const css = '@font-face{font-family:KaTeX_New;src:url(fonts/KaTeX_New.ttf) format("truetype")}';
    expect(() => keepWoff2Sources(css)).toThrow(KatexFontSourceError);
  });

  it.each([
    ["the app's build", "vite.config.ts"],
    ["the site's demo", "vite.demo.config.ts"],
  ])(
    "are in %s as woff2 files alone",
    async (_, config) => {
      const emitted = await emittedFiles(STYLESHEET, config);
      const fonts = emitted.map(({ fileName }) => fileName).filter((fileName) => /\.(?:woff2?|ttf)$/.test(fileName));
      expect(fonts).not.toEqual([]);
      expect(fonts.filter((fileName) => !fileName.endsWith(".woff2"))).toEqual([]);
      // A font under Vite's inline limit is in the stylesheet itself.
      const stylesheet = emitted.find(({ fileName }) => fileName.endsWith(".css"));
      expect(String(stylesheet?.source).match(/url\(/g)).toHaveLength(packagedWoff2().length);
    },
    BUILD_TIMEOUT,
  );
});

// A release build serves the preview's diagram runtime out of the frontend's
// assets, and reads it there by name (src-tauri/src/preview/mermaid_copies.rs).
describe("the Mermaid runtime", () => {
  it(
    "is in the app's build once, under a name without a hash, as the vendored file holds it",
    async () => {
      const emitted = await emittedFiles(resolve(ROOT, "src/editor/block-renderer.ts"));
      const runtimes = emitted.filter(({ fileName }) => fileName.includes("mermaid"));
      expect(runtimes.map(({ fileName }) => fileName)).toEqual(["assets/mermaid.min.js"]);
      const vendored = readFileSync(resolve(ROOT, "src-tauri/assets/mermaid/mermaid.min.js"));
      expect(vendored.equals(Buffer.from(runtimes[0].source))).toBe(true);
    },
    BUILD_TIMEOUT,
  );

  it("leaves every other file its hash", async () => {
    const emitted = await emittedFiles(resolve(ROOT, "src/editor/block-renderer.ts"));
    const unhashed = emitted
      .map(({ fileName }) => fileName)
      .filter((fileName) => !/-[\w-]{8}\.\w+$/.test(fileName));
    expect(unhashed).toEqual(["assets/mermaid.min.js"]);
  }, BUILD_TIMEOUT);
});

// The site ships the demo, and its checks and its deploy run only for the paths
// their workflows name.
describe("the site", () => {
  it(
    "is checked and deployed when a file that configures its demo changes",
    async () => {
      const loaded = await loadConfigFromFile(
        { command: "build", mode: "production" },
        join(ROOT, "vite.demo.config.ts"),
        ROOT,
        "silent",
      );
      const files = (loaded?.dependencies ?? []).map((file) => normalizePath(relative(ROOT, file)));
      expect(files).toContain("vite.katex-fonts.ts");

      const workflow = (name: string) => readFileSync(join(ROOT, ".github/workflows", name), "utf8");
      const checked = /^ *(\S+)\) site=true ;;$/m.exec(workflow("ci.yml"))?.[1].split("|");
      const deployed = [...workflow("site.yml").matchAll(/^ {6}- '(.+)'$/gm)].map((match) => match[1]);
      expect(checked).toEqual(expect.arrayContaining(files));
      expect(deployed).toEqual(expect.arrayContaining(files));
    },
    BUILD_TIMEOUT,
  );
});
