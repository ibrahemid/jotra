import { describe, it, expect } from "vitest";
import { generateCorpusText, RARE_WORD } from "./fixtures/editor-corpus";

describe("the generated one-line JSON", () => {
  it("holds the rare word about every 100,000 characters, on its one line", () => {
    const size = 5 * 1024 * 1024;
    const text = generateCorpusText({ name: "single-line-5MiB.json", kind: "single-line-json", size });
    const at: number[] = [];
    for (let i = text.indexOf(RARE_WORD); i !== -1; i = text.indexOf(RARE_WORD, i + RARE_WORD.length)) at.push(i);
    expect(text.includes("\n")).toBe(false);
    expect(at.length).toBe(Math.floor(size / 100_000));
    expect(at[0]).toBeGreaterThanOrEqual(100_000);
    expect(at[at.length - 1]).toBeGreaterThan(size - 2 * 100_000);
  });
});
