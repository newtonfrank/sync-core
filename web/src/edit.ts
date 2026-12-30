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
interface Changed {
  start: number;
  endBefore: number;
  endAfter: number;
}

/** The smallest change there can have been, or, given that everything from
 * `same` units before the end on is the same, the smallest such. */
function changed(before: string, after: string, same?: number): Changed {
  const shorter = Math.min(before.length, after.length) - (same ?? 0);
  let start = 0;
  while (start < shorter && before[start] === after[start]) start++;
  if (same === undefined) {
    same = 0;
    while (same < shorter - start && before.at(-1 - same) === after.at(-1 - same)) same++;
  }
  return { start, endBefore: before.length - same, endAfter: after.length - same };
}

/**
 * Deleting either "a" of "aa" leaves the same text, but not the same
 * document. An edit leaves the caret at its end, which tells them apart. Undo
 * and scripts may leave it anywhere, so it is only believed if it explains
 * the new text with no larger a change than necessary.
 */
function changedAt(before: string, after: string, caret: number): Changed {
  const smallest = changed(before, after);
  const same = after.length - caret;
  if (same > before.length || !before.endsWith(after.slice(caret))) return smallest;
  const there = changed(before, after, same);
  return there.endBefore - there.start === smallest.endBefore - smallest.start ? there : smallest;
}

const splitsPair = (text: string, at: number) =>
  /[\uD800-\uDBFF]/.test(text[at - 1] ?? "") && /[\uDC00-\uDFFF]/.test(text[at] ?? "");

/** Widens a change that would cut a surrogate pair in half. */
function whole(before: string, after: string, { start, endBefore, endAfter }: Changed): Changed {
  if (splitsPair(before, start) || splitsPair(after, start)) start--;
  if (splitsPair(before, endBefore) || splitsPair(after, endAfter)) {
    endBefore++;
    endAfter++;
  }
  return { start, endBefore, endAfter };
}

const codePoints = (text: string) => [...text].length;

/** What an edit that turned `before` into `after` and left the caret at
 * `caret` did. */
export function spliceBetween(before: string, after: string, caret = after.length): Splice {
  const { start, endBefore, endAfter } = whole(before, after, changedAt(before, after, caret));
  return {
    index: codePoints(before.slice(0, start)),
    remove: codePoints(before.slice(start, endBefore)),
    insert: after.slice(start, endAfter),
  };
}

/** Where a cursor at `position` in `before` belongs in `after`. */
export function moveCursor(before: string, after: string, position: number): number {
  const { start, endBefore, endAfter } = whole(before, after, changed(before, after));
  if (position <= start) return position;
  if (position >= endBefore) return position + endAfter - endBefore;
  const moved = Math.min(position, endAfter);
  return splitsPair(after, moved) ? moved - 1 : moved;
}
