type Fields = Record<string, unknown>;

function isFields(value: unknown): value is Fields {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function keysOf(...sides: Fields[]): string[] {
  return [...new Set(sides.flatMap(Object.keys))];
}

/** Whether two values hold the same. An absent field and `null` do: Rust
 * sends an unset one either way. */
export function isSame(a: unknown, b: unknown): boolean {
  if (a === undefined || a === null) return b === undefined || b === null;
  if (Array.isArray(a) && Array.isArray(b)) {
    return a.length === b.length && a.every((item, index) => isSame(item, b[index]));
  }
  if (isFields(a) && isFields(b)) return keysOf(a, b).every((key) => isSame(a[key], b[key]));
  return a === b;
}

function merged(base: unknown, ours: unknown, theirs: unknown): unknown {
  if (!isFields(ours) || !isFields(theirs)) return isSame(base, ours) ? theirs : ours;
  const from = isFields(base) ? base : {};
  return Object.fromEntries(
    keysOf(theirs, ours)
      .map((key) => [key, merged(from[key], ours[key], theirs[key])])
      .filter(([, value]) => value !== undefined),
  );
}

/**
 * `theirs`, with each field `ours` holds differently from `base` put onto it:
 * what was changed here since `base` stays, and the rest is as it is there.
 * A list is one field, and goes whole. `JotraConfig::with_changes` is the same
 * merge in Rust.
 */
export function mergeChanges<T extends object>(base: T, ours: T, theirs: T): T {
  return merged(base, ours, theirs) as T;
}
