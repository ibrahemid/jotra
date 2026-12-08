import { createMemo, Show } from "solid-js";
import { configStore } from "../../stores/global/config";
import { spellingStore } from "../../stores/global/spelling";
import { isMenuOpenFor, showAnchoredMenu, type MenuItem } from "../ContextMenu/ContextMenu";
import { openSettings } from "../SettingsModal/state";
import { useWindow } from "../WindowProvider/WindowProvider";
import { openSpellingPreview } from "./SpellingPreview";
import "./SpellingChip.css";

export default function SpellingChip() {
  const win = useWindow();
  let chip: HTMLButtonElement | undefined;

  const shown = createMemo(() => win.editor.currentBufferId() !== null && win.editor.spellingEligible());
  const enabled = createMemo(() => configStore.config().spelling.enabled);
  const flagged = createMemo(() => (enabled() ? spellingStore.count() : 0));

  const label = createMemo(() => {
    if (!enabled()) return "Spelling off";
    return flagged() > 0 ? `${flagged()} flagged` : "Spelling";
  });

  function openMenu() {
    if (!chip) return;
    const on = enabled();
    const items: MenuItem[] = [
      {
        label: "Spell check",
        checked: on,
        action: () => void configStore.setSpellingEnabled(!on),
      },
    ];
    if (flagged() > 0) items.push({ label: "Review fixes", action: () => openSpellingPreview() });
    items.push({
      label: "Spelling settings",
      separator: true,
      action: () => openSettings("editor", "editor.spelling"),
    });
    showAnchoredMenu(chip.getBoundingClientRect(), items, chip);
  }

  return (
    <Show when={shown()}>
      <button
        ref={chip}
        type="button"
        class="statusbar-chip statusbar-chip--spelling"
        classList={{ "statusbar-chip--spelling-off": !enabled() }}
        aria-haspopup="menu"
        aria-expanded={isMenuOpenFor(chip)}
        onClick={openMenu}
      >
        {label()}
      </button>
    </Show>
  );
}
