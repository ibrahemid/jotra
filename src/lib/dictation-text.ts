const WORD_CHAR = /[\p{L}\p{N}\p{M}]/u;
/** Scripts written without spaces between words. */
const UNSPACED = /[\p{scx=Han}\p{scx=Hiragana}\p{scx=Katakana}]/u;
/** What a clause or a sentence ends with. */
const CLAUSE_ENDS = [".", ",", ";", ":", "!", "?", "…", "،", "؛", "؟", "۔"];
/** The same in Chinese and Japanese, which set no space behind it. */
const WIDE_CLAUSE_ENDS = ["，", "。", "、", "！", "？", "：", "；"];
const CLOSING_QUOTES = ['"', "'", "”", "’", "»"];

/** The marks that end a sentence, a part of one or a quotation, and so are no part of the address before them. */
export const SENTENCE_MARKS: ReadonlySet<string> = new Set([
  ...CLAUSE_ENDS,
  ...WIDE_CLAUSE_ENDS,
  ...CLOSING_QUOTES,
]);

const CLOSING = new Set([...CLAUSE_ENDS, ...CLOSING_QUOTES, ")", "]", "}", "%"]);
const NO_SPACE_BEFORE = new Set([...CLAUSE_ENDS, ...WIDE_CLAUSE_ENDS, ")", "）", "%"]);

function lastChar(text: string): string {
  const chars = Array.from(text);
  return chars[chars.length - 1] ?? "";
}

function firstChar(text: string): string {
  return Array.from(text)[0] ?? "";
}

/**
 * The text a dictated segment inserts between `before` and `after`, the
 * document text on either side of the insertion point: `text` trimmed, a space
 * in front when it follows a word or closing punctuation and does not open
 * with punctuation, and a space behind when a word follows. Neither space
 * goes next to Chinese or Japanese text. An empty `before` is the start of
 * the document. Answers "" for a segment of whitespace only.
 */
export function joinDictation(before: string, text: string, after: string): string {
  const trimmed = text.trim();
  if (trimmed === "") return "";
  const previous = lastChar(before);
  const opening = firstChar(trimmed);
  const following = firstChar(after);
  const spaceBefore =
    previous !== "" &&
    (WORD_CHAR.test(previous) || CLOSING.has(previous)) &&
    !NO_SPACE_BEFORE.has(opening) &&
    !UNSPACED.test(previous) &&
    !UNSPACED.test(opening);
  const spaceAfter =
    WORD_CHAR.test(following) && !UNSPACED.test(following) && !UNSPACED.test(lastChar(trimmed));
  return `${spaceBefore ? " " : ""}${trimmed}${spaceAfter ? " " : ""}`;
}
