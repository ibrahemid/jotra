import { describe, expect, it } from "vitest";
import { EditorState } from "@codemirror/state";
import { ensureSyntaxTree } from "@codemirror/language";
import { markdown, markdownLanguage } from "@codemirror/lang-markdown";
import { definedAddress, headingAnchor, headingAt } from "../../lib/open-target";

function note(doc: string): EditorState {
  const state = EditorState.create({ doc, extensions: [markdown({ base: markdownLanguage })] });
  ensureSyntaxTree(state, doc.length, 30_000);
  // The finished parse reaches the state with the next transaction.
  return state.update({}).state;
}

describe("definedAddress", () => {
  const address = (doc: string, label: string) => definedAddress(note(doc), label);

  it("finds the address a label is defined with, whatever its case and spacing", () => {
    const doc = "text\n\n[Home Page]: https://example.com/home\n";
    for (const label of ["Home Page", "home page", "HOME PAGE", " Home  Page ", "home\npage"]) {
      expect(address(doc, label)).toBe("https://example.com/home");
    }
  });

  it("reads one in angle brackets, with a title, or on the line below", () => {
    expect(address("[a]: <./my file.md>\n", "a")).toBe("./my file.md");
    expect(address('[a]: https://example.com/a "Title"\n', "a")).toBe("https://example.com/a");
    expect(address("[a]:\n  https://example.com/a\n", "a")).toBe("https://example.com/a");
  });

  it("finds one in a quote and in a list", () => {
    expect(address("> text\n>\n> [a]: https://example.com/a\n", "a")).toBe("https://example.com/a");
    expect(address("- text\n\n  [a]: https://example.com/a\n", "a")).toBe("https://example.com/a");
  });

  it("takes the first of two", () => {
    expect(address("[a]: https://example.com/1\n\n[a]: https://example.com/2\n", "a")).toBe(
      "https://example.com/1",
    );
  });

  it("knows none for a label with no definition, or with one in code", () => {
    expect(address("[a]: https://example.com/a\n", "b")).toBeNull();
    expect(address("```\n[a]: https://example.com/a\n```\n", "a")).toBeNull();
    expect(address("[a]: https://example.com/a\n", " ")).toBeNull();
  });

  it("follows an edit", () => {
    const before = note("[a]: https://example.com/a\n");
    expect(definedAddress(before, "a")).toBe("https://example.com/a");
    const after = before.update({ changes: { from: 0, to: 2, insert: "[b" } }).state;
    expect(definedAddress(after, "a")).toBeNull();
    expect(definedAddress(after, "b")).toBe("https://example.com/a");
  });
});

// The shape `heading_slug` gives a heading in jotra-core, which
// `[[Note#Heading]]` is matched by.
describe("headingAnchor", () => {
  it.each([
    ["Some Heading", "some-heading"],
    ["What's next?", "whats-next"],
    ["Café أهلا", "café-أهلا"],
    ["Cafe\u0301", "café"],
    ["snake_case - 2.0", "snake_case---20"],
  ])("writes %j as %j", (text, anchor) => {
    expect(headingAnchor(text)).toBe(anchor);
  });
});

describe("headingAt", () => {
  /** The line of `doc` that `fragment` leads to. */
  function lineOf(doc: string, fragment: string, bodyFrom = 0): string | null {
    const state = note(doc);
    const at = headingAt(state, fragment, bodyFrom);
    return at === null ? null : state.doc.lineAt(at).text;
  }

  /** The number of the line each of `fragments` leads to. */
  function linesOf(doc: string, fragments: readonly string[]): (number | null)[] {
    const state = note(doc);
    return fragments.map((fragment) => {
      const at = headingAt(state, fragment, 0);
      return at === null ? null : state.doc.lineAt(at).number;
    });
  }

  it("finds a heading by its anchor, in any case", () => {
    const doc = "# One\n\n## Install it ##\n\ntext\n";
    expect(lineOf(doc, "install-it")).toBe("## Install it ##");
    expect(lineOf(doc, "Install-It")).toBe("## Install it ##");
  });

  it("finds one by its own words, percent-encoded or not", () => {
    const doc = "# One\n\n## Café au lait\n\n## التثبيت\n";
    expect(lineOf(doc, "Caf%C3%A9%20au%20lait")).toBe("## Café au lait");
    expect(lineOf(doc, "التثبيت")).toBe("## التثبيت");
    expect(lineOf(doc, encodeURIComponent("التثبيت"))).toBe("## التثبيت");
    expect(lineOf("## 100%\n", "100%")).toBe("## 100%");
  });

  it("finds an underlined heading, and one in a quote or a list", () => {
    expect(lineOf("Install\n=====\n\ntext\n", "install")).toBe("Install");
    expect(lineOf("> ## Install\n", "install")).toBe("> ## Install");
    expect(lineOf("- item\n\n  ## Install\n", "install")).toBe("  ## Install");
  });

  it("numbers a repeated heading from the second on", () => {
    const doc = "# Notes\n\n# Notes\n\n# Notes\n";
    expect(linesOf(doc, ["notes", "notes-1", "notes-2", "notes-3"])).toEqual([1, 3, 5, null]);
  });

  it("numbers past a name another heading has", () => {
    const doc = "# Notes\n\n# Notes 1\n\n# Notes\n\n# Notes 1\n";
    expect(linesOf(doc, ["notes", "notes-1", "notes-2", "notes-1-1"])).toEqual([1, 3, 5, 7]);
  });

  // Counted from one again for each of them, this many would outlast the test.
  it("numbers a heading repeated thousands of times", () => {
    const line = "# Returns\n";
    const state = note(line.repeat(20_000));
    expect(headingAt(state, "returns-19999", 0)).toBe(19_999 * line.length);
    expect(headingAt(state, "gone", 0)).toBeNull();
  });

  it("names a heading by the words it shows", () => {
    expect(lineOf("## [Install](https://example.com/a)\n", "install")).not.toBeNull();
    expect(lineOf("## [1.2.0][v] - May 4\n\n[v]: ./v\n", "120---may-4")).not.toBeNull();
    expect(lineOf("## _Run_ `npm i` **now**\n", "run-npm-i-now")).not.toBeNull();
    expect(lineOf('## <a name="i"></a>Install\n', "install")).not.toBeNull();
    expect(lineOf("## See https://example.com\n", "see-httpsexamplecom")).not.toBeNull();
    expect(lineOf("## Install <!-- omit in toc -->\n", "install")).not.toBeNull();
    expect(lineOf("## ![x](x.png) Logo\n", "logo")).not.toBeNull();
    expect(lineOf("## Tips &amp; tricks\n", "tips--tricks")).not.toBeNull();
    expect(lineOf('## [Install]( https://example.com/a "Steps" ) it\n', "install-it")).not.toBeNull();
  });

  // GitHub keeps the space beside a comment, a picture or an emoji in the name.
  it("finds a heading with the dashes at the ends of its name, and without", () => {
    const doc = "## Install <!-- omit in toc -->\n\n## ![x](x.png) Logo\n\n## 🚀 Start ##\n";
    expect(linesOf(doc, ["install-", "-logo", "-start"])).toEqual([1, 3, 5]);
    expect(linesOf(doc, ["install", "logo", "start"])).toEqual([1, 3, 5]);
    expect(linesOf(doc, ["-install", "logo-", "-", "--"])).toEqual([1, 3, null, null]);
  });

  it("takes the heading whose name has the same dashes, where two differ in them alone", () => {
    expect(linesOf("## ![x](x.png) Logo\n\n## Logo\n", ["-logo", "logo"])).toEqual([1, 3]);
    expect(linesOf("## Logo\n\n## ![x](x.png) Logo\n", ["-logo", "logo"])).toEqual([3, 1]);
  });

  it("numbers repeated headings with the dashes, and without", () => {
    const doc = "## Setup <!-- one -->\n\n## Setup <!-- two -->\n";
    expect(linesOf(doc, ["setup-", "setup--1"])).toEqual([1, 3]);
    expect(linesOf(doc, ["setup", "setup-1"])).toEqual([1, 3]);
  });

  it("leaves code and front matter out", () => {
    expect(lineOf("```sh\n# Install\n```\n", "install")).toBeNull();
    const doc = "---\ntitle: Install\n---\n\n## Title install\n";
    expect(lineOf(doc, "title-install", doc.indexOf("\n## "))).toBe("## Title install");
  });

  it("knows none for a heading the file does not have, or an empty name", () => {
    expect(lineOf("# One\n", "two")).toBeNull();
    expect(lineOf("# One\n", "")).toBeNull();
    expect(lineOf("# !\n", "!")).toBeNull();
  });
});
