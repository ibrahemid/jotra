import { describe, it, expect } from "vitest";
import { foldName } from "../../lib/fold-name";

describe("foldName", () => {
  it("folds the composed and the decomposed spelling of a name to one", () => {
    for (const name of [
      "\u00c5ngstr\u00f6m.md",
      "\ud68c\uc758\ub85d.md",
      "\u0622\u062e\u0631 \u0623\u062d\u0645\u062f.md",
    ]) {
      expect(name.normalize("NFD")).not.toBe(name);
      expect(foldName(name.normalize("NFD"))).toBe(foldName(name));
    }
  });

  it("ignores case past ASCII", () => {
    expect(foldName("README.md")).toBe("readme.md");
    expect(foldName("\u00c9MILE")).toBe(foldName("e\u0301mile"));
    expect(foldName("\u041f\u0420\u0418\u0412\u0415\u0422")).toBe("\u043f\u0440\u0438\u0432\u0435\u0442");
  });

  it("keeps an accented letter apart from its base letter", () => {
    expect(foldName("caf\u00e9")).not.toBe(foldName("cafe"));
  });
});
