import {
  autocompletion,
  completionKeymap,
  type Completion,
  type CompletionContext,
  type CompletionResult,
} from "@codemirror/autocomplete";
import { keymap, type EditorView } from "@codemirror/view";
import { Facet, Prec, type Extension } from "@codemirror/state";
import { isInsideCode, isInsideFrontmatter } from "./link-layer";
import { MAX_NORMAL_LINE_LENGTH } from "./large-file";

/** One note a completion can offer. */
export interface NoteName {
  path: string;
  /** The note's file name without the extension. */
  name: string;
}

/**
 * Where the names come from, injected so this file reaches no store and no
 * service. An empty query asks for the files to offer on a bare `[[`.
 */
export interface WikilinkCompleteDeps {
  candidates(query: string): Promise<NoteName[]>;
}

/**
 * The text between an open `[[` and the cursor, or null when the cursor is
 * not in the name of a link.
 *
 * Only the line the cursor is on is read: a wikilink does not span lines, and
 * a scan bounded by the line cannot be made expensive by a long document. A
 * `]]` between the brackets and the cursor closes the link, and a `#` or a `|`
 * ends the name, so a cursor behind one completes nothing.
 */
export function wikilinkQueryAt(line: string, column: number): string | null {
  const before = line.slice(0, column);
  const open = before.lastIndexOf("[[");
  if (open === -1) return null;
  const inner = before.slice(open + 2);
  if (inner.includes("]]") || /[[#|]/.test(inner)) return null;
  return inner;
}

/**
 * Where the name the cursor at `column` is in ends, and whether its link is
 * closed.
 *
 * The name runs on to its heading, its label or the close; in a table the bar
 * of a label has a backslash in front. A link with no `]]` before the next `[[`
 * is open, and what is behind the cursor is not a part of it.
 */
function restOfName(line: string, column: number): { end: number; isClosed: boolean } {
  const rest = line.slice(column);
  const close = rest.indexOf("]]");
  if (close === -1 || rest.slice(0, close).includes("[[")) return { end: column, isClosed: false };
  return { end: column + rest.search(/#|\\?\||\]\]/), isClosed: true };
}

/**
 * Completes a `[[` from the note names the index holds.
 *
 * The completion inserts the note's name, not its path: a name is what a
 * wikilink is written with, and the resolver takes it from there.
 */
export function wikilinkCompletionSource(deps: WikilinkCompleteDeps) {
  return async (context: CompletionContext): Promise<CompletionResult | null> => {
    const line = context.state.doc.lineAt(context.pos);
    // A line past the per-line limit is drawn without links, so it offers none.
    if (line.length > MAX_NORMAL_LINE_LENGTH) return null;
    const column = context.pos - line.from;
    const query = wikilinkQueryAt(line.text, column);
    if (query === null) return null;
    // A wikilink written inside code is an example of the syntax, and one in
    // frontmatter is a property value the index holds no link for. Offering
    // note names in either puts a list over text that is not a destination.
    if (isInsideCode(context.state, context.pos)) return null;
    if (isInsideFrontmatter(context.state, context.pos)) return null;

    const hits = await deps.candidates(query);
    if (hits.length === 0) return null;
    return {
      from: context.pos - query.length,
      to: line.from + restOfName(line.text, column).end,
      options: hits.map((hit) => ({
        label: hit.name,
        detail: hit.path,
        type: "text",
        apply: applyName,
      })),
      // The list is ranked by the index; re-filtering here would reorder it.
      filter: false,
    };
  };
}

/**
 * Writes the chosen name in place of the one the link has, and closes the link.
 *
 * `closeBrackets` pairs a typed `[[` and leaves the `]]` already written, but a
 * pasted or re-opened `[[` has none, and a completion that inserted only the
 * name would leave the link unclosed. The close is written when it is not
 * already there, and the caret lands after it either way. A link that goes on
 * with a heading or a label keeps it, and the caret stays in front of it.
 */
function applyName(view: EditorView, completion: Completion, from: number, to: number): void {
  const line = view.state.doc.lineAt(to);
  const { isClosed } = restOfName(line.text, to - line.from);
  const isAtClose = isClosed && line.text.startsWith("]]", to - line.from);
  const insert = isClosed ? completion.label : `${completion.label}]]`;
  view.dispatch({
    changes: { from, to, insert },
    selection: { anchor: from + insert.length + (isAtClose ? 2 : 0) },
    userEvent: "input.complete",
  });
}

/** Whether the `[[` completion offers names in this state. */
const wikilinkCompletionOn = Facet.define<boolean, boolean>({
  combine: (values) => values.some(Boolean),
});

/**
 * The `[[` completion's list, state and typing timer, installed once for the
 * life of a view and offering nothing until `wikilinkCompletionForFile` turns
 * it on.
 */
export function wikilinkCompletion(deps: WikilinkCompleteDeps): Extension {
  const source = wikilinkCompletionSource(deps);
  return autocompletion({
    override: [
      (context: CompletionContext) =>
        context.state.facet(wikilinkCompletionOn) ? source(context) : null,
    ],
    defaultKeymap: false,
    activateOnTyping: true,
  });
}

/**
 * Turns the `[[` completion on for a file type: the gate and the keys that
 * drive the list. Neither holds a timer, so a compartment may add and drop it.
 */
export const wikilinkCompletionForFile: Extension = [
  wikilinkCompletionOn.of(true),
  Prec.highest(keymap.of(completionKeymap)),
];
