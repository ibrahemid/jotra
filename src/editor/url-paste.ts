import { EditorSelection, type EditorState, type Extension, type SelectionRange } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { ensureSyntaxTree, syntaxTree } from "@codemirror/language";
import { clipboardMayHoldImages } from "./image-paste";

type SyntaxNode = ReturnType<typeof syntaxTree>["topNode"];

/**
 * Whether `from` to `to` is in front matter or touches a link that is there.
 * The link layer answers, which reads both for the whole editor.
 */
export type IsTaken = (state: EditorState, from: number, to: number) => boolean;

/** One address and nothing else: with its scheme, or from its `www.` on. */
const ADDRESS = /^(?:https?:\/\/|mailto:|xmpp:|www\.)\S+$/i;

/** The blocks that hold words. Only Markdown's grammar has them, so no other file gets a link. */
const TEXT_BLOCK = /^(?:Paragraph|Task|TableCell|(?:ATX|Setext)Heading[1-6])$/;

/** What may be around the words of a link, or among them. */
const EMPHASIS: ReadonlySet<string> = new Set(["Emphasis", "StrongEmphasis", "Strikethrough"]);
const EMPHASIS_MARKS: ReadonlySet<string> = new Set(["EmphasisMark", "StrikethroughMark"]);
/** What may be among them in one piece. */
const PIECES: ReadonlySet<string> = new Set([
  "InlineCode",
  "InlineMath",
  "Escape",
  "Entity",
  "HardBreak",
]);

/**
 * Whether `text` can be written between `open` and `close`: each one inside it
 * has its partner, and no backslash at its end takes the last.
 */
function fitsBetween(text: string, open: string, close: string): boolean {
  let depth = 0;
  for (let i = 0; i < text.length; i++) {
    const char = text[i];
    if (char === "\\") {
      i++;
      if (i === text.length) return false;
    } else if (char === open) {
      depth++;
    } else if (char === close) {
      depth--;
      if (depth < 0) return false;
    }
  }
  return depth === 0;
}

/** `address` as a link holds it, with what would end the link or a table cell percent-encoded. */
function destinationOf(address: string): string {
  const full = /^www\./i.test(address) ? `https://${address}` : address;
  if (fitsBetween(full, "(", ")") && !full.includes("|")) return full;
  return full.replace(/[()\\|]/g, (char) => `%${char.charCodeAt(0).toString(16).toUpperCase()}`);
}

/**
 * Whether `from` to `to` in `parent` is whole pieces of text, with no math or
 * markup cut in two. An address is for `IsTaken` to tell: the grammar takes
 * `react@18.2.0` for one.
 */
function isProse(parent: SyntaxNode, from: number, to: number): boolean {
  const isParentWhole = from <= parent.from && to >= parent.to;
  for (let node = parent.firstChild; node; node = node.nextSibling) {
    if (node.to <= from || node.from >= to || node.name === "URL") continue;
    const isWhole = from <= node.from && to >= node.to;
    if (EMPHASIS.has(node.name) && (isWhole || (node.from <= from && node.to >= to))) {
      if (!isProse(node, from, to)) return false;
      continue;
    }
    const isHeld = PIECES.has(node.name) || (isParentWhole && EMPHASIS_MARKS.has(node.name));
    if (!isWhole || !isHeld) return false;
  }
  return true;
}

/**
 * The block of text that holds `from` to `to`, or null where there is none or
 * it is not parsed yet. An example of Markdown in a code block is read as
 * Markdown, and its blocks are code.
 */
function textBlockAt(state: EditorState, from: number, to: number): SyntaxNode | null {
  const tree = ensureSyntaxTree(state, state.doc.lineAt(to).to);
  let block: SyntaxNode | null = null;
  for (let node = tree?.resolveInner(from, 1) ?? null; node; node = node.parent) {
    if (node.name === "FencedCode") return null;
    if (!block && TEXT_BLOCK.test(node.name)) block = node;
  }
  return block && block.to >= to ? block : null;
}

/** The words of `range` a link can be made of, without the spaces at its ends, or null. */
function linkableWords(
  state: EditorState,
  range: SelectionRange,
  isTaken: IsTaken,
): { from: number; to: number } | null {
  const selected = state.sliceDoc(range.from, range.to);
  const words = selected.trim();
  if (words === "" || ADDRESS.test(words) || !fitsBetween(words, "[", "]")) return null;
  const from = range.from + selected.indexOf(words);
  const to = from + words.length;
  // After one of these the bracket opens a picture, belongs to the brackets
  // before it, or is no bracket.
  if (/[!\]\\]/.test(state.sliceDoc(Math.max(0, from - 1), from))) return null;
  const block = textBlockAt(state, from, to);
  return block && isProse(block, from, to) && !isTaken(state, from, to) ? { from, to } : null;
}

/**
 * Makes the selected words of a Markdown file a link when an address is pasted
 * over them. Anywhere a link would only be text (code, math, front matter,
 * another address) the paste replaces the selection, as every other paste does.
 */
export function urlPaste(isTaken: IsTaken): Extension {
  return EditorView.domEventHandlers({
    paste(event, view) {
      const { state } = view;
      const data = event.clipboardData;
      // A copied picture often comes with its address, and the picture is what is pasted.
      if (!data || state.readOnly || clipboardMayHoldImages(data)) return false;
      const address = (data.getData("text/plain") || data.getData("text/uri-list")).trim();
      if (!ADDRESS.test(address)) return false;

      const { ranges, mainIndex } = state.selection;
      const words = ranges
        .map((range) => linkableWords(state, range, isTaken))
        .filter((place) => place !== null);
      if (words.length < ranges.length) return false;

      const close = `](${destinationOf(address)})`;
      const carets = words.map(({ to }, index) =>
        EditorSelection.cursor(to + (index + 1) * (close.length + 1)),
      );
      view.dispatch({
        changes: words.flatMap(({ from, to }) => [
          { from, insert: "[" },
          { from: to, insert: close },
        ]),
        selection: EditorSelection.create(carets, mainIndex),
        scrollIntoView: true,
        userEvent: "input.paste",
      });
      return true;
    },
  });
}
