import { describe, expect, it } from "vitest";
import { readFileSync, readdirSync } from "node:fs";
import { join, resolve } from "node:path";

// A coloured stripe down one side of a bar, card, toast or list item is not
// how this app shows a status: an icon, a label or a value does (StatusIcon).
// A quote's neutral rule is the one edge that stays.

const SRC = resolve(process.cwd(), "src");
const NEUTRAL = /var\(--jotra-border(-soft)?\)/;
const ONE_SIDE = /(?:^|[;{\s])(border-(?:left|right|inline-start|inline-end))\s*:\s*([^;}]+)/g;
const INSET_SIDE = /box-shadow\s*:\s*([^;}]*inset\s+-?\d+px\s+0[^;}]*)/g;

const stylesheets = (readdirSync(SRC, { recursive: true }) as string[]).filter((file) => file.endsWith(".css"));

function colouredEdges(css: string): string[] {
  const plain = css.replace(/\/\*[\s\S]*?\*\//g, "");
  const found: string[] = [];
  for (const [, property, value] of plain.matchAll(ONE_SIDE)) {
    const width = /(\d+(?:\.\d+)?)px/.exec(value);
    if (width && Number(width[1]) >= 2 && !NEUTRAL.test(value)) found.push(`${property}: ${value.trim()}`);
  }
  for (const [, value] of plain.matchAll(INSET_SIDE)) {
    const width = /inset\s+-?(\d+)px/.exec(value);
    if (width && Number(width[1]) >= 2 && !NEUTRAL.test(value)) found.push(`box-shadow: ${value.trim()}`);
  }
  return found;
}

describe("one-sided edges", () => {
  it("finds a coloured one when there is one", () => {
    expect(colouredEdges(".a { border-left: 3px solid var(--jotra-status-error); }")).toHaveLength(1);
    expect(colouredEdges(".a { box-shadow: inset 4px 0 var(--jotra-accent); }")).toHaveLength(1);
    expect(colouredEdges(".a { border-left: 2px solid var(--jotra-border); }")).toHaveLength(0);
  });

  it("carry no colour in any sheet of the app", () => {
    expect(stylesheets.length).toBeGreaterThan(20);
    const found = stylesheets.flatMap((file) =>
      colouredEdges(readFileSync(join(SRC, file), "utf8")).map((edge) => `${file}: ${edge}`),
    );
    expect(found).toEqual([]);
  });

  it("are not drawn with a pseudo-element on a toast or a file bar", () => {
    for (const file of ["components/Notifications/Toast.css", "components/Editor/EditorBar.css"]) {
      expect(readFileSync(join(SRC, file), "utf8"), file).not.toMatch(/::(before|after)/);
    }
  });
});
