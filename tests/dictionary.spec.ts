import { test, expect, type Page } from "@playwright/test";

type Call = { command: string; payload: Record<string, unknown> | undefined };

const callsOf = (page: Page, command: string) =>
  page.evaluate(
    (name) =>
      (window as unknown as { dictionaryCalls: Call[] }).dictionaryCalls.filter(
        (call) => call.command === name,
      ),
    command,
  );

const lastPayload = async (page: Page, command: string) => {
  const calls = await callsOf(page, command);
  return calls[calls.length - 1]?.payload;
};

const chip = (page: Page, word: string) =>
  page.getByRole("button", { name: `How ${word} gets misheard` });

test.beforeEach(async ({ page }) => {
  await page.goto("/tests/fixtures/dictionary.html");
  await expect(chip(page, "Vercel")).toBeVisible();
});

test("a word's forms show as a count; other replacements are plain rules", async ({
  page,
}) => {
  // "Bersel → vercel" belongs to the Vercel chip, whatever its case.
  await expect(chip(page, "Vercel")).toContainText("1");
  await expect(chip(page, "Claude Design")).toHaveText("Claude Design");
  await expect(
    page.getByRole("button", { name: "Edit Maine → main" }),
  ).toBeVisible();
  await expect(page.getByRole("button", { name: /Edit Bersel/ })).toHaveCount(
    0,
  );
  await page.screenshot({
    path: "test-results/custom-words-closed.png",
    fullPage: true,
  });
});

test("clicking a chip opens its forms in place; forms can be added and removed", async ({
  page,
}) => {
  await chip(page, "Vercel").click();
  await expect(chip(page, "Vercel")).toHaveAttribute("aria-expanded", "true");
  await expect(page.getByText("Sounds like", { exact: true })).toBeVisible();
  const field = page.getByRole("textbox", {
    name: "A form that should become Vercel",
  });
  await expect(field).toBeFocused();
  await field.fill("Bercel");
  await field.press("Enter");
  expect(await lastPayload(page, "update_word_replacements")).toMatchObject({
    replacements: [
      { from: "Bersel", to: "vercel" },
      { from: "Maine", to: "main" },
      { from: "Bercel", to: "Vercel", match_case: false },
    ],
  });
  await page.getByRole("button", { name: "Remove Bersel" }).click();
  await field.press("Escape");
  await expect(chip(page, "Vercel")).toHaveAttribute("aria-expanded", "false");
  await expect(chip(page, "Vercel")).toContainText("1");
  expect(await lastPayload(page, "update_word_replacements")).toEqual({
    replacements: [
      { from: "Maine", to: "main", match_case: false },
      { from: "Bercel", to: "Vercel", match_case: false },
    ],
  });
});

test("accepting a suggestion writes the rule and the name; dismissing rejects it", async ({
  page,
}) => {
  await expect(
    page.getByRole("button", { name: /^Always replace / }),
  ).toHaveCount(3);
  await page
    .getByRole("button", { name: "Always replace catapult with Katapult" })
    .click();
  await expect(chip(page, "Katapult")).toContainText("1");
  expect(await lastPayload(page, "update_custom_words")).toEqual({
    words: ["Vercel", "Claude Design", "Katapult"],
  });
  expect(await lastPayload(page, "update_word_replacements")).toMatchObject({
    replacements: [
      { from: "Bersel" },
      { from: "Maine" },
      { from: "catapult", to: "Katapult", language: "en", match_case: false },
    ],
  });

  // "sense" reads like a common word: dismissing never writes settings.
  await page
    .getByRole("button", { name: "Ignore sense again → sense" })
    .click();
  await expect(
    page.getByRole("button", { name: /^Always replace / }),
  ).toHaveCount(1);
  expect(await callsOf(page, "confirm_dictionary_entry")).toHaveLength(1);
  expect(await callsOf(page, "reject_dictionary_entry")).toHaveLength(1);
  expect(await callsOf(page, "update_word_replacements")).toHaveLength(1);
});

test("a rule edits in place; its options hide behind a disclosure", async ({
  page,
}) => {
  await page.getByRole("button", { name: "Edit Maine → main" }).click();
  const to = page.getByRole("textbox", { name: "Replace with" }).nth(1);
  await to.fill("Main Street");
  await to.press("Enter");
  expect(await lastPayload(page, "update_word_replacements")).toMatchObject({
    replacements: [{ from: "Bersel" }, { from: "Maine", to: "Main Street" }],
  });

  const options = page.getByRole("button", {
    name: "Options for Maine → Main Street",
  });
  await expect(page.getByText("Match case", { exact: true })).toHaveCount(0);
  await options.click();
  await expect(options).toHaveAttribute("aria-expanded", "true");
  const matchCase = page.getByRole("checkbox", { name: "Match case" });
  // The switch's input is visually hidden; click the switch it draws.
  await matchCase.locator("xpath=..").click();
  await expect(matchCase).toBeChecked();
  expect(await lastPayload(page, "update_word_replacements")).toMatchObject({
    replacements: [{}, { from: "Maine", match_case: true }],
  });
  // One spoken language: no language picker.
  await expect(page.getByText("Language", { exact: true })).toHaveCount(0);
});

test("the language picker appears for people who speak two languages", async ({
  page,
}) => {
  await page.goto("/tests/fixtures/dictionary.html?languages=1");
  await page.getByRole("button", { name: "Options for Maine → main" }).click();
  await expect(page.getByText("Language", { exact: true })).toBeVisible();
  await expect(page.getByText("Any language")).toBeVisible();
  // The suggestion's language shows only in this case too.
  await expect(page.getByText("en", { exact: true })).toBeVisible();
});

test("with no words, only the field and the suggestions show", async ({
  page,
}) => {
  await page.goto("/tests/fixtures/dictionary.html?empty=1");
  await expect(
    page.getByRole("button", { name: /^Always replace / }),
  ).toHaveCount(3);
  await expect(
    page.getByRole("button", { name: /gets misheard$/ }),
  ).toHaveCount(0);
  await expect(page.getByRole("button", { name: /^Edit / })).toHaveCount(0);
  await page.screenshot({
    path: "test-results/custom-words-empty.png",
    fullPage: true,
  });
});

test("the words screen fits a settings window", async ({ page }) => {
  await page.setViewportSize({ width: 780, height: 900 });
  await chip(page, "Vercel").click();
  await page.getByRole("button", { name: "Options for Maine → main" }).click();
  expect(
    await page.evaluate(
      () => document.documentElement.scrollWidth <= window.innerWidth,
    ),
  ).toBe(true);
  await page.screenshot({
    path: "test-results/custom-words.png",
    fullPage: true,
  });
});
