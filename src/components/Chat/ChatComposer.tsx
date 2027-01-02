import { For, Show, createEffect, createMemo, createSignal, onCleanup } from "solid-js";
import Button from "../Button/Button";
import Icon from "../Icon/Icon";
import Tooltip from "../Tooltip/Tooltip";
import MentionPopover, {
  MENTION_LIST_ID,
  mentionRowId,
  type MentionRow,
} from "./MentionPopover";
import ChatConnectionControl from "./ChatConnectionControl";
import { linkStore } from "../../stores/global/link";
import {
  chatStore,
  chipLabel,
  chipRows,
  folderChipLabel,
  noteKeyLabel,
  noteName,
  type Attachment,
  type ChipRow,
} from "../../stores/global/chat";
import { byteLabel, noteCount, sendChatMessage } from "../../commands/chat";
import { isImeComposing } from "../../lib/ime";

/** How long typing settles before the note list is asked again. */
const MENTION_DEBOUNCE_MS = 120;
const MENTION_LIMIT = 8;

/** Names the line that says why the note in front cannot be attached. */
const ADD_REASON_ID = "chat-add-open-note-reason";

/** Whether the note in front can be attached, and why it cannot. */
export type OpenNoteState = "ready" | "unsaved" | "none";

/** The `@` word the caret sits in, or null when it sits in none. */
export function mentionQuery(text: string, caret: number): { query: string; start: number } | null {
  const before = text.slice(0, caret);
  const match = /(?:^|\s)@([^\s@]*)$/.exec(before);
  if (!match) return null;
  return { query: match[1], start: before.length - match[1].length - 1 };
}

/** What a chip says when the pointer rests on it: the whole key, and for a
 * note with unsaved text which of the two versions travels. The chip the tab
 * in front added says so, because nobody picked it (ADR-031 rule 2.5, amended
 * 2026-10-15). */
export function chipTitle(note: Attachment): string {
  const key = noteKeyLabel(note);
  if (note.state === "unreadable") {
    return note.reason ? `${key}: ${note.reason}` : `${key} could not be read.`;
  }
  if (note.dirty) return `Sends the saved version of ${key}`;
  return note.auto ? `From the tab in front: ${key}` : key;
}

/** A pick that was refused: the message it is missing from, why, and the file it
 * named. A folder is refused as one, so its refusal names no file. */
interface RefusedPick {
  message: string;
  reason: string;
  file?: Attachment;
}

/** The file a picked row names, as its chip would carry it. */
function pickedFile(row: Exclude<MentionRow, { kind: "folder" }>): Attachment {
  if (row.kind === "tab") return { path: row.path, name: row.name, bytes: 0 };
  const name = noteName(row.hit.path);
  const key = row.hit.folder ? `${row.hit.folder}/${name}` : name;
  return { path: row.hit.path, name, bytes: 0, key };
}

/** Why a file cannot be sent. Most of Rust's reasons name the file, so the
 * whole path goes in front only where the name is missing or another chip on
 * the row has it too. */
function refusedLine(note: Attachment, reason: string, row: readonly Attachment[]): string {
  const name = chipLabel(note);
  const isShared = row.some((other) => other.path !== note.path && chipLabel(other) === name);
  return reason.includes(name) && !isShared ? reason : `${noteKeyLabel(note)}: ${reason}`;
}

/** One note's chip: what it is, how big it is, and the way back out. */
function NoteChip(props: { note: Attachment }) {
  return (
    <li
      class="chat-chip"
      classList={{
        "is-unreadable": props.note.state === "unreadable",
        "is-dirty": props.note.dirty === true,
        "is-auto": props.note.auto === true,
      }}
    >
      <Icon name="file-text" size={12} />
      <Tooltip label={chipTitle(props.note)}>
        <span class="chat-chip-name">{chipLabel(props.note)}</span>
      </Tooltip>
      <span class="chat-chip-size">{byteLabel(props.note.bytes)}</span>
      <button
        type="button"
        class="chat-chip-remove"
        aria-label={`Remove ${noteName(props.note.path)}`}
        onClick={() => chatStore.detach(props.note.path)}
      >
        <Icon name="x" size={10} />
      </button>
    </li>
  );
}

/** One folder's chip: the notes it brought, which are the notes the message
 * carries, listed where a pointer or the keyboard can reach them. Removing it
 * removes all of them, because picking the folder was one choice. */
function FolderChip(props: { row: Extract<ChipRow, { kind: "folder" }> }) {
  const label = () => folderChipLabel(props.row.folder);
  // The chip shows the folder's own name, so its title is the folders above
  // it, and a folder at the top of the notes folder has none.
  const whole = () => (props.row.folder.includes("/") ? props.row.folder : null);
  return (
    <li class="chat-chip chat-chip-folder">
      <Icon name="folder" size={12} />
      <Show when={whole()} fallback={<span class="chat-chip-name">{label()}</span>}>
        {(title) => (
          <Tooltip label={title()}>
            <span class="chat-chip-name">{label()}</span>
          </Tooltip>
        )}
      </Show>
      <span class="chat-chip-count">{noteCount(props.row.notes.length)}</span>
      <span class="chat-chip-size">{byteLabel(props.row.bytes)}</span>
      <button
        type="button"
        class="chat-chip-remove"
        aria-label={`Remove ${label()}`}
        onClick={() => chatStore.detachFolder(props.row.folder)}
      >
        <Icon name="x" size={10} />
      </button>
      <ul class="chat-chip-notes" aria-label={`Files in ${label()}`}>
        <For each={props.row.notes}>
          {(note) => (
            <li>
              <span class="chat-chip-note-name">{chipLabel(note)}</span>
              <span class="chat-chip-size">{byteLabel(note.bytes)}</span>
            </li>
          )}
        </For>
      </ul>
    </li>
  );
}

/**
 * What the next message carries: the words, the notes, and the model that
 * answers.
 *
 * The chips are the whole of what leaves the machine (ADR-031 rule 2.5), and
 * every one of them got here by a person's action: the note in front when the
 * pane opened, one added from here, or an `@` picked by hand. A folder picked
 * that way is one chip listing the notes it brought, and those notes are what
 * the request carries, one per file.
 */
export default function ChatComposer(props: {
  /** Whether the note in front can be attached, which the pane resolves. */
  openNote: () => OpenNoteState;
  /** Closes the column, which is what Escape does with nothing else pending. */
  onClose: () => void;
  /** Hands the message field to the pane, which focuses it when the column
   * opens. */
  inputRef?: (el: HTMLTextAreaElement) => void;
}) {
  let input: HTMLTextAreaElement | undefined;
  const [rows, setRows] = createSignal<MentionRow[]>([]);
  const [active, setActive] = createSignal(0);
  const [mention, setMention] = createSignal<{ query: string; start: number } | null>(null);
  // Whether a lookup has answered since the list opened (CH-17).
  const [answered, setAnswered] = createSignal(false);
  const [refused, setRefused] = createSignal<RefusedPick | null>(null);
  // The picks whose files are still being read.
  let reading: Promise<unknown> | null = null;
  let debounce: ReturnType<typeof setTimeout> | null = null;

  onCleanup(() => {
    if (debounce !== null) clearTimeout(debounce);
  });

  const busy = () => chatStore.status() === "thinking" || chatStore.status() === "streaming";
  const isOpen = () => mention() !== null;

  /** The chips a send cannot carry, which is what holds Send back. */
  const unreadable = createMemo(() =>
    chatStore.attachments().filter((note) => note.state === "unreadable"),
  );

  /** Which message is in the field: the next one of this chat, or the turn being
   * edited. The row is emptied for another chat, so the count of that tells two
   * chats apart. */
  const messageId = () => `${chatStore.attachGeneration()}/${chatStore.editing() ?? "next"}`;

  /** Why the last pick is missing from the message in the field. A file the row
   * holds after all is spoken for by its chip. */
  const pickLine = (): string | null => {
    const pick = refused();
    if (pick === null || pick.message !== messageId()) return null;
    if (pick.file === undefined) return pick.reason;
    if (chatStore.isAttached(pick.file.path)) return null;
    return refusedLine(pick.file, pick.reason, chatStore.attachments());
  };

  /** Everything the message goes without: the marked chips, the last pick, and
   * the row as a whole. */
  const refusals = createMemo(() => {
    const row = chatStore.attachments();
    const lines = [
      ...unreadable().map((note) =>
        refusedLine(note, note.reason ?? "This file could not be read.", row),
      ),
      pickLine(),
      chatStore.attachRefusal(),
    ];
    return [...new Set(lines.filter((line) => line !== null))];
  });

  function closeMention() {
    if (debounce !== null) {
      clearTimeout(debounce);
      debounce = null;
    }
    setMention(null);
    setRows([]);
    setActive(0);
    setAnswered(false);
  }

  /** Fits the field to what it holds, up to the ceiling the stylesheet sets,
   * past which it scrolls rather than pushing the conversation off the top. */
  function fit(el: HTMLTextAreaElement) {
    el.style.height = "auto";
    el.style.height = `${el.scrollHeight}px`;
  }

  // The draft is also written from outside this component: a send clears it
  // and an edit fills it with a turn. The field follows it either way.
  createEffect(() => {
    chatStore.draft();
    if (input) fit(input);
  });

  // Edit is pressed on a turn, so the field takes the focus the press did
  // not give it, with the caret after the words the turn filled it with. The
  // store writes the draft before it names the turn, which is what puts the
  // caret after the whole of it rather than after the previous draft.
  createEffect(() => {
    if (chatStore.editing() === null || !input) return;
    const end = input.value.length;
    input.focus();
    input.setSelectionRange(end, end);
  });

  function onInput(event: InputEvent & { currentTarget: HTMLTextAreaElement }) {
    const el = event.currentTarget;
    chatStore.setDraft(el.value);
    fit(el);
    const found = mentionQuery(el.value, el.selectionStart);
    if (!found) {
      closeMention();
      return;
    }
    setMention(found);
    setActive(0);
    if (debounce !== null) clearTimeout(debounce);
    debounce = setTimeout(() => {
      debounce = null;
      // A folder is offered above the notes: a query ending in `/` means one,
      // and a folder a plain query names is a row beside the notes it holds.
      // The files open in a tab that the notes index does not hold come last:
      // they are reachable because the editor has them open, not because the
      // folder knows them.
      void Promise.all([
        linkStore.noteFolderCandidates(found.query, MENTION_LIMIT),
        linkStore.noteNameCandidates(found.query, MENTION_LIMIT),
      ]).then(([folders, notes]) => {
        if (!isOpen()) return;
        setRows([
          ...folders.map((hit): MentionRow => ({ kind: "folder", hit })),
          ...notes.map((hit): MentionRow => ({ kind: "note", hit })),
          ...chatStore
            .openTabCandidates(found.query, MENTION_LIMIT)
            .map((tab): MentionRow => ({ kind: "tab", path: tab.path, name: tab.name })),
        ]);
        setAnswered(true);
      });
    }, MENTION_DEBOUNCE_MS);
  }

  /** Takes the `@query` back out of the draft and attaches what it named: one
   * note, or every note a folder holds. */
  function pick(row: MentionRow) {
    const found = mention();
    if (!found || !input) return;
    const text = chatStore.draft();
    const caret = input.selectionStart;
    const next = text.slice(0, found.start) + text.slice(caret);
    chatStore.setDraft(next);
    input.value = next;
    input.setSelectionRange(found.start, found.start);
    fit(input);
    closeMention();
    startPick(attachRow(row));
    input.focus();
  }

  /** Lets Send wait for a pick until its files have been read. */
  function startPick(attaching: Promise<void>) {
    const all = Promise.allSettled([reading, attaching]).then(() => {
      if (reading === all) reading = null;
    });
    reading = all;
  }

  /** Attaches what a picked row names, or says why it was refused. */
  async function attachRow(row: MentionRow) {
    setRefused(null);
    const message = messageId();
    if (row.kind === "folder") {
      const attached = await chatStore.attachFolder(row.hit.folder);
      if (!attached.ok) keepReason({ message, reason: attached.reason });
      return;
    }
    const file = pickedFile(row);
    const attached = await chatStore.attachByPath(file.path);
    if (!attached.ok) keepReason({ message, reason: attached.reason, file });
  }

  /** Attaches the note in front, or says why it was refused. */
  async function attachOpenNote() {
    setRefused(null);
    const message = messageId();
    const attached = await chatStore.addOpenNote();
    if (attached.ok || attached.reason !== "refused") return;
    const file = { path: attached.path, name: noteName(attached.path), bytes: 0 };
    keepReason({ message, reason: attached.why, file });
  }

  /** Keeps what a pick was refused for. A file that is on the row all the same
   * has its chip to say it. */
  function keepReason(pick: RefusedPick) {
    if (pick.file && chatStore.isAttached(pick.file.path)) return;
    setRefused(pick);
  }

  /** Sends the message, and what a pick was refused for goes with it. A send that
   * was stopped or not accepted leaves both.
   *
   * A file picked just before is in the message or stops it: nobody has read
   * yet why it was refused. */
  async function send() {
    const said = refused();
    if (reading !== null) {
      await reading;
      if (refused() !== said) return;
    }
    if ((await sendChatMessage()) && refused() === said) setRefused(null);
  }

  /** Leaves an edit, whose start replaced the message an earlier pick was for. */
  function leaveEdit() {
    setRefused(null);
    chatStore.cancelEdit();
  }

  function onKeyDown(event: KeyboardEvent) {
    if (isImeComposing(event)) return;
    if (isOpen()) {
      if (event.key === "ArrowDown") {
        event.preventDefault();
        setActive((at) => (rows().length === 0 ? 0 : (at + 1) % rows().length));
        return;
      }
      if (event.key === "ArrowUp") {
        event.preventDefault();
        setActive((at) => (rows().length === 0 ? 0 : (at - 1 + rows().length) % rows().length));
        return;
      }
      if (event.key === "Escape") {
        event.preventDefault();
        closeMention();
        return;
      }
      if (event.key === "Enter" && !event.shiftKey) {
        const row = rows()[active()];
        if (row) {
          event.preventDefault();
          pick(row);
          return;
        }
      }
    }
    // Escape answers the nearest thing first: the edit being written, then the
    // reply arriving, then the column itself.
    if (event.key === "Escape") {
      event.preventDefault();
      if (chatStore.editing() !== null) {
        leaveEdit();
        return;
      }
      if (busy()) {
        chatStore.stop();
        return;
      }
      props.onClose();
      return;
    }
    if (event.key !== "Enter" || event.shiftKey) return;
    event.preventDefault();
    void send();
  }

  return (
    <div class="chat-composer">
      <Show when={chatStore.editing() !== null}>
        <p class="chat-composer-editing">
          Sending replaces this message and everything after it.
        </p>
      </Show>

      <Show when={chatStore.attachments().length > 0 || props.openNote() !== "none"}>
        <div class="chat-chips-row">
          <Show when={chatStore.attachments().length > 0}>
            <ul class="chat-chips" aria-label="Files it can read">
              <For each={chipRows(chatStore.attachments())}>
                {(row) =>
                  row.kind === "folder" ? <FolderChip row={row} /> : <NoteChip note={row.note} />
                }
              </For>
            </ul>
          </Show>
          <Show when={props.openNote() !== "none"}>
            <button
              type="button"
              class="chat-chip-add"
              disabled={props.openNote() === "unsaved"}
              aria-describedby={props.openNote() === "unsaved" ? ADD_REASON_ID : undefined}
              onClick={() => startPick(attachOpenNote())}
            >
              <Icon name="plus" size={12} />
              Add open file
            </button>
          </Show>
        </div>
      </Show>

      <Show when={props.openNote() === "unsaved"}>
        <p class="chat-composer-note" id={ADD_REASON_ID}>
          Save this file first
        </p>
      </Show>

      <For each={refusals()}>
        {(line) => (
          <p class="chat-composer-note" role="status">
            {line}
          </p>
        )}
      </For>

      <div class="chat-composer-field">
        <Show when={isOpen()}>
          <MentionPopover rows={rows()} active={active()} onPick={pick} answered={answered()} />
        </Show>
        <textarea
          class="chat-composer-input"
          rows={2}
          spellcheck={false}
          placeholder={
            chatStore.attachments().length > 0
              ? "Ask about the attached files. @ attaches another."
              : "@ attaches a file or a folder. Enter sends; Shift+Enter starts a new line."
          }
          aria-label="Message"
          role="combobox"
          aria-autocomplete="list"
          aria-expanded={isOpen()}
          aria-controls={isOpen() ? MENTION_LIST_ID : undefined}
          aria-activedescendant={isOpen() && rows().length > 0 ? mentionRowId(active()) : undefined}
          ref={(el) => {
            input = el;
            props.inputRef?.(el);
          }}
          value={chatStore.draft()}
          onInput={onInput}
          onKeyDown={onKeyDown}
          onBlur={closeMention}
        />
      </div>

      <Show when={chatStore.draft().length === 0 && !busy()}>
        <p class="chat-composer-hint">Enter sends. Shift+Enter starts a new line.</p>
      </Show>

      <div class="chat-composer-actions">
        <ChatConnectionControl />
        <Show when={chatStore.editing() !== null}>
          <Button onClick={leaveEdit}>Cancel</Button>
        </Show>
        <Show
          when={busy()}
          fallback={
            <Tooltip label="Send" chord="Enter">
              <Button
                variant="primary"
                disabled={chatStore.draft().trim().length === 0 || unreadable().length > 0}
                onClick={() => void send()}
              >
                Send
              </Button>
            </Tooltip>
          }
        >
          <Tooltip label="Stop" chord="Escape">
            <Button onClick={() => chatStore.stop()}>Stop</Button>
          </Tooltip>
        </Show>
      </div>
    </div>
  );
}
