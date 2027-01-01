import { Show, createEffect, createMemo, createSignal, onCleanup, untrack, type JSX } from "solid-js";
import type { BufferDocument } from "../../types/buffer";
import PaneGroup from "../Editor/PaneGroup";
import PreviewPane from "./PreviewPane";
import PreviewSplit from "./PreviewSplit";
import { configStore } from "../../stores/global/config";
import { rendererRegistry } from "../../stores/global/renderer-registry";
import { useWindow } from "../WindowProvider/WindowProvider";
import { contentTypeForBuffer } from "../../lib/content-type";
import { createPaneBuffers } from "../../lib/use-pane-buffer";
import { otherPane, type PaneId } from "../../lib/pane-layout";
import {
  defaultSplit,
  markdownDefaultLayout,
  type LayoutMode,
} from "../../lib/preview-layout";
import "./preview-chrome.css";

interface Props {
  // Nullable: the layout is always mounted (so the preview iframe element is
  // never torn down — see PreviewPane), even between buffers / when none is
  // open. A null buffer parks the preview blank. It is the focused pane's
  // tab: the editor slot holds both panes (ADR-056).
  buffer: BufferDocument | null;
}

const SOURCE_LAYOUT: LayoutMode = { kind: "source" };

export default function PreviewLayout(props: Props) {
  const win = useWindow();
  let containerEl: HTMLDivElement | undefined;
  // id → renderable-at-resolution. Resolve a buffer's layout on first sight
  // and again only on the non-renderable → renderable transition (#122: a
  // scratch buffer renamed .txt → .md). A buffer resolved while renderable
  // is never re-resolved, so a user's manual layout choice is never clobbered.
  const resolvedRenderable = new Map<string, boolean>();

  const bufferOf = createPaneBuffers(() => props.buffer);

  /** Whether `pane`'s tab asks for its preview in place of its editor. */
  function asksForPreview(pane: PaneId): boolean {
    const buf = bufferOf(pane);
    if (!buf) return false;
    const ct = contentTypeForBuffer(buf);
    if (!rendererRegistry.hasRenderer(ct) || win.layout.get(buf.id, ct).kind !== "preview") return false;
    return win.editor.forPane(pane).readFailure()?.bufferId !== buf.id;
  }

  // The pane the one preview belongs to (ADR-056). It follows focus, except
  // that a pane in Preview keeps it while the other pane has no use for it, or
  // shows the same file: the source stays editable beside its preview.
  const previewPane = createMemo<PaneId>((previous) => {
    const focused = win.panes.focused();
    if (!win.panes.isSplit()) return focused;
    const other = otherPane(focused);
    if (!asksForPreview(other)) return focused;
    if (asksForPreview(focused)) {
      const sameFile = bufferOf(focused)?.id === bufferOf(other)?.id;
      return sameFile ? previous : focused;
    }
    const shown = bufferOf(focused);
    const besideEditor = shown !== null && win.layout.get(shown.id, contentTypeForBuffer(shown)).kind === "split";
    return besideEditor && rendererRegistry.hasRenderer(contentTypeForBuffer(shown)) ? focused : other;
  }, untrack(win.panes.focused));
  const shownBuffer = createMemo(() => bufferOf(previewPane()));

  const contentType = createMemo(() => {
    const buf = shownBuffer();
    return buf ? contentTypeForBuffer(buf) : null;
  });
  const renderable = createMemo(() => {
    const ct = contentType();
    return ct !== null && rendererRegistry.hasRenderer(ct);
  });
  const layout = createMemo<LayoutMode>(() => {
    const buf = shownBuffer();
    return buf ? win.layout.get(buf.id, contentType()) : SOURCE_LAYOUT;
  });

  // Resolve initial layout: persisted (source-backed) → content-type config
  // default (if renderable) → source. Re-runs on rename so a buffer that
  // becomes renderable picks up its content-type default without a reopen.
  createEffect(() => {
    resolveLayout(bufferOf("left"));
    if (win.panes.isSplit()) resolveLayout(bufferOf("right"));
  });

  function resolveLayout(buf: BufferDocument | null) {
    if (!buf) return;
    const canRender = rendererRegistry.hasRenderer(contentTypeForBuffer(buf));
    const prev = resolvedRenderable.get(buf.id);
    if (prev === undefined || (prev === false && canRender)) {
      resolvedRenderable.set(buf.id, canRender);
      void initLayout(buf);
    }
  }

  async function initLayout(buf: BufferDocument) {
    const ct = contentTypeForBuffer(buf);
    if (!rendererRegistry.hasRenderer(ct)) {
      win.layout.setLocal(buf.id, { kind: "source" });
      return;
    }
    if (buf.source_path) {
      const persisted = await win.layout.hydrate(buf.source_path, ct);
      if (persisted) {
        win.layout.setLocal(buf.id, persisted);
        return;
      }
    }
    const cfg = configStore.config().preview;
    if (ct === "markdown") {
      win.layout.setLocal(buf.id, markdownDefaultLayout(cfg.default_layout_markdown));
      return;
    }
    const def = cfg.default_layout_html;
    const resolved: LayoutMode =
      def === "split" ? defaultSplit() : def === "preview" ? { kind: "preview" } : { kind: "source" };
    win.layout.setLocal(buf.id, resolved);
  }

  function setRatioLive(ratio: number) {
    const buf = shownBuffer();
    const current = layout();
    if (buf && current.kind === "split") {
      win.layout.setLocal(buf.id, { ...current, ratio });
    }
  }

  function commitRatio() {
    const buf = shownBuffer();
    if (buf) win.layout.set(buf.id, buf.source_path, layout());
  }

  const previewIntent = () => {
    const k = layout().kind;
    return k === "split" || k === "preview";
  };
  // A note whose file could not be read has nothing to render; the editor's
  // slot carries the reason and takes the whole pane.
  const readFailed = () => {
    const failure = win.editor.forPane(previewPane()).readFailure();
    return failure !== null && failure.bufferId === shownBuffer()?.id;
  };
  const previewable = () => renderable() && !readFailed();
  // Whether a real preview is shown: a preview-intent layout on a renderable
  // buffer. Drives the persistent PreviewPane's `active` flag — when false the
  // iframe parks blank (it is never removed; teardown freezes the webview).
  const showsIframe = () => previewIntent() && previewable();
  // Recognized content type but no registered renderer: the user reached a
  // preview layout (e.g. via the cycle keymap, which doesn't renderer-check).
  // Show a friendly note in the pane slot — never a blank iframe.
  const showsUnsupportedNote = () =>
    previewIntent() && !renderable() && contentType() !== null;
  const isSplit = () => layout().kind === "split";
  const orientation = () => {
    const l = layout();
    return l.kind === "split" ? l.orientation : "vertical";
  };

  // With both panes showing, Preview covers its own pane's editor: the slot is
  // laid over that pane's body, under its strip and its bar, and never moves in
  // the document (#124).
  const coveredPane = createMemo<PaneId | null>(() =>
    win.panes.isSplit() && layout().kind === "preview" && showsIframe() ? previewPane() : null,
  );
  const [bodies, setBodies] = createSignal<Record<PaneId, HTMLDivElement | null>>({ left: null, right: null });
  const [coverBox, setCoverBox] = createSignal<JSX.CSSProperties>({});
  createEffect(() => {
    const pane = coveredPane();
    const body = pane === null ? null : bodies()[pane];
    const container = containerEl;
    if (!body || !container) return;
    const measure = () => {
      const outer = container.getBoundingClientRect();
      const inner = body.getBoundingClientRect();
      setCoverBox({
        left: `${inner.left - outer.left}px`,
        top: `${inner.top - outer.top}px`,
        width: `${inner.width}px`,
        height: `${inner.height}px`,
      });
    };
    measure();
    if (typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(measure);
    observer.observe(body);
    observer.observe(container);
    onCleanup(() => observer.disconnect());
  });

  const editorStyle = (): JSX.CSSProperties => {
    const l = layout();
    // Hide the editor only when a real preview pane is showing. A
    // preview-intent layout on an unrenderable buffer keeps the editor
    // visible alongside the "no preview" note.
    if (l.kind === "preview" && showsIframe() && coveredPane() === null) return { display: "none" };
    // Only reserve split width when a preview pane actually shows. A split
    // layout on an unrenderable buffer (e.g. .md renamed back to .txt) must
    // give the editor full width, not leave an empty pane gap.
    if (l.kind === "split" && previewable()) {
      return { "flex-grow": "0", "flex-shrink": "0", "flex-basis": `${l.ratio * 100}%` };
    }
    return { "flex-grow": "1", "flex-basis": "0" };
  };

  return (
    <div
      class="preview-layout"
      classList={{ "is-horizontal": orientation() === "horizontal" }}
      ref={containerEl}
    >
      <div class="preview-editor-slot" style={editorStyle()}>
        <PaneGroup
          focusedBuffer={props.buffer}
          coveredPane={coveredPane()}
          onBody={(pane, el) => setBodies((prev) => ({ ...prev, [pane]: el }))}
        />
      </div>

      <Show when={isSplit() && previewable()}>
        <PreviewSplit
          orientation={orientation()}
          ratio={layout().kind === "split" ? (layout() as { ratio: number }).ratio : 0.5}
          container={() => containerEl}
          onResize={setRatioLive}
          onCommit={commitRatio}
        />
      </Show>

      {/* The preview pane slot is ALWAYS in the DOM so its iframe is never torn
          down (jotra-preview:// teardown freezes the macOS webview, #124). It is
          hidden when no preview shows, and again while the folder graph covers
          the note; the pane parks the iframe on a blank doc. */}
      <div
        class="preview-pane-slot"
        classList={{ "is-hidden": !showsIframe(), "is-covering": coveredPane() !== null }}
        style={coveredPane() === null ? undefined : coverBox()}
        hidden={win.folderGraph.isOpen()}
      >
        <PreviewPane
          buffer={shownBuffer()}
          pane={previewPane()}
          contentType={contentType()}
          isActive={showsIframe()}
          isSplit={isSplit() && previewable()}
        />
      </div>

      <Show when={showsUnsupportedNote()}>
        <div class="preview-pane-slot preview-unsupported">
          <span>No preview available for this file type.</span>
        </div>
      </Show>
    </div>
  );
}
