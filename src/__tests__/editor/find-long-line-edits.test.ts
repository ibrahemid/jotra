import { describe, it, expect } from "vitest";
import { EditorState } from "@codemirror/state";
import { SearchQuery } from "@codemirror/search";
import { MatchIndex } from "../../editor/search/match-index";
import { createQueryScanner, type ScanLimits } from "../../editor/search/scanner";

const LIMITS: ScanLimits = { window: 4096, reach: 256, longLine: 4096, clusterMargin: 64, editRead: 8192 };
const SINGLE_LINE = `{"items":[${Array.from({ length: 40_000 }, (_, i) => `{"id":${i},"name":"café ${i}"}`).join(",")}]}`;

function reference(state: EditorState, query: SearchQuery): { from: number; to: number }[] {
  const out: { from: number; to: number }[] = [];
  const cursor = query.getCursor(state);
  for (let step = cursor.next(); !step.done; step = cursor.next()) out.push({ from: step.value.from, to: step.value.to });
  return out;
}

describe("an edit in a long line, for a whole-word pattern", () => {
  const cases = [
    { name: "with no match on the line", search: "qx\\w+", before: 0 },
    { name: "with every match on the line turned down", search: "am\\w", before: 0 },
    { name: "with one match at the line's start", search: "items", before: 1 },
  ];

  for (const { name, search, before } of cases) {
    it(`${name}: reads only around the edit`, () => {
      const query = new SearchQuery({ search, regexp: true, wholeWord: true });
      let state = EditorState.create({ doc: SINGLE_LINE });
      const index = new MatchIndex(createQueryScanner(query, LIMITS)!);
      index.advance(state, Infinity);
      expect(index.count).toBe(before);

      for (const at of [Math.floor(state.doc.length / 2), state.doc.length - 3, 7, Math.floor(state.doc.length / 3)]) {
        const tr = state.update({ changes: { from: at, insert: " qxjzv names " } });
        index.applyChanges(tr.changes, tr.startState.doc, tr.state);
        state = tr.state;
        expect(index.settled, `edit at ${at}`).toBe(true);
      }
      expect(index.ranges()).toEqual(reference(state, query));
    });
  }
});
