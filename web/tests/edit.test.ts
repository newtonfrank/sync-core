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
