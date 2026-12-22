import { vi } from "vitest";

// jsdom lays nothing out. This gives a CodeMirror view the geometry a browser
// would at the current font size: a fixed pane, every character one cell of a
// grid that scales with the font, lines that wrap at the pane's edge, and a
// content box that fills the pane when the document is shorter than it.
const LINE_HEIGHT_EM = 1.6;
const TEXT_HEIGHT_EM = 1.2;
const CHAR_WIDTH_EM = 0.5;

export interface GridLayoutOptions {
  /** The font size the editor is drawn at, in pixels, read on every measurement. */
  fontSize: () => number;
  paneWidth: number;
  paneHeight: number;
}

export interface GridLayout {
  lineHeight(): number;
  charWidth(): number;
  /** How many characters fit across the pane. */
  columns(): number;
  /** The rows a line of `length` characters takes. */
  rowsFor(length: number): number;
}

function rect(left: number, top: number, right: number, bottom: number): DOMRect {
  return { left, top, right, bottom, x: left, y: top, width: right - left, height: bottom - top, toJSON: () => ({}) };
}

function rectList(rects: DOMRect[]): DOMRectList {
  return Object.assign(rects, { item: (index: number) => rects[index] ?? null }) as unknown as DOMRectList;
}

function bounds(rects: readonly DOMRect[]): DOMRect {
  if (rects.length === 0) return rect(0, 0, 0, 0);
  return rect(
    Math.min(...rects.map((r) => r.left)),
    Math.min(...rects.map((r) => r.top)),
    Math.max(...rects.map((r) => r.right)),
    Math.max(...rects.map((r) => r.bottom)),
  );
}

function lineOf(node: Node): HTMLElement | null {
  const element = node.nodeType === Node.ELEMENT_NODE ? (node as HTMLElement) : node.parentElement;
  return element?.closest<HTMLElement>(".cm-line") ?? null;
}

function textOffset(line: HTMLElement, node: Node, offset: number): number {
  const before = document.createRange();
  before.setStart(line, 0);
  before.setEnd(node, offset);
  return before.toString().length;
}

/** Stubs the DOM's measuring calls until `vi.restoreAllMocks()`. */
export function installGridLayout(options: GridLayoutOptions): GridLayout {
  const { paneWidth, paneHeight } = options;
  const lineHeight = () => options.fontSize() * LINE_HEIGHT_EM;
  const textHeight = () => options.fontSize() * TEXT_HEIGHT_EM;
  const charWidth = () => options.fontSize() * CHAR_WIDTH_EM;
  const columns = () => Math.max(1, Math.floor(paneWidth / charWidth()));
  const rowsFor = (length: number) => Math.max(1, Math.ceil(length / columns()));

  const lengthOf = (line: Element) => line.textContent?.length ?? 0;
  const heightOf = (block: Element) =>
    block.classList.contains("cm-line") ? rowsFor(lengthOf(block)) * lineHeight() : 0;

  function topOf(block: Element): number {
    let top = 0;
    for (let prev = block.previousElementSibling; prev; prev = prev.previousElementSibling) top += heightOf(prev);
    return top;
  }

  function documentHeight(content: Element): number {
    let height = 0;
    for (const block of Array.from(content.children)) height += heightOf(block);
    return height;
  }

  // The boxes of the characters from `from` to `to` in a line, one per row
  // they touch; a caret position is a box with no width.
  function spanRects(line: HTMLElement, from: number, to: number): DOMRect[] {
    const cols = columns();
    const lineTop = topOf(line);
    const gap = (lineHeight() - textHeight()) / 2;
    const box = (row: number, fromCol: number, toCol: number) => {
      const top = lineTop + row * lineHeight() + gap;
      return rect(fromCol * charWidth(), top, toCol * charWidth(), top + textHeight());
    };
    if (to <= from) {
      const atRowEnd = from > 0 && from === lengthOf(line) && from % cols === 0;
      const row = atRowEnd ? from / cols - 1 : Math.floor(from / cols);
      const col = from - row * cols;
      return [box(row, col, col)];
    }
    const rects: DOMRect[] = [];
    for (let row = Math.floor(from / cols); row <= Math.floor((to - 1) / cols); row++) {
      const start = row * cols;
      rects.push(box(row, Math.max(from, start) - start, Math.min(to, start + cols) - start));
    }
    return rects;
  }

  function elementRects(element: Element): DOMRect[] {
    if (element.classList.contains("cm-content")) {
      return [rect(0, 0, paneWidth, Math.max(paneHeight, documentHeight(element)))];
    }
    if (element.classList.contains("cm-editor") || element.classList.contains("cm-scroller")) {
      return [rect(0, 0, paneWidth, paneHeight)];
    }
    if (element.classList.contains("cm-line")) {
      const top = topOf(element);
      return [rect(0, top, paneWidth, top + heightOf(element))];
    }
    const line = lineOf(element);
    if (!line) return [rect(0, 0, 0, 0)];
    const from = textOffset(line, element, 0);
    return spanRects(line, from, from + (element.textContent?.length ?? 0));
  }

  function rangeRects(range: Range): DOMRect[] {
    const line = lineOf(range.startContainer);
    if (!line || line !== lineOf(range.endContainer)) return [];
    return spanRects(
      line,
      textOffset(line, range.startContainer, range.startOffset),
      textOffset(line, range.endContainer, range.endOffset),
    );
  }

  vi.spyOn(Element.prototype, "getBoundingClientRect").mockImplementation(function (this: Element) {
    return bounds(elementRects(this));
  });
  vi.spyOn(Element.prototype, "getClientRects").mockImplementation(function (this: Element) {
    return rectList(elementRects(this));
  });
  vi.spyOn(Range.prototype, "getClientRects").mockImplementation(function (this: Range) {
    return rectList(rangeRects(this));
  });
  vi.spyOn(Range.prototype, "getBoundingClientRect").mockImplementation(function (this: Range) {
    return bounds(rangeRects(this));
  });
  vi.spyOn(Element.prototype, "clientWidth", "get").mockImplementation(function (this: Element) {
    return Math.round(elementRects(this)[0]?.width ?? 0);
  });
  vi.spyOn(Element.prototype, "clientHeight", "get").mockImplementation(function (this: Element) {
    return Math.round(elementRects(this)[0]?.height ?? 0);
  });

  // The pane is the scroller; the window has nothing to scroll.
  vi.spyOn(window, "scrollBy").mockImplementation(() => {});

  return { lineHeight, charWidth, columns, rowsFor };
}
