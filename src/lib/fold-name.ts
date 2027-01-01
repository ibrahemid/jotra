/**
 * NFC, then lowercased, as `jotra_core::notes::links::name_key` compares
 * names: a disk can hold one decomposed that a person types composed.
 */
export function foldName(text: string): string {
  return text.normalize("NFC").toLowerCase();
}
