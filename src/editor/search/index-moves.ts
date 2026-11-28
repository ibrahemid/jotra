import type { EditorState } from "@codemirror/state";
import { SearchCursor, type SearchQuery } from "@codemirror/search";
import { lowerBound, type MatchList } from "./match-index";
import { foldCodePoints, foldQuery, makeWordTest, unquoteReplacement, unquoteSearch } from "./scanner";

export interface MatchRange {
  from: number;
  to: number;
}

export interface Replacement {
  from: number;
  to: number;
  insert: string;
}

const NON_ASCII = /[^\x00-\x7f]/;

function splitsPairAt(state: EditorState, pos: number): boolean {
  if (pos <= 0 || pos >= state.doc.length) return false;
  const pair = state.doc.sliceString(pos - 1, pos + 1);
  const high = pair.charCodeAt(0);
  const low = pair.charCodeAt(1);
  return high >= 0xd800 && high < 0xdc00 && low >= 0xdc00 && low < 0xe000;
}

function firstMatch(cursor: Iterator<MatchRange>): MatchRange | null {
  const step = cursor.next();
  return step.done ? null : { from: step.value.from, to: step.value.to };
}

/**
 * The match `findNext` selects for a string query, taken from the document's
 * full match list instead of a cursor reading up to it, or undefined when
 * only the cursor can tell.
 *
 * A cursor started at the selection reads as the list's chain does once it
 * is `margin` code units past its start; one stopped at a clip reads as an
 * unclipped one up to `margin` before the clip. Both are run only over the
 * stretches where they may differ, each at most `2 * margin` plus twice the
 * folded query long.
 */
export function nextStringMatch(
  state: EditorState,
  query: SearchQuery,
  matches: MatchList,
  margin: number,
): MatchRange | null | undefined {
  const count = matches.from.length;
  const length = state.doc.length;
  const pos = state.selection.main.to;
  if (count === 0 || query.regexp || query.test || splitsPairAt(state, pos)) return undefined;
  const span = 2 * foldQuery(query).length;
  const at = lowerBound(matches.from, pos);
  if (at > 0 && matches.to[at - 1] > pos) return undefined;

  const reach = Math.min(length, pos + span + 2 * margin);
  const near = firstMatch(query.getCursor(state, pos, reach));
  if (near && (near.to + margin < reach || reach === length)) return near;
  if (reach < length && at < count) {
    if (matches.from[at] < pos + margin) return undefined;
    return { from: matches.from[at], to: matches.to[at] };
  }

  const end = Math.min(length, pos + unquoteSearch(query).length);
  let wrapped: MatchRange | null;
  if (end === length || matches.to[0] + margin < end) {
    wrapped = { from: matches.from[0], to: matches.to[0] };
  } else {
    const start = Math.max(0, end - 2 * margin - span);
    wrapped = firstMatch(start === 0 ? query.getCursor(state, 0, end) : clippedCursor(state, query, start, end, margin));
  }
  return wrapped && wrapped.from === pos && wrapped.to === pos ? null : wrapped;
}

/** The string cursor `findNext` runs, started at `start` and taking only matches from `start + margin` on. */
function clippedCursor(
  state: EditorState,
  query: SearchQuery,
  start: number,
  end: number,
  margin: number,
): SearchCursor {
  const words = query.wholeWord ? makeWordTest(state.doc, state.charCategorizer(state.selection.main.head)) : null;
  const floor = start + margin;
  return new SearchCursor(
    state.doc,
    unquoteSearch(query),
    start,
    end,
    query.caseSensitive ? undefined : (text) => text.toLowerCase(),
    (from, to, buffer, bufferPos) => from >= floor && (!words || words(from, to, buffer, bufferPos)),
  );
}

/**
 * The changes `replaceAll` makes for a string query, from the full match
 * list: every match that starts and ends on whole folded code points.
 */
export function stringReplacements(state: EditorState, query: SearchQuery, matches: MatchList): Replacement[] | undefined {
  if (query.regexp || query.test) return undefined;
  const folded = foldQuery(query);
  const insert = unquoteReplacement(query);
  const changes: Replacement[] = [];
  for (let i = 0; i < matches.from.length; i++) {
    const from = matches.from[i];
    const to = matches.to[i];
    const text = state.doc.sliceString(from, to);
    if (NON_ASCII.test(text) && foldCodePoints(text, query.caseSensitive) !== folded) continue;
    changes.push({ from, to, insert });
  }
  return changes;
}
