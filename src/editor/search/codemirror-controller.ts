import { EditorSelection, StateEffect } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import {
  SearchQuery,
  setSearchQuery,
  getSearchQuery,
  findNext,
  findPrevious,
  replaceNext,
  replaceAll,
} from "@codemirror/search";
import { findMatches, findMatchesPlugin } from "./find-matches";
import type { MatchRange } from "./index-moves";
import type {
  EditorSearchController,
  MatchState,
  MatchTick,
  SearchTerm,
} from "./types";

const EMPTY_STATE: MatchState = { current: 0, total: 0, capped: false };

// @codemirror/search's announceMatch, which it does not export.
const ANNOUNCE_MARGIN = 30;
const ANNOUNCE_BREAK = /[\s.,:;?!]/;

function announceMatch(view: EditorView, { from, to }: MatchRange) {
  const line = view.state.doc.lineAt(from);
  const lineEnd = view.state.doc.lineAt(to).to;
  const start = Math.max(line.from, from - ANNOUNCE_MARGIN);
  const end = Math.min(lineEnd, to + ANNOUNCE_MARGIN);
  let text = view.state.sliceDoc(start, end);
  if (start !== line.from) {
    for (let i = 0; i < ANNOUNCE_MARGIN; i++) {
      if (!ANNOUNCE_BREAK.test(text[i + 1]) && ANNOUNCE_BREAK.test(text[i])) {
        text = text.slice(i);
        break;
      }
    }
  }
  if (end !== lineEnd) {
    for (let i = text.length - 1; i > text.length - ANNOUNCE_MARGIN; i--) {
      if (!ANNOUNCE_BREAK.test(text[i - 1]) && ANNOUNCE_BREAK.test(text[i])) {
        text = text.slice(0, i);
        break;
      }
    }
  }
  return EditorView.announce.of(
    `${view.state.phrase("current match")}. ${text} ${view.state.phrase("on line")} ${line.number}.`,
  );
}

export function createCodeMirrorSearchController(
  getView: () => EditorView | null,
): EditorSearchController {
  function toQuery(term: SearchTerm): SearchQuery {
    return new SearchQuery({
      search: term.query,
      caseSensitive: term.caseSensitive,
      wholeWord: term.wholeWord,
      regexp: term.regexp,
      replace: term.replace,
    });
  }

  function setQuery(term: SearchTerm) {
    const view = getView();
    if (!view) return;
    const query = toQuery(term.query.trim().length > 0 ? term : { ...term, query: "" });
    // The count lives in a plugin the editor installs; a view built without it
    // gets it with the first query, the way @codemirror/search adds its own
    // state on first use.
    const effects: StateEffect<unknown>[] = [setSearchQuery.of(query)];
    if (!view.plugin(findMatchesPlugin)) effects.push(StateEffect.appendConfig.of(findMatches()));
    view.dispatch({ effects });
  }

  // CodeMirror's commands open their own panel for a query that does not
  // compile, and walk the whole document for one that matches nothing. Neither
  // is a move Find makes.
  function canMove(view: EditorView): boolean {
    if (!getSearchQuery(view.state).valid) return false;
    return !view.plugin(findMatchesPlugin)?.foundNothing();
  }

  // A string query's moves come from the match list the count keeps, so
  // they cost the same however far the match is; the others use CodeMirror's.
  function next() {
    const view = getView();
    if (!view || !canMove(view)) return;
    const found = view.plugin(findMatchesPlugin)?.nextMatch();
    if (found === undefined) {
      findNext(view);
    } else if (found) {
      const selection = EditorSelection.single(found.from, found.to);
      view.dispatch({
        selection,
        effects: [announceMatch(view, found), EditorView.scrollIntoView(selection.main)],
        userEvent: "select.search",
      });
    }
  }

  function previous() {
    const view = getView();
    if (view && canMove(view)) findPrevious(view);
  }

  function replaceCurrent() {
    const view = getView();
    if (view && canMove(view)) replaceNext(view);
  }

  function replaceEvery() {
    const view = getView();
    if (!view || !canMove(view) || view.state.readOnly) return;
    const changes = view.plugin(findMatchesPlugin)?.replaceAllChanges();
    if (changes === undefined) {
      replaceAll(view);
    } else if (changes.length) {
      view.dispatch({
        changes,
        effects: EditorView.announce.of(view.state.phrase("replaced $ matches", changes.length) + "."),
        userEvent: "input.replace.all",
      });
    }
  }

  function matchState(): MatchState {
    const view = getView();
    return view?.plugin(findMatchesPlugin)?.matchState() ?? EMPTY_STATE;
  }

  function matchPositions(limit: number): MatchTick[] {
    const view = getView();
    return view?.plugin(findMatchesPlugin)?.ticks(limit) ?? [];
  }

  function clear() {
    const view = getView();
    if (!view) return;
    view.dispatch({ effects: setSearchQuery.of(new SearchQuery({ search: "" })) });
  }

  return {
    setQuery,
    next,
    previous,
    replaceCurrent,
    replaceAll: replaceEvery,
    matchState,
    matchPositions,
    clear,
  };
}
