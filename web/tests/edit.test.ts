import { expect, test } from "vitest";
import { moveCursor, spliceBetween } from "../src/edit";

function apply(before: string, after: string): string {
  const { index, remove, insert } = spliceBetween(before, after);
  const text = [...before];
  text.splice(index, remove, ...insert);
  return text.join("");
}

test("a splice turns the old text into the new", () => {
  const samples = ["", "a", "aa", "aaa", "abc", "axc", "héllo", "🦀", "🦀🦀", "🦁🦀", "a🦀b", "a🦁b", "🦀b"];
  for (const before of samples) {
    for (const after of samples) expect(apply(before, after), `${before} to ${after}`).toBe(after);
  }
});

test("the caret tells which of several equal letters changed", () => {
  // Deleting the first, the second and the last of "aaa".
  expect(spliceBetween("aaa", "aa", 0)).toEqual({ index: 0, remove: 1, insert: "" });
  expect(spliceBetween("aaa", "aa", 1)).toEqual({ index: 1, remove: 1, insert: "" });
  expect(spliceBetween("aaa", "aa", 2)).toEqual({ index: 2, remove: 1, insert: "" });
  // Typing one more after the first.
  expect(spliceBetween("aaa", "aaaa", 2)).toEqual({ index: 1, remove: 0, insert: "a" });
  // A caret that fits no such edit, as after undoing, is not believed.
  expect(spliceBetween("abc", "xbc", 3)).toEqual({ index: 0, remove: 1, insert: "x" });
});

test("a cursor never ends up inside a character", () => {
  expect(moveCursor("ab", "\u{1F980}", 1)).toBe(0);
});

test("positions are in code points", () => {
  expect(spliceBetween("🦀🦀b", "🦀🦀xb")).toEqual({ index: 2, remove: 0, insert: "x" });
});

test("emoji that share half their encoding are replaced whole", () => {
  expect(spliceBetween("🦀", "🦁")).toEqual({ index: 0, remove: 1, insert: "🦁" });
});

test("the cursor stays with the text around it", () => {
  expect(moveCursor("hello", "oh hello", 2)).toBe(5);
  expect(moveCursor("hello", "hello there", 2)).toBe(2);
  expect(moveCursor("hello", "ho", 3)).toBe(1);
});
