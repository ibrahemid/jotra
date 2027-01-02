import type { EditorState } from "@codemirror/state";
import { syntaxTree } from "@codemirror/language";

/**
 * What a link names inside the Markdown file it is written in: the address its
 * label is defined with (`[label]: address`), or the heading a `#name` leads to.
 *
 * Both are read from the editor's own parse, so they hold for text that is not
 * saved yet and for a file the notes index does not cover.
 */

type Tree = ReturnType<typeof syntaxTree>;

/** The blocks that hold blocks. Definitions and headings stand in no other. */
const CONTAINERS: ReadonlySet<string> = new Set([
  "Blockquote",
  "BulletList",
  "OrderedList",
  "ListItem",
]);

const HEADING = /^(?:ATX|Setext)Heading[1-6]$/;

/**
 * What the name of a heading is not made of. An entity nearly always stands for
 * a sign, and no name keeps one.
 */
const NOT_IN_NAME = /Mark$|^(?:Comment|Entity|HTMLTag|Image)$/;

/** Holds the place of a piece left out, between the spaces that stay in the name. */
const LEFT_OUT = "\uFFFC";

/** What is read of a syntax node to tell an address from a destination. */
interface AddressNode {
  readonly name: string;
  readonly parent: AddressNode | null;
  readonly prevSibling: AddressNode | null;
}

/** Whether a URL node is where a link or a definition leads, and not an address written in a text. */
export function isDestination(url: AddressNode): boolean {
  if (url.parent?.name === "LinkReference") return true;
  const before = url.prevSibling;
  return before?.name === "LinkMark" && before.prevSibling?.name === "LinkMark";
}

/** `address` without the angle brackets that let one hold spaces: `<my file.md>`. */
export function withoutAngles(address: string): string {
  return address.length > 1 && address.startsWith("<") && address.endsWith(">")
    ? address.slice(1, -1)
    : address;
}

/**
 * Calls `visit` with each heading, paragraph and other block of text, and where
 * it starts, in the order they are written. Reads the tree's own arrays: a
 * large file has tens of thousands of blocks, and this can run on a keystroke.
 */
function eachBlock(tree: Tree, visit: (block: Tree, from: number) => void, offset = 0): void {
  for (let i = 0; i < tree.children.length; i++) {
    const child = tree.children[i];
    if (!("children" in child)) continue;
    const from = offset + tree.positions[i];
    if (child.type.isAnonymous || CONTAINERS.has(child.type.name)) eachBlock(child, visit, from);
    else visit(child, from);
  }
}

/** One spelling for the labels that name the same definition: case and spacing make no difference. */
function labelKey(label: string): string {
  // Lower and then upper case, so that `ß` and `SS` are one letter pair too.
  return label.trim().replace(/\s+/g, " ").toLowerCase().toUpperCase();
}

// Every look at one parse finds the same definitions, and a screen of links
// asks once for each.
const definitions = new WeakMap<Tree, ReadonlyMap<string, string>>();

function definitionsOf(state: EditorState): ReadonlyMap<string, string> {
  const tree = syntaxTree(state);
  const held = definitions.get(tree);
  if (held) return held;
  const found = new Map<string, string>();
  eachBlock(tree, (block, from) => {
    if (block.type.name !== "LinkReference") return;
    const label = block.topNode.getChild("LinkLabel");
    const address = block.topNode.getChild("URL");
    if (!label || !address) return;
    const key = labelKey(state.sliceDoc(from + label.from + 1, from + label.to - 1));
    // The first of two definitions is the one that counts.
    if (found.has(key)) return;
    found.set(key, withoutAngles(state.sliceDoc(from + address.from, from + address.to)));
  });
  definitions.set(tree, found);
  return found;
}

/** The address the file defines `label` with, or null when it defines none. */
export function definedAddress(state: EditorState, label: string): string | null {
  return definitionsOf(state).get(labelKey(label)) ?? null;
}

/**
 * The name a heading is linked by: `heading_slug` of jotra-core, which
 * `[[Note#Heading]]` is matched by too.
 */
export function headingAnchor(text: string): string {
  return text
    .normalize("NFC")
    .toLowerCase()
    .replace(/[^\p{Alphabetic}\p{N}\p{White_Space}_-]/gu, "")
    .replace(/\p{White_Space}/gu, "-");
}

/**
 * The name GitHub gives a heading, made of the words it shows: without its
 * marks, comments, tags and pictures and what its links lead to. The space
 * beside a piece left out stays in the name.
 */
function anchorOf(state: EditorState, heading: Tree, from: number): string {
  let words = "";
  let at = from;
  heading.iterate({
    enter: (node) => {
      const start = from + node.from;
      if (start < at) return false;
      if (!NOT_IN_NAME.test(node.name)) return;
      words += state.sliceDoc(at, start);
      if (node.name !== "HeaderMark") words += LEFT_OUT;
      // What follows the label of a link, up to the link's end, is where it leads.
      const link = node.name === "LinkMark" && node.node.prevSibling ? node.node.parent : null;
      at = from + (link ?? node).to;
      return false;
    },
  });
  return headingAnchor((words + state.sliceDoc(at, from + heading.length)).trim());
}

interface Heading {
  readonly anchor: string;
  readonly from: number;
}

/**
 * Where the heading called `name` stands. Headings of the same name are
 * numbered: `notes`, `notes-1`, `notes-2`.
 */
function placeOf(name: string, headings: readonly Heading[]): number | null {
  if (name === "") return null;
  // Each name taken, with the number its last repeat got.
  const taken = new Map<string, number>();
  for (const { anchor, from } of headings) {
    let own = anchor;
    let count = taken.get(anchor) ?? 0;
    while (taken.has(own)) own = `${anchor}-${++count}`;
    if (own === name) return from;
    taken.set(anchor, count).set(own, 0);
  }
  return null;
}

function withoutEndDashes(anchor: string): string {
  let from = 0;
  let to = anchor.length;
  while (from < to && anchor[from] === "-") from++;
  while (to > from && anchor[to - 1] === "-") to--;
  return anchor.slice(from, to);
}

/** `fragment` as it was before it was percent-encoded, or as it is when it never was. */
function decoded(fragment: string): string {
  try {
    return decodeURIComponent(fragment);
  } catch {
    return fragment;
  }
}

/**
 * Where the heading stands that `#fragment` names, or null when the file has
 * none. A link may leave out the dashes at the ends of a name. What is in front
 * of `bodyFrom` is front matter, which has no headings.
 */
export function headingAt(state: EditorState, fragment: string, bodyFrom: number): number | null {
  const wanted = headingAnchor(decoded(fragment).trim());
  const headings: Heading[] = [];
  eachBlock(syntaxTree(state), (block, from) => {
    if (from < bodyFrom || !HEADING.test(block.type.name)) return;
    headings.push({ anchor: anchorOf(state, block, from), from });
  });
  return (
    placeOf(wanted, headings) ??
    placeOf(
      withoutEndDashes(wanted),
      headings.map(({ anchor, from }) => ({ anchor: withoutEndDashes(anchor), from })),
    )
  );
}
