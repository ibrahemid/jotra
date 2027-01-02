import type { Plugin } from "vite";

/** A font in KaTeX's stylesheet that names no woff2 file. */
export class KatexFontSourceError extends Error {
  constructor(sources: string) {
    super(`KaTeX's stylesheet names a font with no woff2 file: ${sources}`);
    this.name = "KatexFontSourceError";
  }
}

const STYLESHEET = /\/katex\/dist\/katex\.min\.css(?:\?|$)/;
const FONT_SOURCES = /(?<=[{;]src:)[^;}]+/g;
const WOFF2_SOURCE = /url\([^()]+\.woff2\) format\("woff2"\)/;

/**
 * KaTeX's stylesheet with the woff2 file of each font as its only source.
 *
 * @throws KatexFontSourceError when a font has no woff2 file.
 */
export function keepWoff2Sources(css: string): string {
  return css.replace(FONT_SOURCES, (sources) => {
    const woff2 = WOFF2_SOURCE.exec(sources)?.[0];
    if (woff2 === undefined) throw new KatexFontSourceError(sources);
    return woff2;
  });
}

/** Keeps KaTeX's .woff and .ttf files, which no webview Jotra runs in loads, out of the build. */
export function katexWoff2Fonts(): Plugin {
  return {
    name: "jotra:katex-woff2-fonts",
    enforce: "pre",
    transform: {
      filter: { id: STYLESHEET },
      handler: (css) => ({ code: keepWoff2Sources(css), map: null }),
    },
  };
}
