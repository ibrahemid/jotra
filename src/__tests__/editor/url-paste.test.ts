import { afterEach, beforeAll, describe, expect, it } from "vitest";
import { EditorSelection, EditorState, type Extension } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { history, undo } from "@codemirror/commands";
import { LanguageSupport } from "@codemirror/language";
import { loadGrammar } from "../../editor/languages";
import { linkLayer } from "../../editor/link-layer";

const ADDRESS = "https://new.example.com/b";

let markdown: LanguageSupport;

beforeAll(async () => {
  const support = await loadGrammar("markdown");
  if (!support) throw new Error("no Markdown grammar");
  markdown = support;
});

const views: EditorView[] = [];

afterEach(() => {
  for (const view of views.splice(0)) view.destroy();
});

/** An editor on `marked`, with what stands between `«` and `»` selected. */
function editorOn(marked: string, language: Extension = markdown): EditorView {
  const ranges: { anchor: number; head: number }[] = [];
  let doc = "";
  for (const char of marked) {
    if (char === "«") ranges.push({ anchor: doc.length, head: doc.length });
    else if (char === "»") ranges[ranges.length - 1].head = doc.length;
    else doc += char;
  }
  const view = new EditorView({
    state: EditorState.create({
      doc,
      selection: EditorSelection.create(
        ranges.map(({ anchor, head }) => EditorSelection.range(anchor, head)),
      ),
      extensions: [
        language,
        history(),
        EditorState.allowMultipleSelections.of(true),
        linkLayer({ openUrl: () => {}, openWorkspaceFile: () => {} }),
      ],
    }),
    parent: document.body,
  });
  views.push(view);
  return view;
}

function paste(view: EditorView, text: string, types: readonly string[] = ["text/plain"]): void {
  const event = new Event("paste", { bubbles: true, cancelable: true });
  Object.defineProperty(event, "clipboardData", {
    value: { types, getData: (type: string) => (type === "text/plain" ? text : "") },
  });
  view.contentDOM.dispatchEvent(event);
}

function afterPasting(marked: string, text = ADDRESS): string {
  const view = editorOn(marked);
  paste(view, text);
  return view.state.doc.toString();
}

describe("an address pasted over words", () => {
  it.each([
    ["a paragraph", "see «the docs» now", `see [the docs](${ADDRESS}) now`],
    ["a heading", "# The «docs»\n", `# The [docs](${ADDRESS})\n`],
    ["an underlined heading", "The «docs»\n====\n", `The [docs](${ADDRESS})\n====\n`],
    ["a list item", "- «docs»\n", `- [docs](${ADDRESS})\n`],
    ["a task", "- [ ] read «docs»\n", `- [ ] read [docs](${ADDRESS})\n`],
    ["a quote", "> see «docs»\n", `> see [docs](${ADDRESS})\n`],
    ["a table cell", "| a |\n| --- |\n| «docs» |\n", `| a |\n| --- |\n| [docs](${ADDRESS}) |\n`],
    ["bold text", "**the «docs»**", `**the [docs](${ADDRESS})**`],
    ["Arabic text", "اقرأ «الدليل» الآن", `اقرأ [الدليل](${ADDRESS}) الآن`],
    ["a package with its version", "bump «react@18.2.0» now", `bump [react@18.2.0](${ADDRESS}) now`],
    ["a part of one", "bump «react»@18.2.0 now", `bump [react](${ADDRESS})@18.2.0 now`],
  ])("links them in %s", (_where, marked, want) => {
    expect(afterPasting(marked)).toBe(want);
  });

  it("links whole bold text and whole code", () => {
    expect(afterPasting("see «**docs**» now")).toBe(`see [**docs**](${ADDRESS}) now`);
    expect(afterPasting("run «`npm`» now")).toBe(`run [\`npm\`](${ADDRESS}) now`);
  });

  it("puts https in front of a www. address", () => {
    expect(afterPasting("see «docs»", "www.example.com")).toBe("see [docs](https://www.example.com)");
  });

  it("leaves the line break a terminal copies out of the address", () => {
    expect(afterPasting("see «docs»", `${ADDRESS}\n`)).toBe(`see [docs](${ADDRESS})`);
  });

  it("leaves the spaces around the words out of the link", () => {
    expect(afterPasting("see« docs »now")).toBe(`see [docs](${ADDRESS}) now`);
    expect(afterPasting("«docs\n»\nnext")).toBe(`[docs](${ADDRESS})\n\nnext`);
  });

  it("puts the caret behind the link, in one undo step", () => {
    const view = editorOn("see «docs» now");
    paste(view, ADDRESS);
    const behind = `see [docs](${ADDRESS})`.length;
    expect(view.state.selection.main).toMatchObject({ from: behind, to: behind });

    undo(view);
    expect(view.state.doc.toString()).toBe("see docs now");
  });

  it("links each of several selections, a caret behind each", () => {
    const view = editorOn("«one» and «two»");
    paste(view, "https://a.example");
    expect(view.state.doc.toString()).toBe("[one](https://a.example) and [two](https://a.example)");
    expect(view.state.selection.ranges.map((range) => [range.from, range.to])).toEqual([
      [24, 24],
      [53, 53],
    ]);
  });

  it("keeps an address whole that would end the link or the table cell", () => {
    expect(afterPasting("«a»", "https://x.example/Foo_(bar)")).toBe("[a](https://x.example/Foo_(bar))");
    expect(afterPasting("«a»", "https://x.example/a)b")).toBe("[a](https://x.example/a%29b)");
    expect(afterPasting("| h |\n| --- |\n| «a» |\n", "https://x.example/?q=1|2")).toBe(
      "| h |\n| --- |\n| [a](https://x.example/?q=1%7C2) |\n",
    );
  });
});

describe("an address pasted where no link can be", () => {
  it.each([
    ["a code block with no language", "top\n\n```\ncurl «http://old.example.com/a»\n```\n"],
    ["a word of a code block", "top\n\n```\nURL=«OLD»\n```\n"],
    ["a code block in a language with no highlighting", "top\n\n```text\nhost = «localhost»\n```\n"],
    ["a code block by indentation", "top\n\n    curl «OLD»\n\nend"],
    ["a code block in a list", "- step\n\n  ```\n  curl «OLD»\n  ```\n"],
    ["an example of Markdown in a code block", "top\n\n```markdown\nsee «docs» now\n```\n"],
    ["a list in such an example", "- step\n\n  ```markdown\n  - see «docs»\n  ```\n"],
    ["inline code", "Open `«http://localhost:3000»` now"],
    ["a word of inline code", "set `HOST=«OLD»` first"],
    ["front matter", "---\ntitle: Page\nsite: «old»\n---\n\nBody\n"],
    ["a formula", "the area $«a_b»$ of it"],
    ["another address", "see «http://old.example.com/a» now"],
    ["an address on this computer", "open «http://localhost:3000» now"],
    ["a part of one", "open http://localhost:«3000»/a now"],
    ["a part of an e-mail address", "write to «me»@example.com now"],
    ["words with an address among them", "«see www.example.com» now"],
    ["the address of a link", "see [docs](«http://old.example.com/a») now"],
    ["the words of a link", "see [«docs»](http://old.example.com/a) now"],
    ["the words of a reference link", "see [«docs»][d] now\n\n[d]: http://old.example.com/a\n"],
    ["a link definition", "[docs]: «http://old.example.com/a»\n"],
    ["a file link", "see [[«Old note»]] now"],
    ["a tag's attribute", 'see <a href="«OLD»">this</a> now'],
    ["a whole list item", "«- item»\n"],
    ["a whole heading", "«# Title»\n"],
    ["two paragraphs", "«one\n\ntwo»"],
    ["two table cells", "| a | b |\n| --- | --- |\n| «x | y» |\n"],
    ["half of a bold word", "some «**bo»ld** text"],
    ["a bold word without its last mark", "some «**bold»** text"],
    ["a bracket with no partner", "item «1] is» done"],
    ["the word after an exclamation mark", "Look!«docs»"],
    ["spaces alone", "one«  »two"],
  ])("replaces %s", (_where, marked) => {
    expect(afterPasting(marked)).toBe(marked.replace(/«[^»]*»/s, ADDRESS));
  });

  it("replaces every selection when one of them is no words", () => {
    expect(afterPasting("«one» and `«two»`")).toBe(`${ADDRESS} and \`${ADDRESS}\``);
  });

  it("replaces the selection in a file that is not Markdown", async () => {
    const json = await loadGrammar("json");
    for (const language of [json ?? [], []]) {
      const view = editorOn('{"site": "«old»"}', language);
      paste(view, ADDRESS);
      expect(view.state.doc.toString()).toBe(`{"site": "${ADDRESS}"}`);
    }
  });

  it("changes nothing in a file that cannot be edited", () => {
    const view = editorOn("see «docs» now", [markdown, EditorState.readOnly.of(true)]);
    paste(view, ADDRESS);
    expect(view.state.doc.toString()).toBe("see docs now");
  });
});

describe("text that is not one address", () => {
  it.each([
    ["two addresses", "https://a.example/one\nhttps://a.example/two"],
    ["a sentence that starts with an address", "https://a.example is the new page"],
    ["words", "the new docs"],
  ])("replaces the words: %s", (_what, text) => {
    expect(afterPasting("see «old words» now", text)).toBe(`see ${text} now`);
  });

  it("leaves a picture copied with its address to the picture's paste", () => {
    const view = editorOn("see «docs» now");
    paste(view, "https://x.example/a.png", ["text/plain", "image/png"]);
    expect(view.state.doc.toString()).not.toContain("[docs]");
  });
});
