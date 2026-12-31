import { expect, test } from "./browser";

test("the chart has a pen for every replica and says what each is doing", async ({ context }, info) => {
  const doc = `chart-${info.project.name}-${Date.now()}`;
  const [a, b] = [await context.newPage(), await context.newPage()];
  const errors: Error[] = [];
  a.on("pageerror", (error) => errors.push(error));
  for (const page of [a, b]) {
    await page.goto(`/?doc=${doc}`);
    await expect(page.getByRole("textbox")).toBeEnabled();
  }

  await a.getByRole("textbox").pressSequentially("abc");
  const pens = a.getByRole("listitem");
  await expect(pens).toHaveCount(2);
  await expect(pens.first()).toContainText("This tab");
  await expect(pens.first()).toContainText("3 edits");
  await expect(pens.last()).toContainText("identical ✓");

  const inked = () =>
    a.locator("canvas").evaluate((canvas: HTMLCanvasElement) => {
      const { data } = canvas.getContext("2d")!.getImageData(0, 0, canvas.width, canvas.height);
      return data.some((value, i) => i % 4 === 3 && value > 0);
    });
  await expect.poll(inked).toBe(true);

  await a.getByRole("button", { name: "Disconnect" }).click();
  await expect(pens.last()).toContainText("not heard from");
  await a.getByRole("button", { name: "Reconnect" }).click();
  await expect(pens.last()).toContainText("identical ✓");
  expect(errors).toEqual([]);
});
