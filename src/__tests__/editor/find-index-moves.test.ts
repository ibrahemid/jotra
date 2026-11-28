import { describe, it, expect, afterEach, vi } from "vitest";
import { EditorState, EditorSelection } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { SearchCursor, SearchQuery, replaceAll, search, setSearchQuery } from "@codemirror/search";
import { createCodeMirrorSearchController } from "../../editor/search/codemirror-controller";
import { findMatchesPlugin } from "../../editor/search/find-matches";
import { nextStringMatch, stringReplacements, type MatchRange } from "../../editor/search/index-moves";
import { MatchIndex, type MatchList } from "../../editor/search/match-index";
import { createQueryScanner } from "../../editor/search/scanner";
import type { SearchTerm } from "../../editor/search/types";

interface LibraryQuery {
  nextMatch(state: EditorState, curFrom: number, curTo: number): MatchRange | null;
  matchAll(state: EditorState, limit: number): { from: number; to: number; precise: boolean }[] | null;
}

// The query object findNext and replaceAll run.
const library = (query: SearchQuery) => (query as unknown as { create(): LibraryQuery }).create();

function matchList(state: EditorState, query: SearchQuery): MatchList {
  const index = new MatchIndex(createQueryScanner(query)!);
  index.advance(state, Infinity);
  const matches = index.completeMatches();
  if (!matches) throw new Error("the index did not finish reading");
  return matches;
}

function prng(seed: number): () => number {
  let a = seed >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = a;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

// Case folding, NFC and NFD forms, combining marks, ligatures, RTL letters
// with harakat, and surrogate pairs.
const ALPHABET = [
  "a", "a", "a", "A", "b", " ", " ", ".", "\n", "x", "x", "i", "f", "e", "E",
  "é", "é", "É", "́", "ﬁ", "İ", "ß", "ss", "Σ", "σ", "ς",
  "ש", "ל", "ו", "ם", "ع", "َ", "ل", "ِ", "😀", "𐐀", "𐐨",
];

function randomText(rand: () => number, length: number): string {
  let out = "";
  for (let i = 0; i < length; i++) out += ALPHABET[Math.floor(rand() * ALPHABET.length)];
  return out;
}

const QUERIES = ["a", "aa", "A a", "x", "é", "é", "e", "i", "fi", "ss", "ß", "σ", "😀", "𐐨", "שלום", "عَل", "ل", "x.\n"];

function stateAt(doc: string, anchor: number, head = anchor): EditorState {
  return EditorState.create({ doc, selection: EditorSelection.single(anchor, head) });
}

describe("Enter from the match list", () => {
  it("selects what findNext selects, at every position and margin", () => {
    let answered = 0;
    let total = 0;
    for (let seed = 1; seed <= 40; seed++) {
      const rand = prng(seed);
      const doc = randomText(rand, 40 + Math.floor(rand() * 160));
      for (const search of QUERIES) {
        for (const mode of [{}, { caseSensitive: true }, { wholeWord: true }]) {
          const query = new SearchQuery({ search: search.replace(/\n/g, "\\n"), ...mode });
          const matches = matchList(stateAt(doc, 0), query);
          if (matches.from.length === 0) continue;
          const heads: [number, number][] = [];
          for (let pos = 0; pos <= doc.length; pos += 1 + Math.floor(rand() * 3)) heads.push([pos, pos]);
          for (let i = 0; i < matches.from.length; i++) heads.push([matches.from[i], matches.to[i]]);
          for (const margin of [4, 256]) {
            for (const [from, to] of heads) {
              const state = stateAt(doc, from, to);
              const found = nextStringMatch(state, query, matches, margin);
              total++;
              if (found === undefined) continue;
              answered++;
              const expected = library(query).nextMatch(state, to, to);
              const context = `seed ${seed}, query ${JSON.stringify(search)} ${JSON.stringify(mode)}, at ${from}-${to}, margin ${margin}`;
              expect(found && { from: found.from, to: found.to }, context).toEqual(
                expected && { from: expected.from, to: expected.to },
              );
            }
          }
        }
      }
    }
    expect(answered / total).toBeGreaterThan(0.9);
  });

  it("reads a bounded stretch however far the next match is", () => {
    const doc = "x ".repeat(400_000) + "needle " + "x ".repeat(10);
    const view = makeView(doc);
    const c = createCodeMirrorSearchController(() => view);
    c.setQuery(term({ query: "needle" }));
    const plugin = view.plugin(findMatchesPlugin)!;
    const bound = 2 * 6 + 2 * 256 + 8;
    const peek = vi.spyOn(SearchCursor.prototype, "peek");
    expect(plugin.nextMatch()).toEqual({ from: 800_000, to: 800_006 });
    expect(peek.mock.calls.length).toBeLessThan(bound);
    peek.mockRestore();
    c.next();
    expect([view.state.selection.main.from, view.state.selection.main.to]).toEqual([800_000, 800_006]);
    const again = vi.spyOn(SearchCursor.prototype, "peek");
    expect(plugin.nextMatch()).toEqual({ from: 800_000, to: 800_006 });
    expect(again.mock.calls.length).toBeLessThan(2 * bound);
  });
});

function term(overrides: Partial<SearchTerm> = {}): SearchTerm {
  return { query: "", caseSensitive: false, wholeWord: false, regexp: false, replace: "", ...overrides };
}

function makeView(doc: string): EditorView {
  const container = document.createElement("div");
  document.body.appendChild(container);
  return new EditorView({ state: EditorState.create({ doc, extensions: [search({ top: true })] }), parent: container });
}

afterEach(() => {
  vi.restoreAllMocks();
  document.body.replaceChildren();
});

describe("Replace All from the match list", () => {
  it("makes the changes replaceAll makes, leaving matches inside a folded code point", () => {
    for (let seed = 1; seed <= 40; seed++) {
      const rand = prng(seed);
      const doc = randomText(rand, 40 + Math.floor(rand() * 160));
      for (const search of QUERIES) {
        for (const mode of [{}, { caseSensitive: true }, { wholeWord: true }]) {
          const query = new SearchQuery({ search: search.replace(/\n/g, "\\n"), replace: "R\\n", ...mode });
          const state = stateAt(doc, 0);
          const expected = (library(query).matchAll(state, 1e9) ?? [])
            .filter((match) => match.precise)
            .map(({ from, to }) => ({ from, to, insert: "R\n" }));
          expect(stringReplacements(state, query, matchList(state, query)), `seed ${seed} ${search}`).toEqual(expected);
        }
      }
    }
  });

  it.each([
    ["ﬁ fi", "i"],
    ["Éé e", "e"],
    ["عَلِ عل", "ل"],
    ["😀 😀", "😀"],
  ])("leaves the same text as replaceAll in %j for %j", (doc, query) => {
    const ours = makeView(doc);
    const theirs = makeView(doc);
    const c = createCodeMirrorSearchController(() => ours);
    c.setQuery(term({ query, replace: "_" }));
    const peek = vi.spyOn(SearchCursor.prototype, "peek");
    expect(ours.plugin(findMatchesPlugin)!.replaceAllChanges()).toBeDefined();
    expect(peek).not.toHaveBeenCalled();
    peek.mockRestore();
    c.replaceAll();
    theirs.dispatch({ effects: setSearchQuery.of(new SearchQuery({ search: query, replace: "_" })) });
    replaceAll(theirs);
    expect(ours.state.doc.toString()).toBe(theirs.state.doc.toString());
  });

  it("inserts the replacement typed after the query", () => {
    const view = makeView("foo foo");
    const c = createCodeMirrorSearchController(() => view);
    c.setQuery(term({ query: "foo" }));
    c.setQuery(term({ query: "foo", replace: "bar" }));
    expect(view.plugin(findMatchesPlugin)!.replaceAllChanges()).toEqual([
      { from: 0, to: 3, insert: "bar" },
      { from: 4, to: 7, insert: "bar" },
    ]);
    c.replaceAll();
    expect(view.state.doc.toString()).toBe("bar bar");
  });
});
