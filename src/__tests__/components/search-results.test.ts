import { describe, it, expect } from "vitest";
import { buildSearchRows, highlightLiteral } from "../../components/Sidebar/search-results";
import type { SearchHit } from "../../services/tauri";
import type { BufferDocument } from "../../types/buffer";

let n = 0;
function buf(overrides: Partial<BufferDocument> = {}): BufferDocument {
  n++;
  return {
    id: overrides.id ?? `b-${n}`,
    title: overrides.title ?? `Buffer ${n}`,
    filename: overrides.filename ?? `b-${n}.md`,
    status: overrides.status ?? "active",
    language: overrides.language ?? null,
    source_path: overrides.source_path ?? null,
    cursor_pos: 0,
    scroll_pos: 0,
    tab_order: n,
    created_at: new Date().toISOString(),
    updated_at: new Date().toISOString(),
    closed_at: overrides.closed_at ?? null,
    read_only: overrides.read_only ?? false,
    size_bytes: overrides.size_bytes ?? 0,
    line_ending: "lf",
    encoding: "UTF-8",
  };
}

function hit(overrides: Partial<SearchHit> = {}): SearchHit {
  return {
    buffer_id: overrides.buffer_id ?? "h",
    title: overrides.title ?? "hit.md",
    line: overrides.line !== undefined ? overrides.line : 1,
    snippet: overrides.snippet ?? [{ text: "snippet", matched: false }],
  };
}

describe("buildSearchRows", () => {
  it("maps backend hits to rows and tags their source", () => {
    const open = buf({ id: "o", title: "open.md", status: "active" });
    const old = buf({ id: "h", title: "old.md", status: "history" });
    const rows = buildSearchRows(
      [hit({ buffer_id: "o", title: "open.md", line: 3 }), hit({ buffer_id: "h", title: "old.md", line: null })],
      "term",
      [open],
      [old],
    );
    expect(rows.map((r) => [r.id, r.source, r.line])).toEqual([
      ["o", "active", 3],
      ["h", "history", null],
    ]);
  });

  it("keeps a large/binary buffer findable by title even though it is never indexed", () => {
    // The classic regression: indexing is gated on size, so a big buffer is
    // absent from FTS hits and must still surface via the title pass.
    const huge = buf({ id: "big", title: "huge-log.txt", status: "active", size_bytes: 99_000_000 });
    const rows = buildSearchRows([], "huge", [huge], []);
    expect(rows).toHaveLength(1);
    expect(rows[0].id).toBe("big");
    expect(rows[0].line).toBeNull();
    expect(rows[0].segments.some((s) => s.matched)).toBe(true);
  });

  it("does not duplicate a buffer already present as a backend hit", () => {
    const open = buf({ id: "dup", title: "dup-report.md", status: "active" });
    const rows = buildSearchRows(
      [hit({ buffer_id: "dup", title: "dup-report.md", line: 5 })],
      "report",
      [open],
      [],
    );
    expect(rows).toHaveLength(1);
    expect(rows[0].line).toBe(5);
  });

  it("returns only backend hits for an empty query", () => {
    const rows = buildSearchRows([hit({ buffer_id: "x" })], "", [buf()], [buf()]);
    expect(rows.map((r) => r.id)).toEqual(["x"]);
  });

  it("finds a tab whose name is stored decomposed by its composed query, with the word marked", () => {
    const title = "\u00c5ngstr\u00f6m.md".normalize("NFD");
    const rows = buildSearchRows([], "\u00e5ngstr\u00f6m", [buf({ id: "nfd", title })], []);
    expect(rows.map((r) => [r.id, r.segments])).toEqual([
      [
        "nfd",
        [
          { text: "\u00c5ngstr\u00f6m", matched: true },
          { text: ".md", matched: false },
        ],
      ],
    ]);
  });

  it("finds a name in either Unicode form by a query in the other, open or in Recent", () => {
    for (const name of ["\ud68c\uc758\ub85d", "\u0622\u062e\u0631 \u0623\u062d\u0645\u062f", "\u00c9MILE"]) {
      const open = buf({ id: "open", title: `${name}.md`.normalize("NFD") });
      const closed = buf({ id: "closed", title: `${name}.txt`.normalize("NFC"), status: "history" });
      for (const query of [name.normalize("NFC"), ` ${name.normalize("NFD")} `]) {
        const rows = buildSearchRows([], query, [open], [closed]);
        expect(rows.map((r) => [r.id, r.source])).toEqual([
          ["open", "active"],
          ["closed", "history"],
        ]);
      }
    }
  });

  it("keeps an accented letter apart from its base letter in both forms", () => {
    const composed = buf({ title: "\u00e9t\u00e9" });
    const decomposed = buf({ title: "\u00e9t\u00e9".normalize("NFD") });
    expect(buildSearchRows([], "e", [composed, decomposed], [])).toEqual([]);
  });
});

describe("highlightLiteral", () => {
  it("splits text around case-insensitive query occurrences", () => {
    expect(highlightLiteral("Report Draft report", "report")).toEqual([
      { text: "Report", matched: true },
      { text: " Draft ", matched: false },
      { text: "report", matched: true },
    ]);
  });

  it("returns the whole text unmatched for an empty query", () => {
    expect(highlightLiteral("anything", "  ")).toEqual([{ text: "anything", matched: false }]);
  });

  it("returns the whole text unmatched when there is no occurrence", () => {
    expect(highlightLiteral("nothing here", "zzz")).toEqual([
      { text: "nothing here", matched: false },
    ]);
  });

  it("marks the same run in a decomposed text and a composed one", () => {
    const text = "Le caf\u00e9, le CAF\u00c9";
    const marked = [
      { text: "Le ", matched: false },
      { text: "caf\u00e9", matched: true },
      { text: ", le ", matched: false },
      { text: "CAF\u00c9", matched: true },
    ];
    for (const form of ["NFC", "NFD"] as const) {
      expect(highlightLiteral(text.normalize(form), "caf\u00e9")).toEqual(marked);
      expect(highlightLiteral(text, "caf\u00e9".normalize(form))).toEqual(marked);
    }
  });

  it("marks the letters typed after one that lowercases to two", () => {
    expect(highlightLiteral("\u0130\u015f notlar\u0131", "not")).toEqual([
      { text: "\u0130\u015f ", matched: false },
      { text: "not", matched: true },
      { text: "lar\u0131", matched: false },
    ]);
    expect(highlightLiteral("\u0130\u0130\u0130", "\u0130")).toEqual([
      { text: "\u0130", matched: true },
      { text: "\u0130", matched: true },
      { text: "\u0130", matched: true },
    ]);
  });

  it("keeps the vowel marks on a letter with the letter", () => {
    expect(highlightLiteral("\u0645\u064f\u0644\u0627", "\u0645")).toEqual([
      { text: "\u0645\u064f", matched: true },
      { text: "\u0644\u0627", matched: false },
    ]);
    expect(highlightLiteral("\u0915\u093f\u0924\u093e\u092c", "\u0915")).toEqual([
      { text: "\u0915\u093f", matched: true },
      { text: "\u0924\u093e\u092c", matched: false },
    ]);
  });

  it("shows every letter once when a query starts on a vowel mark", () => {
    const text = "\u0645\u064f\u0645\u064f\u0645\u064f";
    expect(highlightLiteral(text, "\u064f\u0645").map((s) => s.text).join("")).toBe(text);
    expect(highlightLiteral("\u0645\u064f\u064f", "\u064f")).toEqual([
      { text: "\u0645\u064f\u064f", matched: true },
    ]);
  });
});
