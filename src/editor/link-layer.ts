import {
  EditorState,
  Prec,
  StateEffect,
  StateField,
  type Extension,
  type Text,
  type Transaction,
} from "@codemirror/state";
import {
  Decoration,
  EditorView,
  ViewPlugin,
  ViewUpdate,
  hoverTooltip,
  keymap,
  type DecorationSet,
  type PluginValue,
} from "@codemirror/view";
import { forceParsing, syntaxTree } from "@codemirror/language";
import { SENTENCE_MARKS } from "../lib/dictation-text";
import { isFrontmatterFence } from "../lib/frontmatter";
import { definedAddress, headingAt, isDestination, withoutAngles } from "../lib/open-target";
import { IS_MAC } from "../lib/platform";
import { rangesWithinLineLimit } from "./line-limit";
import { urlPaste } from "./url-paste";

// Minimal structural type matching @lezer/common, mirroring the shape used by
// editor/markdown-typography.ts so this module keeps out of the direct
// dependency list.
interface SyntaxNodeRef {
  readonly name: string;
  readonly from: number;
  readonly to: number;
  readonly node: SyntaxNodeFull;
}

interface SyntaxNodeFull {
  readonly name: string;
  readonly from: number;
  readonly to: number;
  readonly firstChild: SyntaxNodeFull | null;
  readonly nextSibling: SyntaxNodeFull | null;
  readonly prevSibling: SyntaxNodeFull | null;
  readonly parent: SyntaxNodeFull | null;
}

export type LinkKind = "url" | "path" | "wikilink";

export interface LinkRange {
  from: number;
  to: number;
  kind: LinkKind;
  /**
   * Where the range leads, when that is not the text under it.
   *
   * A `[label](url)` whose url is hidden is clicked on its label, so the
   * destination cannot be read back off the document at `from`. A bare
   * `www.example.com` is written without the scheme it opens with.
   */
  target?: string;
}

// The layer never reaches a service or a store. `EditorInstance` injects both
// actions, so the policy (what an external link means, what counts as inside
// the workspace) stays in the layers that own it and this file stays DOM-pure
// and testable without an IPC mock.
export interface LinkDeps {
  openUrl(url: string): void;
  openWorkspaceFile(path: string): void;
  /**
   * What to do with a `[[…]]` target: open the note it names, offer to create
   * it, or show the notes it could mean. The layer knows the shape of a
   * wikilink and nothing about what one resolves to, which is why this is
   * injected rather than read from a store.
   */
  openNoteLink?(target: string): boolean;
  /** What a `[[…]]` target is known to resolve to, for the hover hint. */
  wikilinkStatus?(target: string): "resolved" | "ambiguous" | "missing" | null;
}

// Anchored on a known scheme and length-bounded so a pathological line cannot
// turn decoration into a scan of the whole buffer.
const URL_RUN = /(?:https?:\/\/|mailto:)[^\s<>"'`\\]{1,2048}/g;
// The inside of a `[[…]]`, length-bounded for the same reason as the URL run.
// The candidate ends at the first `]]`, which is what `scan_segment` in
// jotra-core's link parser does, so the editor names the same targets the index
// stores. A newline ends it, so an unclosed `[[` cannot swallow the document.
const WIKILINK_RUN = /\[\[([^\n]{1,512}?)\]\]/g;
// Two or more characters before the colon: a single letter is a Windows drive
// (`C:\notes`), never a scheme.
const HAS_SCHEME = /^[a-zA-Z][a-zA-Z0-9+.-]+:/;
const IDENT_CHAR = /[\p{L}\p{N}_]/u;
const TRAILING_MARKS = new Set([...SENTENCE_MARKS, "*", "_", "~"]);
const CLOSERS: Record<string, string> = { ")": "(", "]": "[", "}": "{", "）": "（" };

// Code is not prose, so a wikilink written inside it is an example rather than
// a destination. jotra-core's scanner and the preview renderer both leave code
// literal; the editor scanning it would paint and follow links the index does
// not hold. These are the container nodes the markdown grammar gives fenced,
// indented and inline code — the fence and backtick marks sit inside them, so
// the whole node range is what the scan skips.
const CODE_NODES = new Set(["FencedCode", "CodeBlock", "InlineCode"]);

// Frontmatter is the note's properties, not its prose. jotra-core leaves the
// block out of its scan and the preview renderer drops it before rendering, so
// a `[[…]]` written in a property value is text the index never held a link
// for. The markdown grammar the editor loads gives no node for the block, so
// its extent is read from the text under the rule the Rust side shares.
interface FrontmatterExtent {
  /** Where the block ends: everything before it is frontmatter. Zero for none. */
  end: number;
  /** Whether the first line is a `---` fence. */
  opens: boolean;
  /** The end of the closing fence's line; -1 while nothing closes the block. */
  closingLineTo: number;
}

const NO_FRONTMATTER: FrontmatterExtent = { end: 0, opens: false, closingLineTo: -1 };

function scanFrontmatter(doc: Text): FrontmatterExtent {
  const iterator = doc.iterLines();
  const first = iterator.next();
  if (first.done || !isFrontmatterFence(first.value)) return NO_FRONTMATTER;
  // Every line break counts as one character in a document's positions,
  // whatever the file's line ending is on disk.
  let offset = first.value.length + 1;
  for (let line = iterator.next(); !line.done; line = iterator.next()) {
    offset += line.value.length + 1;
    if (isFrontmatterFence(line.value)) {
      return { end: Math.min(offset, doc.length), opens: true, closingLineTo: offset - 1 };
    }
  }
  return { end: 0, opens: true, closingLineTo: -1 };
}

// Whether any change starts at or before `pos` in the document before it.
function changesReach(tr: Transaction, pos: number): boolean {
  let reached = false;
  tr.changes.iterChangedRanges((fromA) => {
    if (fromA <= pos) reached = true;
  });
  return reached;
}

// The extent after `tr`, reading only what the change can have moved. A
// document that opens with a `---` nothing closes would otherwise be walked to
// its end on every keystroke.
function nextFrontmatter(extent: FrontmatterExtent, tr: Transaction): FrontmatterExtent {
  const firstLineTouched = changesReach(tr, tr.startState.doc.line(1).to);
  if (!extent.opens) return firstLineTouched ? scanFrontmatter(tr.state.doc) : extent;
  if (extent.closingLineTo >= 0) {
    return changesReach(tr, extent.closingLineTo) ? scanFrontmatter(tr.state.doc) : extent;
  }
  const doc = tr.state.doc;
  if (firstLineTouched && !isFrontmatterFence(doc.line(1).text)) return NO_FRONTMATTER;
  // No line below the first was a fence, so only a line the change wrote can
  // have become the closing one.
  let closing = 0;
  tr.changes.iterChangedRanges((_fromA, _toA, fromB, toB) => {
    const last = doc.lineAt(toB).number;
    for (let number = Math.max(2, doc.lineAt(fromB).number); number <= last; number++) {
      if (closing !== 0 && number >= closing) break;
      if (isFrontmatterFence(doc.line(number).text)) {
        closing = number;
        break;
      }
    }
  });
  if (closing === 0) return { end: 0, opens: true, closingLineTo: -1 };
  const line = doc.line(closing);
  return { end: Math.min(line.to + 1, doc.length), opens: true, closingLineTo: line.to };
}

const frontmatterField = StateField.define<FrontmatterExtent>({
  create: (state) => scanFrontmatter(state.doc),
  update: (extent, tr) => (tr.docChanged ? nextFrontmatter(extent, tr) : extent),
});

// A state without the link layer, which only a caller outside the editor
// builds, is scanned once per document.
const scannedFrontmatter = new WeakMap<Text, number>();

function frontmatterEndOf(state: EditorState): number {
  const extent = state.field(frontmatterField, false);
  if (extent) return extent.end;
  const held = scannedFrontmatter.get(state.doc);
  if (held !== undefined) return held;
  const end = scanFrontmatter(state.doc).end;
  scannedFrontmatter.set(state.doc, end);
  return end;
}

const linkMark = Decoration.mark({ class: "jotra-link" });

const setModifier = StateEffect.define<boolean>();

// Styling only. A click reads the modifier off its own event, because this
// field is stale whenever the modifier went down while the editor was not
// focused.
const modifierField = StateField.define<boolean>({
  create: () => false,
  update(value, tr) {
    for (const effect of tr.effects) {
      if (effect.is(setModifier)) value = effect.value;
    }
    return value;
  },
});

export function modifierIsHeld(state: EditorState): boolean {
  return state.field(modifierField, false) ?? false;
}

export function isLinkModifier(event: { metaKey: boolean; ctrlKey: boolean }): boolean {
  return IS_MAC ? event.metaKey : event.ctrlKey;
}

function countChar(text: string, char: string): number {
  let n = 0;
  for (const c of text) if (c === char) n++;
  return n;
}

// Trailing punctuation belongs to the prose, not the address. A closing
// bracket is kept only when the run opened one, so `(see https://x)` and
// `[label](https://x)` both stop before the bracket while
// `https://x/wiki/Foo_(bar)` keeps it.
export function trimUrlTail(text: string): string {
  let end = text.length;
  // How many more of each closing bracket than of its opener are left, counted
  // once: an address can end in thousands of them.
  const spare = new Map<string, number>();
  while (end > 0) {
    const char = text[end - 1];
    const opener = CLOSERS[char];
    if (opener !== undefined) {
      const left = spare.get(char) ?? countChar(text, char) - countChar(text, opener);
      if (left <= 0) break;
      spare.set(char, left - 1);
    } else if (!TRAILING_MARKS.has(char)) {
      break;
    }
    end--;
  }
  return text.slice(0, end);
}

/** Where the address at a URL node ends. One that is set apart, as in `[label](address)`, is all of the node. */
export function addressEnd(state: EditorState, url: SyntaxNodeFull): number {
  if (isDestination(url) || url.parent?.name === "Autolink") return url.to;
  return url.from + trimUrlTail(state.doc.sliceString(url.from, url.to)).length;
}

function kindOf(destination: string): LinkKind {
  return HAS_SCHEME.test(destination) ? "url" : "path";
}

/**
 * What an address written in the text opens: Markdown links a `www.` address
 * and an e-mail address that are written without a scheme.
 *
 * Null for the `react@18.2.0` its grammar takes for the second. An e-mail
 * address ends in a letter, unless angle brackets enclose it.
 */
export function fullAddress(written: string, isEnclosed: boolean): string | null {
  // Ahead of the scheme: the port of `www.example.com:8080` makes it look like one.
  if (/^www\./i.test(written)) return `https://${written}`;
  if (HAS_SCHEME.test(written) || !written.includes("@")) return written;
  return isEnclosed || /[a-z]$/i.test(written) ? `mailto:${written}` : null;
}

// Sorted, non-overlapping, zero-length ranges dropped — the shape
// `Decoration.set` requires. Earlier entries win an overlap, so the caller
// controls precedence by insertion order.
export function mergeLinkRanges(ranges: LinkRange[]): LinkRange[] {
  const sorted = [...ranges].sort((a, b) => a.from - b.from);
  const out: LinkRange[] = [];
  let reach = -1;
  for (const range of sorted) {
    if (range.to <= range.from) continue;
    if (range.from < reach) continue;
    out.push(range);
    reach = range.to;
  }
  return out;
}

/**
 * Whether `pos` sits in fenced, indented or inline code.
 *
 * The `[[` completion asks the same question the scan does, so both read one
 * definition of what counts as code.
 */
export function isInsideCode(state: EditorState, pos: number): boolean {
  let found = false;
  syntaxTree(state).iterate({
    from: pos,
    to: pos,
    enter: (node: SyntaxNodeRef) => {
      if (CODE_NODES.has(node.name)) found = true;
    },
  });
  return found;
}

/**
 * Whether `pos` sits in the note's frontmatter block.
 *
 * The `[[` completion asks this the way it asks about code, so a property
 * value and a fenced example are both left as text.
 */
export function isInsideFrontmatter(state: EditorState, pos: number): boolean {
  return pos < frontmatterEndOf(state);
}

// Whether `node` is in code. `isInsideCode` answers for a position, and counts
// the one right behind code as in it.
function isInCode(node: SyntaxNodeFull): boolean {
  for (let outer = node.parent; outer; outer = outer.parent) {
    if (CODE_NODES.has(outer.name)) return true;
  }
  return false;
}

// The address the file defines for a link that carries none of its own. The
// inside of a `[[…]]` is a file's name, `[^1]` is a footnote, and brackets in
// front matter and in code are neither.
function referenceTarget(state: EditorState, link: SyntaxNodeFull, label: string): string | null {
  const isInsideWikilink =
    state.sliceDoc(Math.max(0, link.from - 1), link.from) === "[" &&
    state.sliceDoc(link.to, link.to + 1) === "]";
  if (isInsideWikilink || label.startsWith("^")) return null;
  if (isInsideFrontmatter(state, link.from) || isInCode(link)) return null;
  return definedAddress(state, label);
}

// The label of a link and where it leads, read off the tree: a
// `[label](address)` to its address, a `[label][name]`, `[label][]` or
// `[label]` to the one the file defines. Returns null for a link with no label
// text or no address, which brackets in plain text are too.
function linkLabelRange(state: EditorState, link: SyntaxNodeFull): LinkRange | null {
  const marks: SyntaxNodeFull[] = [];
  let address: SyntaxNodeFull | null = null;
  let name: SyntaxNodeFull | null = null;
  for (let child = link.firstChild; child; child = child.nextSibling) {
    if (child.name === "LinkMark") marks.push(child);
    else if (child.name === "URL" && isDestination(child)) address = child;
    else if (child.name === "LinkLabel") name = child;
  }
  if (marks.length < 2) return null;
  const from = marks[0].to;
  const to = marks[1].from;
  if (to <= from) return null;

  let target: string | null = null;
  if (address) {
    target = withoutAngles(state.sliceDoc(address.from, address.to));
  } else if (marks.length === 2) {
    const named = name ? state.sliceDoc(name.from + 1, name.to - 1).trim() : "";
    target = referenceTarget(state, link, named || state.sliceDoc(from, to));
  }
  return target ? { from, to, kind: kindOf(target), target } : null;
}

/**
 * The link a position inside a label belongs to, and where it leads.
 *
 * The destination characters are replaced on an inactive line, so they have
 * no box to click; the label is the only part of the link left on screen and
 * therefore the only part a pointer can land on. Read from the tree rather
 * than the text, because the text at `pos` is the label, not the address.
 */
export function inlineLinkTargetAt(state: EditorState, pos: number): LinkRange | null {
  const link = linkNodeAt(state, pos);
  const range = link && linkLabelRange(state, link);
  return range && pos >= range.from && pos < range.to ? range : null;
}

// The link or the brackets around `pos`.
function linkNodeAt(state: EditorState, pos: number): SyntaxNodeFull | null {
  let node = syntaxTree(state).resolveInner(pos, 1) as unknown as SyntaxNodeFull | null;
  while (node && node.name !== "Link") node = node.parent;
  return node;
}

// Link runs inside `[from, to)`, widened to whole lines so a URL straddling a
// viewport edge is found in one piece rather than as two half-addresses.
export function findLinkTargets(state: EditorState, from: number, to: number): LinkRange[] {
  const docLength = state.doc.length;
  const start = state.doc.lineAt(Math.max(0, Math.min(from, docLength))).from;
  const end = state.doc.lineAt(Math.max(0, Math.min(to, docLength))).to;
  if (end <= start) return [];

  const found: LinkRange[] = [];
  const text = state.doc.sliceString(start, end);

  // Collected in one walk and reused, so a line of examples costs one tree
  // pass rather than one per candidate.
  const code: { from: number; to: number }[] = [];
  syntaxTree(state).iterate({
    from: start,
    to: end,
    enter: (node: SyntaxNodeRef) => {
      if (CODE_NODES.has(node.name)) code.push({ from: node.from, to: node.to });
    },
  });
  const insideCode = (from: number, to: number): boolean =>
    code.some((span) => from < span.to && to > span.from);
  const frontmatterEnd = frontmatterEndOf(state);

  // Wikilinks first, so `[[https://x]]` is one target rather than an address
  // with brackets around it, and `[[Note]]` is not read as a shortcut
  // reference link.
  WIKILINK_RUN.lastIndex = 0;
  for (
    let match = WIKILINK_RUN.exec(text);
    match !== null;
    match = WIKILINK_RUN.exec(text)
  ) {
    // `![[…]]` is an embed the preview resolves as a file, not a note link.
    if (match.index > 0 && text[match.index - 1] === "!") continue;
    if (match[1].trim() === "") continue;
    const inner = start + match.index + 2;
    const linkEnd = inner + match[1].length + 2;
    if (insideCode(start + match.index, linkEnd)) continue;
    if (start + match.index < frontmatterEnd) continue;
    found.push({ from: inner, to: inner + match[1].length, kind: "wikilink" });
  }

  // Markdown destinations next, so a `[label](https://x)` destination wins the
  // overlap against the bare run inside it.
  syntaxTree(state).iterate({
    from: start,
    to: end,
    enter: (node: SyntaxNodeRef) => {
      // The label carries the mark and the click, because the destination is
      // replaced on every line the cursor is not on.
      if (node.name === "Link") {
        const label = linkLabelRange(state, node.node);
        if (label) found.push(label);
        return;
      }
      if (node.name !== "URL") return;
      if (node.node.parent?.name === "Image") return;
      const written = state.doc.sliceString(node.from, addressEnd(state, node.node));
      // A pointy-bracket destination, `[label](<a b.md>)`, carries its
      // delimiters in the node.
      const text = withoutAngles(written);
      const from = node.from + (written.length - text.length) / 2;
      const target = isDestination(node.node)
        ? text
        : fullAddress(text, node.node.parent?.name === "Autolink");
      if (target === null) return;
      found.push({
        from,
        to: from + text.length,
        kind: kindOf(target),
        ...(target === text ? {} : { target }),
      });
    },
  });

  URL_RUN.lastIndex = 0;
  for (let match = URL_RUN.exec(text); match !== null; match = URL_RUN.exec(text)) {
    const before = match.index > 0 ? text[match.index - 1] : "";
    if (before !== "" && IDENT_CHAR.test(before)) continue;
    const run = trimUrlTail(match[0]);
    if (run.length === 0) continue;
    found.push({ from: start + match.index, to: start + match.index + run.length, kind: "url" });
  }

  return mergeLinkRanges(found);
}

// Where an address pasted over the text makes no link of it.
function isTaken(state: EditorState, from: number, to: number): boolean {
  return (
    isInsideFrontmatter(state, from) ||
    findLinkTargets(state, from, to).some((link) => link.from < to && link.to > from)
  );
}

// The click decision, isolated from the DOM so it can be driven directly.
// `pos` is null when the pointer is outside the content.
export function linkClickTarget(
  ranges: readonly LinkRange[],
  pos: number | null,
  modifierHeld: boolean,
  button: number,
): LinkRange | null {
  if (button !== 0 || !modifierHeld || pos === null) return null;
  for (const range of ranges) {
    if (pos >= range.from && pos < range.to) return range;
  }
  return null;
}

export function linkHintText(
  kind: LinkKind,
  wikilinkStatus: "resolved" | "ambiguous" | "missing" | null,
  mac: boolean = IS_MAC,
): string {
  const gesture = mac ? "⌘-click" : "Ctrl+click";
  return kind === "wikilink" && wikilinkStatus === "missing"
    ? `${gesture} to create`
    : `${gesture} to open`;
}

export function linkRangeAt(
  state: EditorState,
  ranges: readonly LinkRange[],
  pos: number,
): LinkRange | null {
  const inline = inlineLinkTargetAt(state, pos);
  if (inline) return inline;
  return ranges.find((range) => pos >= range.from && pos < range.to) ?? null;
}

/** What `range` opens: where it leads, or the text under it. */
export function linkTarget(state: EditorState, range: LinkRange): string {
  return range.target ?? state.doc.sliceString(range.from, range.to);
}

// The longest a click waits for the rest of a long file to be parsed. The
// editor parses a little past the screen, and definitions tend to stand at the
// end of a file.
const FULL_PARSE_MS = 500;

// Where a press is. One on a drawn link is at the link: in a line of both
// directions its point can resolve to a place beside what is drawn there.
function pressedPosition(view: EditorView, event: MouseEvent): number | null {
  const pressed =
    event.target instanceof Element ? event.target.closest(".jotra-link, .cm-md-wikilink") : null;
  return pressed
    ? view.posAtDOM(pressed)
    : view.posAtCoords({ x: event.clientX, y: event.clientY });
}

// The link at brackets whose definition is not parsed yet.
function linkDefinedBelow(view: EditorView, pos: number): LinkRange | null {
  if (!linkNodeAt(view.state, pos)) return null;
  forceParsing(view, view.state.doc.length, FULL_PARSE_MS);
  return inlineLinkTargetAt(view.state, pos);
}

// Puts the caret on the heading `#fragment` names, in the pane that was
// clicked. A file without that heading stays where it is.
function goToHeading(view: EditorView, fragment: string): void {
  forceParsing(view, view.state.doc.length, FULL_PARSE_MS);
  const { state } = view;
  const heading = headingAt(state, fragment, frontmatterEndOf(state));
  if (heading === null) return;
  view.dispatch({
    selection: { anchor: state.doc.lineAt(heading).from },
    scrollIntoView: true,
  });
  view.focus();
}

/** Opens what `range` leads to: an address, a note, a file, or a heading of this file. */
export function followLink(view: EditorView, range: LinkRange, deps: LinkDeps): void {
  const target = linkTarget(view.state, range);
  if (range.kind === "url") deps.openUrl(target);
  else if (range.kind === "wikilink") deps.openNoteLink?.(target);
  else if (target.startsWith("#")) goToHeading(view, target.slice(1));
  else deps.openWorkspaceFile(target);
}

function rangesForView(view: EditorView): LinkRange[] {
  const found: LinkRange[] = [];
  for (const { from, to } of rangesWithinLineLimit(view)) {
    found.push(...findLinkTargets(view.state, from, to));
  }
  return mergeLinkRanges(found);
}

class LinkView implements PluginValue {
  ranges: LinkRange[];
  decorations: DecorationSet;

  constructor(view: EditorView) {
    this.ranges = rangesForView(view);
    this.decorations = this.build();
  }

  update(update: ViewUpdate) {
    // The syntax tree fills in asynchronously for a long document, so a parse
    // that finishes without an edit still has to repaint markdown destinations.
    if (
      update.docChanged ||
      update.viewportChanged ||
      syntaxTree(update.startState) !== syntaxTree(update.state)
    ) {
      this.ranges = rangesForView(update.view);
      this.decorations = this.build();
    }
  }

  private build(): DecorationSet {
    // A wikilink is painted by `wikilink-decorations`, which knows whether the
    // note it names is there. Marking it here would say every target is a
    // destination.
    return Decoration.set(
      this.ranges
        .filter((r) => r.kind !== "wikilink")
        .map((r) => linkMark.range(r.from, r.to)),
    );
  }
}

const linkPlugin = ViewPlugin.fromClass(LinkView, { decorations: (v) => v.decorations });

/**
 * The `[[…]]` target the caret sits inside, or null.
 *
 * The caret has to be strictly inside the target text: at either edge the
 * bracket pair has only just been typed or is about to be closed, and Enter
 * there is a line break rather than a destination.
 */
export function wikilinkAtCursor(state: EditorState): string | null {
  const selection = state.selection.main;
  if (!selection.empty) return null;
  const pos = selection.head;
  const line = state.doc.lineAt(pos);
  for (const range of findLinkTargets(state, line.from, line.to)) {
    if (range.kind !== "wikilink") continue;
    if (pos > range.from && pos < range.to) {
      return state.doc.sliceString(range.from, range.to);
    }
  }
  return null;
}

function syncModifier(view: EditorView, next: boolean): void {
  if (modifierIsHeld(view.state) === next) return;
  view.dispatch({ effects: setModifier.of(next) });
}

export function linkLayer(deps: LinkDeps): Extension {
  return [
    frontmatterField,
    modifierField,
    linkPlugin,
    urlPaste(isTaken),
    // Above the newline binding, which claims every Enter, and below the
    // completion panel's own Enter, registered at the highest precedence, so
    // accepting a name from the `[[` list still wins. Handing the keystroke
    // back is what keeps Enter a line break in a note the link cannot be
    // followed from.
    Prec.high(
      keymap.of([
        {
          key: "Enter",
          run: (view) => {
            const target = wikilinkAtCursor(view.state);
            if (target === null || !deps.openNoteLink) return false;
            return deps.openNoteLink(target);
          },
        },
      ]),
    ),
    hoverTooltip(
      (view, pos) => {
        const instance = view.plugin(linkPlugin);
        if (!instance) return null;
        const hit = linkRangeAt(view.state, instance.ranges, pos);
        if (!hit) return null;
        const status =
          hit.kind === "wikilink"
            ? (deps.wikilinkStatus?.(view.state.doc.sliceString(hit.from, hit.to)) ?? null)
            : null;
        const text = linkHintText(hit.kind, status);
        return {
          pos: hit.from,
          end: hit.to,
          above: true,
          create: () => {
            const dom = document.createElement("div");
            dom.className = "jotra-link-hint";
            dom.textContent = text;
            return { dom };
          },
        };
      },
      { hoverTime: 500 },
    ),
    EditorView.editorAttributes.compute([modifierField], (state) =>
      state.field(modifierField, false)
        ? { class: "jotra-link-active" }
        : ({} as Record<string, string>),
    ),
    EditorView.domEventHandlers({
      // Mouse selection starts on mousedown, so this is the hook that can take
      // the gesture away from it. Returning true on a link is the precedence
      // rule against CodeMirror's own modifier-click add-cursor: on a link the
      // click opens and adds no cursor, everywhere else add-cursor is
      // untouched.
      mousedown(event, view) {
        const instance = view.plugin(linkPlugin);
        if (!instance || event.button !== 0 || !isLinkModifier(event)) return false;
        const pos = pressedPosition(view, event);
        if (pos === null) return false;
        // The tree first: it answers from the document as parsed, where the
        // plugin's ranges answer from its last scan.
        const hit =
          inlineLinkTargetAt(view.state, pos) ??
          linkClickTarget(instance.ranges, pos, true, event.button) ??
          linkDefinedBelow(view, pos);
        if (!hit) return false;
        event.preventDefault();
        followLink(view, hit, deps);
        return true;
      },
      keydown(event, view) {
        syncModifier(view, isLinkModifier(event));
        return false;
      },
      keyup(event, view) {
        syncModifier(view, isLinkModifier(event));
        return false;
      },
      // A modifier released outside the window never reaches keyup, which
      // would otherwise leave the editor stuck showing links as clickable.
      blur(_event, view) {
        syncModifier(view, false);
        return false;
      },
    }),
  ];
}
