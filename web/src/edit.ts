// Between a text field, which counts UTF-16 units and only says what its text
// has become, and the merge core, which counts code points and wants to know
// what was changed.

/** `remove` code points at code point `index` became `insert`. */
export interface Splice {
  index: number;
  remove: number;
  insert: string;
}

/** The changed stretch, in UTF-16 units: `[start, endBefore)` in `before`
 * became `[start, endAfter)` in `after`. */
function changed(before: string, after: string) {
  const shorter = Math.min(before.length, after.length);
  let start = 0;
  while (start < shorter && before[start] === after[start]) start++;
  let same = 0;
  while (same < shorter - start && before.at(-1 - same) === after.at(-1 - same)) same++;
  // Never cut a surrogate pair in half.
  if (start > 0 && /[\uD800-\uDBFF]/.test(before[start - 1]!)) start--;
  if (same > 0 && /[\uDC00-\uDFFF]/.test(before.at(-same)!)) same--;
  return { start, endBefore: before.length - same, endAfter: after.length - same };
}

const codePoints = (text: string) => [...text].length;

export function spliceBetween(before: string, after: string): Splice {
  const { start, endBefore, endAfter } = changed(before, after);
  return {
    index: codePoints(before.slice(0, start)),
    remove: codePoints(before.slice(start, endBefore)),
    insert: after.slice(start, endAfter),
  };
}

/** Where a cursor at `position` in `before` belongs in `after`. */
export function moveCursor(before: string, after: string, position: number): number {
  const { start, endBefore, endAfter } = changed(before, after);
  if (position <= start) return position;
  if (position >= endBefore) return position + endAfter - endBefore;
  return Math.min(position, endAfter);
}
